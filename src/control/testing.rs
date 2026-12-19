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
use super::machines::Registry;
use super::{App, AppState, auth, load_or_create_ca, notify, webauthn};
use crate::config::Cli;

pub struct TestApp {
    pub app: App,
    dir: std::path::PathBuf,
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// With agents `pi` and `nas` (unreachable) and, if given, Switchboard's
/// address.
pub async fn app(switchboard: Option<&str>) -> TestApp {
    let dir = std::env::temp_dir().join(format!("driftwatch-test-{}", auth::random_token()));
    let d = dir.to_str().unwrap();
    let cfg = Cli::parse_from([
        "driftwatch",
        "--mode",
        "control",
        "--public-url",
        "http://localhost:8080",
        "--data-dir",
        d,
    ])
    .control;
    let db = Db::open(&dir.join("driftwatch.db")).unwrap();
    let ca = load_or_create_ca(&db).unwrap();
    let control = ca.issue_control().unwrap();
    let tls = crate::pki::client_config(&ca.cert_pem, &control.cert_pem, &control.key_pem).unwrap();
    for (id, name) in [("pi", "Raspberry Pi"), ("nas", "NAS")] {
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
        rp: webauthn::RelyingParty::new("localhost", "http://localhost:8080").unwrap(),
        secure_cookies: false,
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

    /// Waits up to two seconds for `n` messages.
    pub async fn wait(&self, n: usize) -> Vec<(String, Value)> {
        for _ in 0..200 {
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
    (url, inbox)
}
