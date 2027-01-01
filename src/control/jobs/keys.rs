//! Job keys, under `/api/jobs/keys` for the web UI, and the authentication of submitters with them.
//!
//! A key is shown once, when it is made; only its SHA-256 is stored. It holds all that a submitter needs, see
//! `driftwatch_proto::key`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use driftwatch_proto::key::{JobKey, KeyInfo as OwnInfo, MAX_LEN, PREFIX};
use driftwatch_proto::{Reason, State as JobState};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::limits::Limits;
use super::{Live, MAX_OPEN, Outcome, decide, lan};
use crate::control::App;
use crate::control::api::ApiError;
use crate::control::auth::{hash, origin_allowed};
use crate::control::db::jobs::JobKeyRow;
use crate::control::db::now;
use crate::control::mcp::keys::{MAX_DAYS, clean_key_name};

pub const MAX_KEYS: i64 = 50;
const MAX_MACHINES: usize = 100;
/// Jobs of one key that wait or run, unless it says otherwise.
const DEFAULT_OPEN: usize = 20;

type ApiResult<T> = Result<T, ApiError>;

/// What a key may do: submit jobs to these machines, within limits. New fields need a default, or older keys can't be read,
/// and are left out while they have it, so that an older Driftwatch can still read keys that don't use them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Permissions {
    /// Ids; `None` for every machine, including ones added later.
    pub machines: Option<Vec<String>>,
    /// For each job.
    #[serde(default, skip_serializing_if = "Limits::is_empty")]
    pub limits: Limits,
    /// How many of its jobs may wait or run.
    #[serde(default = "default_open", skip_serializing_if = "is_default_open")]
    pub max_open: usize,
    /// Ids of `registry_logins`: its jobs may use the images that these are for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logins: Vec<i64>,
}

fn default_open() -> usize {
    DEFAULT_OPEN
}

fn is_default_open(n: &usize) -> bool {
    *n == DEFAULT_OPEN
}

impl Permissions {
    /// `None` if it can't be read, such as after going back to an older version.
    pub(super) fn read(stored: &str) -> Option<Self> {
        serde_json::from_str(stored).ok()
    }

    /// Unreadable means nothing, never everything.
    fn parse(stored: &str) -> Self {
        Self::read(stored).unwrap_or(Self {
            machines: Some(vec![]),
            limits: Limits::default(),
            max_open: 0,
            logins: vec![],
        })
    }

    pub fn machine(&self, id: &str) -> bool {
        self.machines
            .as_ref()
            .is_none_or(|m| m.iter().any(|x| x == id))
    }

