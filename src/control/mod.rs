//! Control mode: web UI, passkey and single sign-on auth, agent management
//! and log fan-in.

mod api;
mod assets;
mod auth;
mod db;
mod history;
mod hosts;
mod jobs;
mod machines;
mod mcp;
mod notify;
mod oidc;
mod outbound;
mod power;
mod snippets;
#[cfg(test)]
mod testing;
mod usage;
mod webauthn;

use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::serve::ListenerExt;
use url::Url;

use crate::config::ControlConfig;
use crate::docker::Docker;
use crate::pki::{self, Ca};
use db::Db;
use machines::{Machine, Registry};

/// How long open requests get to finish when the server stops: less than the
/// 10 seconds after which Docker kills it.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

pub struct AppState {
    pub cfg: ControlConfig,
    pub db: Db,
    pub ca: Ca,
    pub tls: Arc<rustls::ClientConfig>,
    pub registry: Arc<Registry>,
    pub rp: webauthn::RelyingParty,
    pub secure_cookies: bool,
    pub search_domain: Option<String>,
    pub challenges: auth::Challenges,
    pub local: Option<Docker>,
    pub oidc: Option<oidc::Oidc>,
    pub notify: notify::Notifier,
    pub power: power::Power,
    pub jobs: jobs::Jobs,
    /// Where the local machine's collector writes (`DRIFTWATCH_HOST_STATE`).
    pub host_state: Option<std::path::PathBuf>,
}

pub type App = Arc<AppState>;

struct PublicUrl {
    origin: String,
    host: String,
    https: bool,
}

fn parse_public_url(raw: &str) -> Result<PublicUrl> {
    let url =
        Url::parse(raw).with_context(|| format!("DRIFTWATCH_PUBLIC_URL is not a URL: {raw}"))?;
    let host = url
        .host_str()
        .context("DRIFTWATCH_PUBLIC_URL has no host")?
        .to_string();
    let https = url.scheme() == "https";
    if !https && host != "localhost" {
        bail!("DRIFTWATCH_PUBLIC_URL must use https (passkeys only work on https or localhost)");
    }
    Ok(PublicUrl {
        origin: url.origin().ascii_serialization(),
        host,
        https,
    })
}

fn open_db(cfg: &ControlConfig) -> Result<Db> {
    Db::open(&cfg.data_dir.join("driftwatch.db"))
}

fn load_or_create_ca(db: &Db) -> Result<Ca> {
    match (db.meta_get("ca_cert")?, db.meta_get("ca_key")?) {
        (Some(c), Some(k)) => Ca::load(&c, &k),
        _ => {
            tracing::info!("creating a new certificate authority");
            let (c, k) = Ca::generate()?;
            db.meta_set("ca_cert", &c)?;
            db.meta_set("ca_key", &k)?;
            Ca::load(&c, &k)
        }
    }
}

impl AppState {
    /// Rebuilds the machine list from the database.
    pub async fn reload_machines(&self) -> Result<()> {
        let mut list = Vec::new();
        if let Some(docker) = &self.local {
            let name = match &self.cfg.local_name {
                Some(n) => n.clone(),
                None => docker
                    .info()
                    .await
                    .map(|i| i.hostname)
                    .unwrap_or_else(|_| "This machine".into()),
            };
            list.push(Machine::local(
                name,
                docker.clone(),
                self.host_state.clone(),
            ));
        }
        for row in self.db.agents()? {
            list.push(Machine::remote(
                &row,
                self.tls.clone(),
                self.cfg.dns,
                self.search_domain.clone(),
            ));
        }
        let power = self.db.power_controls()?;
        self.registry.set_power(power);
        self.registry.set_machines(list).await;
        Ok(())
    }
}

fn routes(state: &App) -> Router {
    Router::new()
        .nest("/api", api::router(state.clone()))
        .route(
            "/mcp",
            axum::routing::post(mcp::handle)
                .get(mcp::method_not_allowed)
                .delete(mcp::method_not_allowed)
                .with_state(state.clone()),
        )
        .fallback(assets::serve)
        .layer(axum::middleware::from_fn(assets::security_headers))
}

