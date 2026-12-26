//! Notifications through Switchboard.
//!
//! The address is the server's (`DRIFTWATCH_SWITCHBOARD_URL`); the source
//! token, the switches and the rules are set in Settings → Notifications, one
//! set for the whole account. [`engine`] turns the poller's observations and
//! the followed logs into messages, and [`Notifier::queue`] hands them to the
//! sender, which tries each a few times and keeps a history. They are stored
//! until then, so a restart sends what was left, unless it is too old.
//!
//! - Only `POST /api/v1/notify` with the source's bearer token is ever sent
//!   to Switchboard, and redirects aren't followed. The token never goes
//!   back to the browser: the settings show its last four characters.
//! - Nothing is sent while notifications are off or no token is set, and
//!   then no logs are followed for them either.
//! - Alerts about the hosts ([`host`]) go through [`outbox`] instead of the
//!   queue: stored, and tried until Switchboard takes them.

pub mod engine;
pub mod host;
pub mod images;
pub mod outbox;
pub mod routes;
pub mod rules;

use std::net::IpAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::http::{Method, Request, header};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use url::Url;

use super::App;
use super::db::{Db, now};
use super::outbound::HttpClient;
use rules::{Rule, RuleSpec};

const MAX_TOKEN: usize = 200;
const MAX_TITLE: usize = 1000;
const MAX_BODY: usize = 4000;
/// Waits between tries when Switchboard can't be reached.
const RETRIES: [u64; 4] = [1, 2, 4, 8];
/// After a restart, older notifications than this are no longer news.
const MAX_LEFTOVER_AGE: i64 = 3600;

/// Switchboard's address without a trailing slash. `http://` only to
/// loopback or a single-label name (a container on the same Docker network),
/// where the token stays on this machine.
pub fn parse_switchboard_url(raw: &str) -> Result<String> {
    const HELP: &str =
        "DRIFTWATCH_SWITCHBOARD_URL must be a plain base URL, such as http://switchboard:8080";
    let u = Url::parse(raw.trim()).context(HELP)?;
    let host = u.host_str().context(HELP)?;
    if !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
    {
        bail!(HELP);
    }
    match u.scheme() {
        "https" => {}
        "http" if plain_ok(host) => {}
        "http" => bail!(
            "DRIFTWATCH_SWITCHBOARD_URL must use https:// (http:// only for a container on the \
             same Docker network, such as http://switchboard:8080, or loopback)"
        ),
        _ => bail!(HELP),
    }
    let u = u.as_str().trim_end_matches('/');
    if u.ends_with("/api/v1/notify") {
        bail!("DRIFTWATCH_SWITCHBOARD_URL is Switchboard's address, without /api/v1/notify");
    }
    Ok(u.to_owned())
}

fn plain_ok(host: &str) -> bool {
    let bare = host.trim_matches(['[', ']']);
    match bare.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => bare == "localhost" || !bare.contains('.'),
    }
}

/// A source token as Switchboard makes them: `sb_` and letters and digits.
pub fn clean_token(raw: &str) -> Result<String, &'static str> {
    let t = raw.trim();
    if !t.starts_with("sb_")
        || !(12..=MAX_TOKEN).contains(&t.len())
        || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(
            "that doesn't look like a Switchboard token: it starts with sb_; make one on a source in Switchboard",
        );
    }
    Ok(t.to_owned())
}

/// One notification, as Switchboard takes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    #[serde(skip)]
    pub rule_id: Option<i64>,
    pub title: String,
    pub body: String,
    pub priority: u8,
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub data: Value,
}

/// A message and its row in the history, if it could be stored.
struct Queued {
    log_id: Option<i64>,
    message: Message,
}

/// Cuts at a character boundary.
pub fn shorten(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max.saturating_sub(3);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// Why Switchboard didn't take a message. Never the answer's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// 401: an unknown token, or its source was removed.
    Unauthorized,
    /// Another refusal, or an answer that isn't Switchboard's.
    Refused(u16),
    /// Not reached, too slow, or a server error: worth trying again.
    Unavailable,
}

impl SendError {
    pub fn code(self) -> String {
        match self {
            Self::Unauthorized => "unauthorized".into(),
            Self::Refused(s) => format!("http_{s}"),
            Self::Unavailable => "unavailable".into(),
        }
    }
}

