//! Test helpers: a control server's state on a throwaway database, with
//! remote machines that are never reached, and a fake Switchboard.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};
use clap::Parser;
use serde_json::Value;

use super::db::{AgentRow, Db, now};
use super::jobs::Jobs;
use super::machines::Registry;
use super::{App, AppState, auth, load_or_create_ca, notify, webauthn};
use crate::config::Cli;

pub struct TestApp {
    pub app: App,
    pub dir: std::path::PathBuf,
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// With agents `pi` and `nas` (unreachable) and, if given, Switchboard's
/// address.
pub async fn app(switchboard: Option<&str>) -> TestApp {
    app_with(None, switchboard, "http://localhost:8080", Jobs::new(None)).await
}

/// Starts over on the database of `t`, as after a crash of the server.
pub async fn restarted(t: &TestApp, switchboard: Option<&str>) -> TestApp {
    let url = &t.app.rp.origin;
    app_with(Some(t), switchboard, url, Jobs::new(None)).await
}

/// On a copy of `from`'s database, if it is given.
pub async fn app_with(
    from: Option<&TestApp>,
    switchboard: Option<&str>,
    public_url: &str,
    jobs: Jobs,
) -> TestApp {
    let dir = std::env::temp_dir().join(format!("driftwatch-test-{}", auth::random_token()));
    std::fs::create_dir_all(&dir).unwrap();
    for f in ["driftwatch.db", "driftwatch.db-wal"] {
        if let Some(t) = from
            && t.dir.join(f).exists()
        {
            std::fs::copy(t.dir.join(f), dir.join(f)).unwrap();
        }
    }
    let d = dir.to_str().unwrap();
    let cfg = Cli::parse_from([
        "driftwatch",
        "--mode",
        "control",
        "--public-url",
        public_url,
        "--data-dir",
        d,
    ])
    .control;
    let public = super::parse_public_url(public_url).unwrap();
    let db = Db::open(&dir.join("driftwatch.db")).unwrap();
    let ca = load_or_create_ca(&db).unwrap();
    let control = ca.issue_control().unwrap();
    let tls = crate::pki::client_config(&ca.cert_pem, &control.cert_pem, &control.key_pem).unwrap();
    for (id, name) in [("pi", "Raspberry Pi"), ("nas", "NAS")] {
        if db.agent(id).unwrap().is_some() {
            continue;
        }
        db.insert_agent(&AgentRow {
            id: id.into(),
            name: name.into(),
            // Nothing listens there; the tests never poll.
            address: "127.0.0.1".into(),
            port: 9,
            fingerprint: "00".into(),
            created_at: now(),
            cert_issued_at: now(),
        })
        .unwrap();
    }
    let notify = notify::Notifier::new(
        switchboard.map(str::to_string),
        crate::pki::web_client_config(None).unwrap(),
        &db,
    )
    .unwrap();
    let app = Arc::new(AppState {
        notify,
        power: super::power::Power::new(crate::pki::web_client_config(None).unwrap()),
        jobs,
        host_state: None,
        rp: webauthn::RelyingParty::new(&public.host, &public.origin).unwrap(),
        secure_cookies: public.https,
        search_domain: None,
        challenges: Default::default(),
        local: None,
        registry: Arc::new(Registry::default()),
        oidc: None,
        db,
        ca,
        tls,
        cfg,
    });
    app.reload_machines().await.unwrap();
    TestApp { app, dir }
}

/// What a fake Switchboard received: the bearer token and the body.
#[derive(Clone, Default)]
pub struct Inbox(Arc<Mutex<Vec<(String, Value)>>>);

impl Inbox {
    pub fn take(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    /// Nothing arrives within a second.
    pub async fn quiet(&self) -> bool {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        self.0.lock().unwrap().is_empty()
    }

    /// Waits for `n` messages: long, for a busy machine.
    pub async fn wait(&self, n: usize) -> Vec<(String, Value)> {
        for _ in 0..1500 {
            if self.0.lock().unwrap().len() >= n {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        self.take()
    }
}

/// Takes tokens that start with `sb_good`, refuses others with a 401.
pub async fn switchboard() -> (String, Inbox) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (url, serve_switchboard(listener))
}

pub fn serve_switchboard(listener: tokio::net::TcpListener) -> Inbox {
    let inbox = Inbox::default();
    let notify = |State(inbox): State<Inbox>, headers: HeaderMap, Json(body): Json<Value>| async move {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default()
            .to_string();
        if !token.starts_with("sb_good") {
            return StatusCode::UNAUTHORIZED;
        }
        inbox.0.lock().unwrap().push((token, body));
        StatusCode::ACCEPTED
    };
    let router = Router::new()
        .route("/api/v1/notify", post(notify))
        .with_state(inbox.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    inbox
}
