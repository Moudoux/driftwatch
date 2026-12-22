//! `/api/notifications*`, behind the session:
//!
//! - `GET /notifications`: whether the server has a Switchboard address, the
//!   token's last four characters, the switches and every rule.
//! - `PUT /notifications/token {token}`: sends a hello and keeps the token
//!   only if Switchboard takes it. `DELETE` forgets it; the rules stay.
//! - `PATCH /notifications/settings {enabled?, link?}`.
//! - `POST /notifications/rules`, `PUT|DELETE /notifications/rules/{id}`.
//! - `POST /notifications/test`, `GET /notifications/history`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{Value, json};

use super::rules::{MAX_RULES, RuleSpec};
use super::{Message, SendError, clean_token};
use crate::control::App;
use crate::control::api::ApiError;
use crate::control::db::NotifySettingsRow;

type ApiResult<T> = Result<T, ApiError>;

fn hint(token: &str) -> &str {
    &token[token.len().saturating_sub(4)..]
}

pub async fn show(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    let s = app.db.notify_settings()?;
    let cur = app.notify.current();
    let rules: Vec<Value> = app
        .db
        .notify_rules()?
        .into_iter()
        .map(|(id, spec)| match serde_json::from_str::<RuleSpec>(&spec) {
            Ok(spec) if !cur.unreadable.contains(&id) => json!({ "id": id, "spec": spec }),
            _ => json!({ "id": id, "spec": null }),
        })
        .collect();
    Ok(Json(json!({
        "available": app.notify.available(),
        "url": app.notify.url(),
        "token": s.token.as_deref().map(|t| json!({ "hint": hint(t) })),
        "enabled": s.enabled,
        "link": s.link,
        "rules": rules,
        "maxRules": MAX_RULES,
    })))
}

fn check_available(app: &App) -> ApiResult<()> {
    if app.notify.available() {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::CONFLICT,
        "notifications aren't set up on this server: DRIFTWATCH_SWITCHBOARD_URL isn't set",
    ))
}

/// A refusal in words, for the one who is connecting.
fn refused(e: SendError) -> ApiError {
    match e {
        SendError::Unauthorized => ApiError::bad_request(
            "Switchboard doesn't know this token; make a new one on your source there and paste it here",
        ),
        SendError::Refused(_) => ApiError::bad_request(
            "something answered at Switchboard's address, but not as Switchboard does; check DRIFTWATCH_SWITCHBOARD_URL",
        ),
        SendError::Unavailable => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "couldn't reach Switchboard; check that it's running and that Driftwatch can reach DRIFTWATCH_SWITCHBOARD_URL",
        ),
    }
}

fn hello(app: &App, title: &str, body: &str) -> Message {
    Message {
        rule_id: None,
        title: title.into(),
        body: body.into(),
        priority: 3,
        tags: vec!["driftwatch".into(), "test".into()],
        url: Some(format!("{}/#/admin/notifications", app.rp.origin)),
        data: json!({ "kind": "test" }),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenBody {
    token: String,
}

pub async fn set_token(State(app): State<App>, body: Bytes) -> ApiResult<impl IntoResponse> {
    check_available(&app)?;
    // No serde message: it could quote the token.
    let b: TokenBody = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("send {\"token\": \"sb_…\"}"))?;
    let token = clean_token(&b.token).map_err(ApiError::bad_request)?;
    app.notify
        .send(
            &token,
            &hello(
                &app,
                "Driftwatch is connected",
                "Driftwatch will send its notifications to this source.",
            ),
        )
        .await
        .map_err(refused)?;
    let mut s = app.db.notify_settings()?;
    s.token = Some(token);
    app.db.set_notify_settings(&s)?;
    app.notify.reload(&app.db)?;
    tracing::info!("connected to Switchboard");
    Ok(Json(json!({ "ok": true })))
}

pub async fn delete_token(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    let mut s = app.db.notify_settings()?;
    s.token = None;
    app.db.set_notify_settings(&s)?;
    app.notify.reload(&app.db)?;
    tracing::info!("disconnected from Switchboard");
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsBody {
    enabled: Option<bool>,
    link: Option<bool>,
}

pub async fn update_settings(
    State(app): State<App>,
    Json(b): Json<SettingsBody>,
) -> ApiResult<impl IntoResponse> {
    let s = app.db.notify_settings()?;
    app.db.set_notify_settings(&NotifySettingsRow {
        enabled: b.enabled.unwrap_or(s.enabled),
        link: b.link.unwrap_or(s.link),
        token: s.token,
    })?;
    app.notify.reload(&app.db)?;
    Ok(Json(json!({ "ok": true })))
}

async fn machine_ids(app: &App) -> Vec<String> {
    app.registry
        .machines()
        .await
        .iter()
        .map(|m| m.id.clone())
        .collect()
}

/// `also`: machine ids accepted besides those that exist.
async fn checked(app: &App, spec: RuleSpec, also: Vec<String>) -> ApiResult<String> {
    let mut known = machine_ids(app).await;
    known.extend(also);
    let spec = spec
        .validate(&known)
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    serde_json::to_string(&spec).map_err(ApiError::internal)
}

pub async fn create_rule(
    State(app): State<App>,
    Json(spec): Json<RuleSpec>,
) -> ApiResult<impl IntoResponse> {
    let spec = checked(&app, spec, Vec::new()).await?;
    let id = app
        .db
        .insert_notify_rule(&spec, MAX_RULES)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                format!("there are {MAX_RULES} rules already; delete one first"),
            )
        })?;
    app.notify.reload(&app.db)?;
    Ok(Json(json!({ "id": id })))
}

