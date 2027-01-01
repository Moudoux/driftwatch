//! MCP keys, managed from Settings → MCP access under `/api/mcp/keys`.
//!
//! Keys belong to the account, like agents: anyone signed in sees, changes
//! and revokes all of them. A key is shown once, when it is made; only its
//! SHA-256 is stored. Every key expires within [`MAX_DAYS`] and has its own
//! [`Permissions`].

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::TOKEN_PREFIX;
use crate::control::App;
use crate::control::api::ApiError;
use crate::control::auth::{hash, random_token};
use crate::control::db::{McpKeyRow, now};
use crate::filter;

pub const MAX_KEYS: i64 = 20;
pub const MAX_DAYS: i64 = 366;
const MAX_NAME: usize = 64;
const MAX_LIST: usize = 100;

type ApiResult<T> = Result<T, ApiError>;

/// What one key may read. Stored as JSON in `mcp_keys.permissions`.
///
/// Every key may list the machines and containers in its scope, with their
/// state. Reading logs, usage and notifications are each opt-in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Permissions {
    /// Machine ids; `None` for every machine, including ones added later.
    pub machines: Option<Vec<String>>,
    /// Container name patterns (`*`, `?`); `None` for every container.
    pub containers: Option<Vec<String>>,
    /// Read and search the containers' logs.
    #[serde(default)]
    pub logs: bool,
    /// How far back logs may be read, in hours; `None` for all of them.
    #[serde(default)]
    pub log_hours: Option<u32>,
    /// CPU, memory, disk and network use of machines and containers.
    #[serde(default)]
    pub usage: bool,
    /// The notification rules and what was sent (names, titles, texts).
    #[serde(default)]
    pub notifications: bool,
}

impl Permissions {
    /// What a stored key may do. Unreadable means nothing, never everything.
    pub fn parse(stored: &str) -> Self {
        serde_json::from_str(stored).unwrap_or_else(|_| Self::none())
    }

    fn none() -> Self {
        Permissions {
            machines: Some(Vec::new()),
            containers: Some(Vec::new()),
            logs: false,
            log_hours: None,
            usage: false,
            notifications: false,
        }
    }

    pub fn machine(&self, id: &str) -> bool {
        self.machines
            .as_ref()
            .is_none_or(|m| m.iter().any(|x| x == id))
    }

    pub fn container(&self, name: &str) -> bool {
        filter::in_scope(self.containers.as_deref(), name)
    }

    /// The oldest log line it may read, in Unix microseconds.
    pub fn oldest_log(&self) -> Option<i64> {
        self.log_hours
            .map(|h| (now() - i64::from(h) * 3600) * 1_000_000)
    }

    fn validate(mut self, machines: &[String]) -> Result<Self, ApiError> {
        fn clean(list: &mut Option<Vec<String>>, what: &str) -> Result<(), ApiError> {
            if let Some(l) = list {
                for x in l.iter_mut() {
                    *x = x.trim().to_string();
                }
                l.sort_unstable();
                l.dedup();
                if l.is_empty() {
                    return Err(ApiError::bad_request(format!(
                        "choose at least one {what}, or all of them"
                    )));
                }
                if l.len() > MAX_LIST {
                    return Err(ApiError::bad_request(format!(
                        "a key can name at most {MAX_LIST} {what}s"
                    )));
                }
            }
            Ok(())
        }
        clean(&mut self.machines, "machine")?;
        clean(&mut self.containers, "container")?;
        if let Some(m) = self
            .machines
            .iter()
            .flatten()
            .find(|m| !machines.contains(m))
        {
            return Err(ApiError::bad_request(format!("unknown machine: {m}")));
        }
        if self
            .containers
            .iter()
            .flatten()
            .any(|c| !filter::valid_glob(c))
        {
            return Err(ApiError::bad_request(
                "container patterns may only hold letters, digits, _ . - and the wildcards * ?",
            ));
        }
        if !self.logs {
            self.log_hours = None;
        }
        if self.log_hours.is_some_and(|h| h == 0 || h > 24 * 366) {
            return Err(ApiError::bad_request(
                "the log history must be 1 hour to a year",
            ));
        }
        Ok(self)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyInfo {
    id: i64,
    name: String,
    /// The key's last four characters.
    hint: String,
    permissions: Permissions,
    created_at: i64,
    expires_at: i64,
    last_used_at: Option<i64>,
    expired: bool,
    /// Tool calls in the last 7 days.
    calls_7d: i64,
}

impl KeyInfo {
    fn new(k: McpKeyRow, calls: i64) -> Self {
        KeyInfo {
            permissions: Permissions::parse(&k.permissions),
            expired: k.expires_at <= now(),
            id: k.id,
            name: k.name,
            hint: k.hint,
            created_at: k.created_at,
            expires_at: k.expires_at,
            last_used_at: k.last_used_at,
            calls_7d: calls,
        }
    }
}

pub fn clean_key_name(name: &str) -> ApiResult<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(ApiError::bad_request(format!(
            "give the key a name of 1 to {MAX_NAME} characters"
        )));
    }
    Ok(name.to_string())
}

async fn machine_ids(app: &App) -> Vec<String> {
    app.registry
        .machines()
        .await
        .iter()
        .map(|m| m.id.clone())
        .collect()
}

fn stored(p: &Permissions) -> ApiResult<String> {
    serde_json::to_string(p).map_err(ApiError::internal)
}