/// The settings and rules in force.
#[derive(Default)]
pub struct Current {
    pub token: Option<String>,
    pub enabled: bool,
    pub link: bool,
    pub rules: Vec<Arc<Rule>>,
    /// Rules that don't parse, by id.
    pub unreadable: Vec<i64>,
    /// Goes up on every change, so log followers know to restart.
    pub version: u64,
    /// Whether the server has a Switchboard address.
    available: bool,
}

impl Current {
    /// Whether anything is looked at and sent.
    pub fn active(&self) -> bool {
        self.available && self.enabled && self.token.is_some()
    }

    pub fn rule(&self, id: i64) -> Option<&Arc<Rule>> {
        self.rules.iter().find(|r| r.id == id)
    }
}

pub struct Notifier {
    url: Option<String>,
    http: HttpClient,
    current: RwLock<Arc<Current>>,
    /// Tells the engine that the settings or rules changed.
    pub changed: tokio::sync::Notify,
    /// Tells the outbox's sender that something was added.
    pub outbox: tokio::sync::Notify,
    /// Tells it that the settings changed.
    pub outbox_retry: tokio::sync::Notify,
    out: mpsc::UnboundedSender<Queued>,
    out_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<Queued>>>,
}

impl Notifier {
    pub fn new(url: Option<String>, tls: Arc<rustls::ClientConfig>, db: &Db) -> Result<Self> {
        let (out, out_rx) = mpsc::unbounded_channel();
        let n = Notifier {
            url,
            http: HttpClient::new(tls, plain_ok, Duration::from_secs(10)),
            current: RwLock::new(Arc::new(Current::default())),
            changed: tokio::sync::Notify::new(),
            outbox: tokio::sync::Notify::new(),
            outbox_retry: tokio::sync::Notify::new(),
            out,
            out_rx: std::sync::Mutex::new(Some(out_rx)),
        };
        n.reload(db)?;
        Ok(n)
    }

    pub fn available(&self) -> bool {
        self.url.is_some()
    }

    pub fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    pub fn current(&self) -> Arc<Current> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Reads the settings and rules again, after a change.
    pub fn reload(&self, db: &Db) -> Result<()> {
        let s = db.notify_settings()?;
        let mut rules = Vec::new();
        let mut unreadable = Vec::new();
        for (id, spec) in db.notify_rules()? {
            match serde_json::from_str::<RuleSpec>(&spec)
                .map_err(anyhow::Error::from)
                .and_then(|spec| Rule::compile(id, spec))
            {
                Ok(r) => rules.push(Arc::new(r)),
                Err(e) => {
                    tracing::warn!("notification rule {id} can't be read and never fires: {e:#}");
                    unreadable.push(id);
                }
            }
        }
        let mut cur = self.current.write().unwrap_or_else(|e| e.into_inner());
        *cur = Arc::new(Current {
            token: s.token,
            enabled: s.enabled,
            link: s.link,
            rules,
            unreadable,
            version: cur.version + 1,
            available: self.url.is_some(),
        });
        drop(cur);
        self.changed.notify_one();
        self.outbox_retry.notify_one();
        Ok(())
    }

