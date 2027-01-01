//! Logins for private registries, under `/api/jobs/logins` for the web UI, and which job gets which.
//!
//! A login is for a registry and a path. An image under that path needs a key that has the login, also if the image is on the
//! worker already. Images under no login's path need none. The logins are stored as plain text, as the power buttons' are, and
//! nothing here ever gives one out but `for_job`, whose answer goes to the agent.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use driftwatch_proto::{Reason, Secret};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::keys::Permissions;
use crate::control::App;
use crate::control::api::ApiError;
use crate::control::db::Db;
use crate::control::db::jobs::{LoginRow, NoLogin};
use crate::jobs::Failure;
use crate::jobs::registry::{self, Login, covers};

const MAX_LOGINS: i64 = 50;
/// GitHub's and GitLab's tokens are far shorter, but a registry of Google's takes a whole JSON file.
const MAX_PASSWORD: usize = 16 << 10;

type ApiResult<T> = Result<T, ApiError>;

/// `registry_logins.login`
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    username: Secret,
    password: Secret,
}

/// The one that counts for an image: that with the longest path, if there are several.
fn of<'a>(logins: &'a [LoginRow], image: &str) -> Option<&'a LoginRow> {
    let all = logins.iter().filter(|l| covers(&l.scope, image));
    all.max_by_key(|l| l.scope.len())
}

/// The login that a job of this key gets for its image, or `None` if the image needs none. Refused if the key doesn't have it.
pub(super) fn for_job(
    db: &Db,
    key: &Permissions,
    image: &str,
) -> anyhow::Result<Result<Option<Login>, Failure>> {
    let logins = db.registry_logins()?;
    let Some(row) = of(&logins, image) else {
        return Ok(Ok(None));
    };
    if !key.logins.contains(&row.id) {
        // Without saying which one: a key shouldn't tell what else there is.
        let no = "this image needs a login for its registry, and the key may not use it";
        return Ok(Err(Failure::new(Reason::NotAllowed, no)));
    }
    // Without the reason: it could quote the login.
    let stored: Stored = serde_json::from_str(&row.login)
        .map_err(|_| anyhow::anyhow!("a stored registry login can't be read"))?;
    Ok(Ok(Some(Login {
        scope: row.scope.clone(),
        username: stored.username,
        password: stored.password,
    })))
}

// ---- the web UI ----

/// `GET /api/jobs/logins`: never what is in them.
pub async fn list(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    let keys = app.db.job_keys()?;
    let keys: Vec<Permissions> = keys
        .iter()
        .filter_map(|k| Permissions::read(&k.permissions))
        .collect();
    let logins: Vec<_> = app
        .db
        .registry_logins()?
        .into_iter()
        .map(|l| {
            json!({
                "id": l.id, "scope": l.scope, "createdAt": l.created_at, "changedAt": l.changed_at,
                "keys": keys.iter().filter(|k| k.logins.contains(&l.id)).count(),
            })
        })
        .collect();
    Ok(Json(json!({ "logins": logins, "maxLogins": MAX_LOGINS })))
}

/// Without serde's message, which can quote a password.
fn read<T: DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|_| ApiError::bad_request("the request isn't valid"))
}

/// As it is stored.
fn checked(username: Secret, password: Secret) -> ApiResult<String> {
    let bad = |m: &str| Err(ApiError::bad_request(m));
    let name = &username.0;
    // HTTP puts a colon between the two.
    if name.is_empty()
        || name.len() > 255
        || name.contains(':')
        || name.chars().any(char::is_control)
    {
        return bad("the user name has to have 1 to 255 characters, without a colon");
    }
    let (length, control) = (password.0.len(), password.0.contains(['\0', '\r', '\n']));
    if length == 0 || length > MAX_PASSWORD || control {
        return bad("the token or password is empty, too long, or has a line break in it");
    }
    serde_json::to_string(&Stored { username, password })
        .map_err(|_| ApiError::internal("a registry login can't be stored"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    scope: String,
    username: Secret,
    password: Secret,
}

/// `POST /api/jobs/logins`
pub async fn create(State(app): State<App>, body: Bytes) -> ApiResult<impl IntoResponse> {
    let b: CreateBody = read(&body)?;
    let scope = registry::scope(&b.scope).map_err(ApiError::bad_request)?;
    let login = checked(b.username, b.password)?;
    let no = |m: String| Err(ApiError::new(StatusCode::CONFLICT, m));
    let id = match app.db.insert_registry_login(&scope, &login, MAX_LOGINS)? {
        Ok(id) => id,
        Err(NoLogin::Exists) => {
            return no(format!(
                "there is a login for {scope} already; replace that one"
            ));
        }
        Err(NoLogin::Full) => {
            return no(format!(
                "there are {MAX_LOGINS} logins already; delete one first"
            ));
        }
    };
    // Without its registry: MCP can read this log.
    tracing::info!("stored registry login {id}");
    Ok(Json(json!({ "id": id, "scope": scope })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceBody {
    username: Secret,
    password: Secret,
}

/// `PUT /api/jobs/logins/{id}`: another user name and password for the same path. Its keys keep it.
pub async fn replace(
    State(app): State<App>,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<impl IntoResponse> {
    let b: ReplaceBody = read(&body)?;
    if !app
        .db
        .replace_registry_login(id, &checked(b.username, b.password)?)?
    {
        return Err(ApiError::not_found("login"));
    }
    tracing::info!("replaced registry login {id}");
    Ok(Json(json!({ "ok": true })))
}

/// `DELETE /api/jobs/logins/{id}`: also from every key. From then on its images are like any others.
pub async fn delete(State(app): State<App>, Path(id): Path<i64>) -> ApiResult<impl IntoResponse> {
    if !app.db.delete_registry_login(id)? {
        return Err(ApiError::not_found("login"));
    }
    tracing::info!("deleted registry login {id}");
    Ok(Json(json!({ "ok": true })))
}