    async fn validate(mut self, app: &App) -> ApiResult<Self> {
        self.limits.validate().map_err(ApiError::bad_request)?;
        if !(1..=MAX_OPEN).contains(&self.max_open) {
            return Err(ApiError::bad_request(format!(
                "a key can have between 1 and {MAX_OPEN} open jobs"
            )));
        }
        self.logins.sort_unstable();
        self.logins.dedup();
        if !self.logins.is_empty() {
            let there = app.db.registry_logins()?;
            if !self
                .logins
                .iter()
                .all(|id| there.iter().any(|l| l.id == *id))
            {
                return Err(ApiError::bad_request("unknown registry login"));
            }
        }
        let Some(list) = &mut self.machines else {
            return Ok(self);
        };
        list.sort_unstable();
        list.dedup();
        if list.is_empty() || list.len() > MAX_MACHINES {
            return Err(ApiError::bad_request(
                "choose at least one machine, or all of them",
            ));
        }
        for id in list {
            if app.registry.get(id).await.is_none() {
                return Err(ApiError::bad_request(format!("unknown machine: {id}")));
            }
        }
        Ok(self)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyInfo {
    id: i64,
    name: String,
    /// How the key starts. Every key of this Driftwatch ends alike, with its addresses.
    hint: String,
    permissions: Permissions,
    created_at: i64,
    expires_at: i64,
    last_used_at: Option<i64>,
    expired: bool,
    /// How many of its jobs wait or run. Revoking it ends them.
    jobs: usize,
}

impl KeyInfo {
    fn new(k: JobKeyRow, jobs: usize) -> Self {
        Self {
            jobs,
            permissions: Permissions::parse(&k.permissions),
            expired: k.expires_at <= now(),
            id: k.id,
            name: k.name,
            hint: k.hint,
            created_at: k.created_at,
            expires_at: k.expires_at,
            last_used_at: k.last_used_at,
        }
    }
}

/// `GET /api/jobs/keys`
pub async fn list(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    let rows = app.db.job_keys()?;
    let live = app.jobs.live.lock().unwrap();
    let keys: Vec<KeyInfo> = rows
        .into_iter()
        .map(|k| {
            let jobs = live.values().filter(|j| j.key_id == k.id).count();
            KeyInfo::new(k, jobs)
        })
        .collect();
    drop(live);
    Ok(Json(json!({
        "keys": keys, "maxKeys": MAX_KEYS, "maxDays": MAX_DAYS, "defaultOpen": DEFAULT_OPEN, "maxOpen": MAX_OPEN,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateBody {
    pub name: String,
    /// Unix seconds.
    pub expires_at: i64,
    pub permissions: Permissions,
}

/// `POST /api/jobs/keys`: the answer carries `token`, once. Without a LAN address, the key has the public URL only.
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
    let permissions = b.permissions.validate(&app).await?;
    let way = lan::for_key(&app)
        .await
        .map_err(|e| ApiError::new(StatusCode::CONFLICT, e))?;
    let key = JobKey {
        secret: rand::random(),
        ca: way.ca.as_deref().map(lan::ca_hash).transpose()?,
        lan: way.lan,
        url: app.rp.origin.clone(),
    };
    if let Some(ca) = &way.ca {
        // For `GET /api/v1/ca`.
        app.db.meta_set(CA, ca)?;
    }
    let token = key.encode();
    if JobKey::parse(&token).is_err() {
        return Err(ApiError::internal("the public URL doesn't fit into a key"));
    }
    let hint = token[..PREFIX.len() + 6].to_string();
    let stored = serde_json::to_string(&permissions).map_err(ApiError::internal)?;
    let id = app
        .db
        .insert_job_key(&name, &hash(&token), &hint, &stored, b.expires_at, MAX_KEYS)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                format!("there are {MAX_KEYS} keys already; revoke one first"),
            )
        })?;
    tracing::info!("created job key {id} ({name})");
    Ok(Json(
        json!({ "id": id, "token": token, "lan": way.lan, "lanProblem": way.problem }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateBody {
    name: String,
    permissions: Permissions,
}

/// `PATCH /api/jobs/keys/{id}`. Jobs that were submitted before go on.
pub async fn update(
    State(app): State<App>,
    Path(id): Path<i64>,
    Json(b): Json<UpdateBody>,
) -> ApiResult<impl IntoResponse> {
    let name = clean_key_name(&b.name)?;
    let permissions = b.permissions.validate(&app).await?;
    let stored = serde_json::to_string(&permissions).map_err(ApiError::internal)?;
    if !app.db.update_job_key(id, &name, &stored)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "key not found"));
    }
    tracing::info!("changed job key {id}");
    Ok(Json(json!({ "ok": true })))
}

/// `DELETE /api/jobs/keys/{id}`: revoked at once, and its jobs end.
pub async fn revoke(State(app): State<App>, Path(id): Path<i64>) -> ApiResult<impl IntoResponse> {
    if !app.db.delete_job_key(id)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "key not found"));
    }
    tracing::info!("revoked job key {id}");
    let all: Vec<std::sync::Arc<Live>> = app.jobs.live.lock().unwrap().values().cloned().collect();
    for job in all.iter().filter(|j| j.key_id == id) {
        decide(
            &app,
            job,
            Outcome::failed(JobState::Failed, Reason::KeyRevoked, "the key was revoked"),
        );
    }
    Ok(Json(json!({ "ok": true })))
}

// ---- submitters ----

/// Where the CA of the public URL is stored, as PEM, once a key names it.
const CA: &str = "jobs_ca";

/// `GET /api/v1/ca`: public. A submitter compares it with the hash in its key.
pub async fn ca(State(app): State<App>) -> ApiResult<Response> {
    Ok(match app.db.meta_get(CA)? {
        Some(pem) => ([(header::CONTENT_TYPE, "application/x-pem-file")], pem).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

/// A submitter, by its key.
pub struct Caller {
    pub key_id: i64,
    pub name: String,
    pub permissions: Permissions,
    pub expires_at: i64,
    /// It can't submit anything new.
    pub expired: bool,
}

/// `GET /api/v1/jobs/key`: what the key in the request is good for. An expired one may ask too.
pub async fn own(State(app): State<App>, headers: HeaderMap) -> Response {
    match authenticate(&app, &headers).await {
        Ok(caller) => Json(OwnInfo {
            name: caller.name,
            machines: caller.permissions.machines,
            expires_at: caller.expires_at,
            expired: caller.expired,
        })
        .into_response(),
        Err(refused) => refused,
    }
}

pub(super) fn refusal(status: StatusCode, message: &str) -> Response {
    let mut r = (status, Json(json!({ "error": message }))).into_response();
    if status == StatusCode::UNAUTHORIZED {
        r.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer realm=\"driftwatch\""),
        );
    }
    r
}

/// The token in `Authorization: Bearer`. Cookies are never read under `/api/v1`, and a page of another origin is refused.
pub(super) fn bearer<'a>(app: &App, headers: &'a HeaderMap) -> Result<Option<&'a str>, Response> {
    if !origin_allowed(app, headers) {
        return Err(refusal(
            StatusCode::FORBIDDEN,
            "This origin may not use the jobs API.",
        ));
    }
    Ok(headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| t.len() <= MAX_LEN))
}

/// A wrong key is answered after a second. There is no lockout: containers behind one proxy can share an address.
pub(super) async fn authenticate(app: &App, headers: &HeaderMap) -> Result<Caller, Response> {
    let token = bearer(app, headers)?.filter(|t| t.starts_with(PREFIX));
    let key = match token.map(|t| app.db.job_key_by_hash(&hash(t))) {
        Some(Ok(Some(key))) => key,
        Some(Err(e)) => {
            tracing::error!("job key lookup: {e:#}");
            return Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal error"));
        }
        _ => {
            tokio::time::sleep(app.jobs.times.wrong_key).await;
            return Err(refusal(
                StatusCode::UNAUTHORIZED,
                "A valid Driftwatch job key is required.",
            ));
        }
    };
    // At most one write a minute per key.
    if key.last_used_at.is_none_or(|t| now() - t >= 60)
        && let Err(e) = app.db.touch_job_key(key.id)
    {
        tracing::warn!("couldn't record the use of a job key: {e:#}");
    }
    Ok(Caller {
        key_id: key.id,
        permissions: Permissions::parse(&key.permissions),
        expires_at: key.expires_at,
        expired: key.expires_at <= now(),
        name: key.name,
    })
}
