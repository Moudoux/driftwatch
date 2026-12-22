//! What the UI shows and changes about the hosts, behind the session:
//!
//! - `GET /machines/{id}/host`: the collector's state and the logins there.
//!   `DELETE`: stop expecting host data from this machine.
//! - `GET /host-logins`: every login seen, and the approved ones.
//! - `POST /host-logins/known {loginId, source?}` approves a login that was
//!   seen, optionally for a range (CIDR) around its address. `DELETE
//!   /host-logins/known/{id}` takes that back.
//!
//! None of it is in the machine list or reachable through MCP.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{Value, json};

use super::App;
use super::api::ApiError;
use super::db::host::{KnownRow, LoginRow};
use super::machines::HostReading;
use super::notify::host::{Net, STILL_SECS, approvable, is_known};
use crate::hostwatch::HostReport;

type ApiResult<T> = Result<T, ApiError>;

fn not_found(what: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, format!("{what} not found"))
}

fn logins(rows: Vec<LoginRow>, known: &[KnownRow]) -> Vec<Value> {
    rows.into_iter()
        .map(|l| {
            json!({
                "known": is_known(&l, known),
                "approvable": approvable(&l),
                "login": l,
            })
        })
        .collect()
}

pub async fn show(State(app): State<App>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    if app.registry.get(&id).await.is_none() {
        return Err(not_found("machine"));
    }
    let snapshot = app.registry.host(&id);
    let mut data = None;
    let (state, reason) = match snapshot.as_ref().map(|s| &s.reading) {
        None => ("offline", None),
        Some(HostReading::OldAgent) => ("oldAgent", None),
        Some(HostReading::Failed) => ("failed", None),
        Some(HostReading::Report(r)) => match r {
            HostReport::NotSetUp => ("notSetUp", None),
            HostReport::Missing => ("missing", None),
            HostReport::Invalid { reason } => ("invalid", Some(reason.clone())),
            HostReport::Unknown => ("failed", None),
            HostReport::Ok(d) => {
                data = Some(json!({
                    "writtenAt": d.written_at,
                    "failedLogins": d.failed_logins,
                    "status": d.status,
                }));
                ("ok", None)
            }
        },
    };
    let expected = app.db.host_positions()?.iter().any(|(m, _, _)| *m == id);
    let known = app.db.known_logins(Some(&id))?;
    Ok(Json(json!({
        "state": state,
        "reason": reason,
        "stopped": snapshot.as_ref().is_some_and(|s| s.still.as_secs() >= STILL_SECS),
        "readAt": snapshot.as_ref().map(|s| s.read_at),
        "expected": expected,
        "data": data,
        "logins": logins(app.db.host_logins(Some(&id))?, &known),
        "known": known,
    })))
}

pub async fn forget(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    if let Some(s) = app.registry.host(&id)
        && matches!(s.reading, HostReading::Report(HostReport::Ok(_)))
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "this machine still has host data; remove its collector's files or the mount first",
        ));
    }
    if !app.db.forget_host(&id)? {
        return Err(not_found("host data"));
    }
    app.registry.set_host_position(&id, None);
    tracing::info!("no longer expecting host data from {id}");
    Ok(Json(json!({ "ok": true })))
}

pub async fn list(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    let known = app.db.known_logins(None)?;
    Ok(Json(json!({
        "logins": logins(app.db.host_logins(None)?, &known),
        "known": known,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Approve {
    login_id: i64,
    /// An address or CIDR that holds the login's address; by default just
    /// that address.
    source: Option<String>,
}

pub async fn approve(
    State(app): State<App>,
    Json(b): Json<Approve>,
) -> ApiResult<impl IntoResponse> {
    let l = app
        .db
        .host_login(b.login_id)?
        .ok_or_else(|| not_found("login"))?;
    if !approvable(&l) {
        return Err(ApiError::bad_request(
            "only SSH logins with a key and a full address can be approved",
        ));
    }
    let source = b.source.as_deref().unwrap_or(&l.source);
    let net = Net::parse(source)
        .ok_or_else(|| ApiError::bad_request("give an address or a range such as 100.64.0.0/10"))?;
    if !l.source.parse().is_ok_and(|ip| net.contains(ip)) {
        return Err(ApiError::bad_request(
            "the range must hold the address the login came from",
        ));
    }
    app.db
        .approve_login(&l.machine, &l.user, &l.key, &net.to_string())?;
    tracing::info!("approved login {} on {}", l.id, l.machine);
    Ok(Json(json!({ "ok": true })))
}

pub async fn unapprove(
    State(app): State<App>,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    if !app.db.delete_known_login(id)? {
        return Err(not_found("approved login"));
    }
    tracing::info!("removed approved login {id}");
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;
    use crate::control::testing;

    async fn body(r: impl IntoResponse) -> (StatusCode, Value) {
        let r = r.into_response();
        let status = r.status();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn approving() {
        let t = testing::app(None).await;
        let app = &t.app;
        let add = |method: &str, source: &str| {
            app.db
                .host_tx(|tx| {
                    tx.record_login(&LoginRow {
                        id: 0,
                        machine: "pi".into(),
                        kind: "ssh".into(),
                        user: "ubuntu".into(),
                        key: "SHA256:x".into(),
                        source: source.into(),
                        method: method.into(),
                        first_at: 1,
                        last_at: 1,
                        count: 0,
                    })
                })
                .unwrap()
                .id
        };
        let good = add("publickey", "100.64.0.1");
        let password = add("password", "100.64.0.1");
        let try_it = |login_id, source: Option<&str>| {
            approve(
                State(app.clone()),
                Json(Approve {
                    login_id,
                    source: source.map(String::from),
                }),
            )
        };
        for (id, source) in [
            (password, None),
            (999, None),
            (good, Some("10.0.0.0/8")),
            (good, Some("nonsense")),
        ] {
            assert!(try_it(id, source).await.is_err(), "{id} {source:?}");
        }
        assert!(app.db.known_logins(None).unwrap().is_empty());
        assert!(try_it(good, Some("100.64.3.4/10")).await.is_ok());

        let (status, v) = body(show(State(app.clone()), Path("pi".into())).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["state"], "offline");
        assert_eq!(v["known"][0]["source"], "100.64.0.0/10");
        let known = |id: i64| {
            v["logins"]
                .as_array()
                .unwrap()
                .iter()
                .find(|l| l["login"]["id"] == id)
                .unwrap()["known"]
                .clone()
        };
        assert_eq!((known(good), known(password)), (json!(true), json!(false)));

        let id = v["known"][0]["id"].as_i64().unwrap();
        assert!(unapprove(State(app.clone()), Path(id)).await.is_ok());
        assert!(unapprove(State(app.clone()), Path(id)).await.is_err());
        assert!(show(State(app.clone()), Path("x".into())).await.is_err());
    }
}