pub async fn run(cfg: ControlConfig, host_state: Option<std::path::PathBuf>) -> Result<()> {
    let public = parse_public_url(&cfg.public_url)?;
    let db = open_db(&cfg)?;
    let ca = load_or_create_ca(&db)?;
    // A fresh client certificate on every start; agents trust anything the CA
    // signed with the control identity.
    let control = ca.issue_control()?;
    let tls = pki::client_config(&ca.cert_pem, &control.cert_pem, &control.key_pem)?;

    if db.meta_get("user_handle")?.is_none() {
        let mut h = [0u8; 16];
        rand::fill(&mut h);
        db.meta_set("user_handle", &webauthn::b64(&h))?;
    }

    let oidc = oidc::Oidc::from_config(&cfg.oidc, &public.origin)?;
    if let Some(o) = &oidc {
        tracing::info!(
            "single sign-on enabled with issuer {} (redirect URL {})",
            o.issuer(),
            o.redirect_url()
        );
        if !o.allowed_groups().is_empty() {
            tracing::info!(
                "single sign-on requires one of the groups: {}",
                o.allowed_groups().join(", ")
            );
        }
        if o.auto_register() {
            tracing::warn!(
                "DRIFTWATCH_OIDC_AUTO_REGISTER is on: anyone the provider lets through can sign in; restrict access in the provider{}",
                if o.allowed_groups().is_empty() {
                    " or set DRIFTWATCH_OIDC_ALLOWED_GROUPS"
                } else {
                    ""
                }
            );
        }
    } else if cfg.oidc.auto_register || cfg.oidc.allowed_groups.is_some() {
        tracing::warn!(
            "DRIFTWATCH_OIDC_AUTO_REGISTER / DRIFTWATCH_OIDC_ALLOWED_GROUPS have no effect without DRIFTWATCH_OIDC_ISSUER"
        );
    }

    let search_domain = cfg
        .tailnet
        .clone()
        .map(|t| t.trim_matches('.').to_string())
        .filter(|t| !t.is_empty())
        .or_else(|| {
            public
                .host
                .strip_suffix(".ts.net")
                .and_then(|rest| rest.split_once('.'))
                .map(|(_, tailnet)| format!("{tailnet}.ts.net"))
        });

    let rp = webauthn::RelyingParty::new(&public.host, &public.origin)?;
    // Passkeys from before webauthn-rs are converted on their first sign-in.
    // Say now which ones can't be, rather than at a failed sign-in.
    for p in db.passkeys()? {
        if p.credential.is_none()
            && let Err(e) = webauthn::legacy_key(&p.public_key)
        {
            tracing::warn!("passkey '{}' can't be used to sign in: {e}", p.name);
        }
    }

    let switchboard = cfg
        .switchboard_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(notify::parse_switchboard_url)
        .transpose()?;
    // https to Switchboard trusts the same extra CA as single sign-on.
    let extra_ca = match &cfg.oidc.ca_file {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("read DRIFTWATCH_OIDC_CA_FILE {}", path.display()))?,
        ),
        None => None,
    };
    let notify = notify::Notifier::new(
        switchboard.clone(),
        pki::web_client_config(extra_ca.as_deref())?,
        &db,
    )?;
    match &switchboard {
        Some(url) => tracing::info!("notifications go to Switchboard at {url}"),
        None => tracing::info!("notifications are off: DRIFTWATCH_SWITCHBOARD_URL isn't set"),
    }

    let state = Arc::new(AppState {
        notify,
        power: power::Power::new(pki::web_client_config(None)?),
        jobs: jobs::Jobs::new(extra_ca),
        host_state,
        rp,
        secure_cookies: public.https,
        search_domain,
        challenges: Default::default(),
        local: cfg.local.then(|| Docker::new(&cfg.local_docker)),
        oidc,
        registry: Arc::new(Registry::default()),
        db,
        ca,
        tls,
        cfg: cfg.clone(),
    });
    state.reload_machines().await?;
    // Before the poller, so it sees the first poll.
    notify::Notifier::spawn_sender(state.clone());
    notify::outbox::spawn(state.clone());
    notify::engine::spawn(state.clone());
    history::spawn(state.clone());
    power::spawn(state.clone());
    jobs::spawn(&state)?;
    tokio::spawn(
        state
            .registry
            .clone()
            .run_poller(Duration::from_secs(cfg.poll_interval.max(2))),
    );

    let identities = match &state.oidc {
        Some(o) => state.db.identity_count(o.issuer())?,
        None => 0,
    };
    let sso_open = state.oidc.as_ref().is_some_and(|o| o.auto_register());
    if state.db.passkey_count()? == 0 && identities == 0 && !sso_open {
        tracing::info!(
            "no passkeys registered yet; create a sign-up link with: docker exec -it <container> driftwatch invite"
        );
    }
    if !cfg.oidc.passkey_login {
        if identities == 0 && !sso_open {
            tracing::warn!(
                "DRIFTWATCH_PASSKEY_LOGIN=false has no effect until a single sign-on identity is linked"
            );
        } else {
            tracing::info!("passkey sign-in is turned off; single sign-on only");
        }
    }

    let app = routes(&state);

    let listener = tokio::net::TcpListener::bind(cfg.http_listen)
        .await
        .with_context(|| format!("bind {}", cfg.http_listen))?
        // Each answer to a job's file access is small, and waited for.
        .tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
    tracing::info!(
        "control server listening on {} (public URL {})",
        cfg.http_listen,
        public.origin
    );
    let (stop, mut stopping) = tokio::sync::watch::channel(());
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        crate::shutdown_signal().await;
        stop.send_replace(());
    });
    tokio::select! {
        r = server => r?,
        // An open UI's event streams never end by themselves.
        _ = async {
            if stopping.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        } => {}
    }
    Ok(())
}

/// `driftwatch invite`: prints a one-time link that registers a passkey or
/// links a single sign-on identity.
pub fn invite_cli(cfg: ControlConfig, minutes: u32) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        bail!(
            "refusing to print an invite link to a non-interactive output; run this with `docker exec -it`"
        );
    }
    let public = parse_public_url(&cfg.public_url)?;
    let db = open_db(&cfg)?;
    let (token, expires) = auth::create_invite(&db, i64::from(minutes.clamp(1, 24 * 60)) * 60)?;
    let expires = time::OffsetDateTime::from_unix_timestamp(expires)?;
    println!();
    let what = if cfg
        .oidc
        .issuer
        .as_deref()
        .is_some_and(|i| !i.trim().is_empty())
    {
        "register a passkey or link single sign-on"
    } else {
        "register a passkey"
    };
    println!(
        "  Open this link to {what} (single use, expires {} UTC):",
        expires.time()
    );
    println!();
    println!("  {}/#/invite/{token}", public.origin);
    println!();
    Ok(())
}