pub async fn update_rule(
    State(app): State<App>,
    Path(id): Path<i64>,
    Json(spec): Json<RuleSpec>,
) -> ApiResult<impl IntoResponse> {
    // A machine removed since keeps the rule saveable (say, to turn it off):
    // it covers nothing, and the settings show it as removed.
    let stored = app
        .db
        .notify_rules()?
        .into_iter()
        .find(|(i, _)| *i == id)
        .and_then(|(_, s)| serde_json::from_str::<RuleSpec>(&s).ok())
        .and_then(|s| s.machines)
        .unwrap_or_default();
    let spec = checked(&app, spec, stored).await?;
    if !app.db.update_notify_rule(id, &spec)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "rule not found"));
    }
    app.notify.reload(&app.db)?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn delete_rule(
    State(app): State<App>,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    if !app.db.delete_notify_rule(id)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "rule not found"));
    }
    app.notify.reload(&app.db)?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn test(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    check_available(&app)?;
    let Some(token) = app.db.notify_settings()?.token else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "connect a Switchboard source first",
        ));
    };
    app.notify
        .send(
            &token,
            &hello(
                &app,
                "Test from Driftwatch",
                "Notifications from Driftwatch reach this source.",
            ),
        )
        .await
        .map_err(refused)?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn history(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    Ok(Json(app.db.notify_log(100, true)?))
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;
    use http_body_util::BodyExt;

    use super::*;
    use crate::control::testing;

    async fn body(r: impl IntoResponse) -> (StatusCode, Value) {
        let r = r.into_response();
        let status = r.status();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    fn token_body(t: &str) -> Bytes {
        Bytes::from(serde_json::to_vec(&json!({ "token": t })).unwrap())
    }

    #[tokio::test]
    async fn connecting_a_source() {
        let (url, inbox) = testing::switchboard().await;
        let t = testing::app(Some(&url)).await;
        let app = t.app.clone();

        let e = set_token(State(app.clone()), token_body("nope"))
            .await
            .err()
            .unwrap();
        assert_eq!(body(e).await.0, StatusCode::BAD_REQUEST);
        let e = set_token(State(app.clone()), Bytes::from_static(b"{\"token\": 5}"))
            .await
            .err()
            .unwrap();
        let (status, v) = body(e).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!v.to_string().contains('5'), "no serde message: {v}");
        // Switchboard doesn't know it: not kept.
        let e = set_token(State(app.clone()), token_body("sb_bad_0123456789"))
            .await
            .err()
            .unwrap();
        let (status, v) = body(e).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(v["error"].as_str().unwrap().contains("doesn't know"));
        assert!(app.db.notify_settings().unwrap().token.is_none());

        let token = "sb_good_0123456789abcd";
        let (status, _) = body(
            set_token(State(app.clone()), token_body(token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, token);
        assert_eq!(got[0].1["title"], "Driftwatch is connected");
        assert!(app.notify.current().active());

        let (_, v) = body(show(State(app.clone())).await.unwrap()).await;
        assert_eq!(v["token"]["hint"], "abcd");
        assert!(
            !v.to_string().contains(token),
            "the token stays on the server"
        );
        assert_eq!(v["available"], true);

        body(test(State(app.clone())).await.unwrap()).await;
        assert_eq!(inbox.wait(1).await[0].1["title"], "Test from Driftwatch");

        body(delete_token(State(app.clone())).await.unwrap()).await;
        assert!(!app.notify.current().active());
    }

    #[tokio::test]
    async fn without_a_switchboard() {
        let t = testing::app(None).await;
        let e = set_token(State(t.app.clone()), token_body("sb_good_0123456789"))
            .await
            .err()
            .unwrap();
        assert_eq!(body(e).await.0, StatusCode::CONFLICT);
        let (_, v) = body(show(State(t.app.clone())).await.unwrap()).await;
        assert_eq!(v["available"], false);
    }

    #[tokio::test]
    async fn rules_are_checked() {
        let t = testing::app(None).await;
        let app = t.app.clone();
        let spec: RuleSpec = serde_json::from_value(json!({
            "name": "Down", "enabled": true, "priority": 5, "machines": ["pi"], "containers": null,
            "kind": { "type": "machineOffline", "afterSecs": 120, "recovery": true }
        }))
        .unwrap();
        let (_, v) = body(
            create_rule(State(app.clone()), Json(spec.clone()))
                .await
                .unwrap(),
        )
        .await;
        let id = v["id"].as_i64().unwrap();
        assert_eq!(app.notify.current().rules.len(), 1);

        let mut bad = spec.clone();
        bad.machines = Some(vec!["elsewhere".into()]);
        let e = update_rule(State(app.clone()), Path(id), Json(bad))
            .await
            .err()
            .unwrap();
        let (status, v) = body(e).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "unknown machine: elsewhere");

        // A machine the rule already names may be gone: it still saves.
        app.db
            .update_notify_rule(
                id,
                &serde_json::to_string(&RuleSpec {
                    machines: Some(vec!["removed".into()]),
                    ..spec.clone()
                })
                .unwrap(),
            )
            .unwrap();
        let off = RuleSpec {
            enabled: false,
            machines: Some(vec!["removed".into()]),
            ..spec.clone()
        };
        body(
            update_rule(State(app.clone()), Path(id), Json(off))
                .await
                .unwrap(),
        )
        .await;

        body(delete_rule(State(app.clone()), Path(id)).await.unwrap()).await;
        assert!(app.notify.current().rules.is_empty());
        let e = delete_rule(State(app.clone()), Path(id))
            .await
            .err()
            .unwrap();
        assert_eq!(body(e).await.0, StatusCode::NOT_FOUND);
    }
}