/// `GET /api/mcp/keys`
pub async fn list(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    let calls = app.db.mcp_audit_counts(7 * 86_400)?;
    let keys: Vec<KeyInfo> = app
        .db
        .mcp_keys()?
        .into_iter()
        .map(|k| {
            let n = calls.get(&k.id).copied().unwrap_or(0);
            KeyInfo::new(k, n)
        })
        .collect();
    Ok(Json(json!({
        "endpoint": format!("{}/mcp", app.rp.origin),
        "keys": keys,
        "maxKeys": MAX_KEYS,
        "maxDays": MAX_DAYS,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateBody {
    name: String,
    /// Unix seconds, within [`MAX_DAYS`].
    expires_at: i64,
    permissions: Permissions,
}

/// `POST /api/mcp/keys`: the answer carries `token`, once.
pub async fn create(
    State(app): State<App>,
    Json(b): Json<CreateBody>,
) -> ApiResult<impl IntoResponse> {
    let name = clean_key_name(&b.name)?;
    let now = now();
    if b.expires_at < now + 3600 || b.expires_at > now + MAX_DAYS * 86_400 {
        return Err(ApiError::bad_request(format!(
            "a key must expire between an hour and {MAX_DAYS} days from now"
        )));
    }
    let perms = b.permissions.validate(&machine_ids(&app).await)?;
    let token = format!("{TOKEN_PREFIX}{}", random_token());
    let hint = token[token.len() - 4..].to_string();
    let id = app
        .db
        .insert_mcp_key(
            &name,
            &hash(&token),
            &hint,
            &stored(&perms)?,
            b.expires_at,
            MAX_KEYS,
        )?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                format!("there are {MAX_KEYS} keys already; revoke one first"),
            )
        })?;
    tracing::info!("created MCP key {id} ({name})");
    let key = app
        .db
        .mcp_keys()?
        .into_iter()
        .find(|k| k.id == id)
        .map(|k| KeyInfo::new(k, 0))
        .ok_or_else(|| ApiError::internal("the new key is gone"))?;
    Ok(Json(json!({ "key": key, "token": token })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateBody {
    name: String,
    permissions: Permissions,
}

/// `PATCH /api/mcp/keys/{id}`: rename it or change what it may read. The
/// expiry can't be moved: make a new key instead.
pub async fn update(
    State(app): State<App>,
    Path(id): Path<i64>,
    Json(b): Json<UpdateBody>,
) -> ApiResult<impl IntoResponse> {
    let name = clean_key_name(&b.name)?;
    let perms = b.permissions.validate(&machine_ids(&app).await)?;
    if !app.db.update_mcp_key(id, &name, &stored(&perms)?)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "key not found"));
    }
    tracing::info!("changed MCP key {id}");
    Ok(Json(json!({ "ok": true })))
}

/// `DELETE /api/mcp/keys/{id}`: revoked at once.
pub async fn revoke(State(app): State<App>, Path(id): Path<i64>) -> ApiResult<impl IntoResponse> {
    if !app.db.delete_mcp_key(id)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "key not found"));
    }
    tracing::info!("revoked MCP key {id}");
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct ActivityQuery {
    /// An entry id: only older entries.
    before: Option<i64>,
}

/// `GET /api/mcp/keys/{id}/activity`: what a key did, newest first.
pub async fn activity(
    State(app): State<App>,
    Path(id): Path<i64>,
    Query(q): Query<ActivityQuery>,
) -> ApiResult<impl IntoResponse> {
    const LIMIT: i64 = 50;
    let entries = app.db.mcp_audit(id, q.before, LIMIT)?;
    let next = (entries.len() as i64 == LIMIT)
        .then(|| entries.last().map(|e| e.id))
        .flatten();
    Ok(Json(json!({ "entries": entries, "next": next })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_permissions_mean_nothing() {
        let p = Permissions::parse("not json");
        assert_eq!(p, Permissions::none());
        assert!(!p.machine("pi") && !p.container("x"));
        // An unknown field (say, from a newer release) is refused, not ignored.
        let p = Permissions::parse(r#"{"machines": null, "containers": null, "exec": true}"#);
        assert_eq!(p, Permissions::none());
        let p = Permissions::parse(r#"{"machines": null, "containers": ["web-*"], "logs": true}"#);
        assert!(p.machine("anything") && p.container("web-1") && !p.container("db"));
        assert!(p.logs && !p.usage && !p.notifications);
    }

    #[test]
    fn validation() {
        let known = vec!["pi".to_string(), "local".to_string()];
        let mut p = Permissions::none();
        assert!(p.clone().validate(&known).is_err(), "empty lists");
        p.machines = Some(vec!["pi".into(), "pi".into()]);
        p.containers = None;
        assert_eq!(
            p.clone().validate(&known).unwrap().machines.unwrap(),
            ["pi"]
        );
        p.machines = Some(vec!["nas".into()]);
        assert!(p.clone().validate(&known).is_err(), "unknown machine");
        p.machines = None;
        p.containers = Some(vec!["a/b".into()]);
        assert!(p.clone().validate(&known).is_err(), "bad pattern");
        p.containers = None;
        p.log_hours = Some(24);
        assert_eq!(
            p.clone().validate(&known).unwrap().log_hours,
            None,
            "no logs, no limit"
        );
        p.logs = true;
        assert_eq!(p.clone().validate(&known).unwrap().log_hours, Some(24));
        p.log_hours = Some(0);
        assert!(p.validate(&known).is_err());
    }
}