    /// Stores a message and hands it to the sender. False (and nothing sent)
    /// while notifications are off.
    pub fn queue(&self, db: &Db, mut m: Message) -> bool {
        if !self.current().active() {
            return false;
        }
        m.title = shorten(&m.title, MAX_TITLE);
        m.body = shorten(&m.body, MAX_BODY);
        let stored = serde_json::to_string(&m)
            .map_err(anyhow::Error::from)
            .and_then(|json| {
                db.queue_notification(m.rule_id, &m.title, &m.body, m.priority, &json)
            });
        let log_id = match stored {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::warn!("couldn't record a notification: {e:#}");
                None
            }
        };
        self.out.send(Queued { log_id, message: m }).is_ok()
    }

    /// What the last run stored and didn't get to send.
    fn leftovers(db: &Db) -> Result<Vec<Queued>> {
        let mut out = Vec::new();
        for (id, rule_id, json) in db.unsent_notifications(now() - MAX_LEFTOVER_AGE)? {
            match serde_json::from_str::<Message>(&json) {
                Ok(message) => out.push(Queued {
                    log_id: Some(id),
                    message: Message { rule_id, ..message },
                }),
                Err(_) => db.notify_done(id, "failed", Some("unreadable"))?,
            }
        }
        Ok(out)
    }

    /// One try, now.
    pub async fn send(&self, token: &str, m: &Message) -> Result<(), SendError> {
        let body = serde_json::to_vec(m).map_err(|_| SendError::Refused(0))?;
        self.post(token, body).await
    }

    /// One try with a message that is JSON already.
    async fn post(&self, token: &str, body: Vec<u8>) -> Result<(), SendError> {
        let url = self.url.as_deref().ok_or(SendError::Unavailable)?;
        let req = Request::builder()
            .method(Method::POST)
            .uri(format!("{url}/api/v1/notify"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .map_err(|_| SendError::Refused(0))?;
        let (status, _) = self.http.send(req).await.map_err(|e| {
            tracing::debug!("Switchboard: {e:#}");
            SendError::Unavailable
        })?;
        match status.as_u16() {
            202 => Ok(()),
            401 => Err(SendError::Unauthorized),
            429 | 500.. => Err(SendError::Unavailable),
            s => Err(SendError::Refused(s)),
        }
    }

    /// Sends what is queued, one at a time, and records how each went: first
    /// what the last run left. A crash between Switchboard's answer and the
    /// record sends one twice.
    pub fn spawn_sender(app: App) {
        let Some(mut rx) = app
            .notify
            .out_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return;
        };
        // Before anything new is queued, which would be read here as well.
        let leftovers = Self::leftovers(&app.db).unwrap_or_else(|e| {
            tracing::warn!("couldn't read the notifications left unsent: {e:#}");
            Vec::new()
        });
        if !leftovers.is_empty() {
            tracing::info!(
                "sending {} notification(s) from before the restart",
                leftovers.len()
            );
        }
        tokio::spawn(async move {
            let mut leftovers = leftovers.into_iter();
            loop {
                let next = match leftovers.next() {
                    Some(q) => Some(q),
                    None => rx.recv().await,
                };
                let Some(Queued { log_id, message: m }) = next else {
                    return;
                };
                let outcome = Self::deliver(&app, &m).await;
                if let Err(e) = outcome {
                    tracing::warn!("notification '{}' not sent: {}", m.title, e.code());
                }
                if let Some(id) = log_id {
                    let (status, code) = match outcome {
                        Ok(()) => ("sent", None),
                        Err(e) => ("failed", Some(e.code())),
                    };
                    if let Err(e) = app.db.notify_done(id, status, code.as_deref()) {
                        tracing::warn!("couldn't record a notification: {e:#}");
                    }
                }
            }
        });
    }

    async fn deliver(app: &App, m: &Message) -> Result<(), SendError> {
        let mut last = SendError::Unavailable;
        for wait in std::iter::once(0).chain(RETRIES) {
            if wait > 0 {
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
            // Turned off, or the token changed, while it waited.
            let cur = app.notify.current();
            let (true, Some(token)) = (cur.active(), cur.token.as_deref()) else {
                return Err(SendError::Refused(0));
            };
            match app.notify.send(token, m).await {
                Ok(()) => return Ok(()),
                Err(SendError::Unavailable) => last = SendError::Unavailable,
                Err(e) => return Err(e),
            }
        }
        Err(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switchboard_urls() {
        for (raw, want) in [
            ("http://switchboard:8080/", "http://switchboard:8080"),
            (" https://notify.example.lan ", "https://notify.example.lan"),
            ("http://127.0.0.1:9000", "http://127.0.0.1:9000"),
            ("http://[::1]:9000", "http://[::1]:9000"),
            ("http://localhost:9000", "http://localhost:9000"),
        ] {
            assert_eq!(parse_switchboard_url(raw).unwrap(), want, "{raw}");
        }
        for raw in [
            "switchboard:8080",
            "http://notify.example.lan",
            "http://10.0.0.5:8080",
            "ftp://switchboard",
            "http://user:pw@switchboard:8080",
            "http://switchboard:8080/?x=1",
            "http://switchboard:8080/api/v1/notify",
        ] {
            assert!(parse_switchboard_url(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn tokens() {
        assert_eq!(
            clean_token(&format!(" sb_{} ", "a1".repeat(32))).unwrap(),
            format!("sb_{}", "a1".repeat(32))
        );
        for t in ["", "sb_", "dwmcp_aaaaaaaaaaaaaaaa", "sb_aaaaaaaaaaaa\nX: y"] {
            assert!(clean_token(t).is_err(), "{t}");
        }
    }

    #[test]
    fn shortening() {
        assert_eq!(shorten("abc", 10), "abc");
        assert_eq!(shorten("abcdefghij", 6), "abc...");
        // Never splits a character.
        assert_eq!(shorten("ååååå", 6), "å...");
    }
}
