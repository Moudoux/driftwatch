//! Passkey sign-in, sessions and invites. Single sign-on lives in `oidc.rs`
//! and shares the session and invite helpers here.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::api::ApiError;
use super::db::{Db, Principal};
use super::webauthn::{
    DiscoverableAuthentication, PasskeyRegistration, PublicKeyCredential,
    RegisterPublicKeyCredential, Stored, b64, unb64,
};
use super::{App, AppState};

pub(super) const SESSION_TTL: i64 = 30 * 24 * 3600;
const CHALLENGE_TTL: Duration = Duration::from_secs(300);
const MAX_PENDING: usize = 256;

enum Ceremony {
    Login(DiscoverableAuthentication),
    Register {
        state: PasskeyRegistration,
        invite_hash: Option<Vec<u8>>,
    },
}

struct Pending {
    ceremony: Ceremony,
    expires: Instant,
}

#[derive(Default)]
pub struct Challenges(Mutex<HashMap<String, Pending>>);

impl Challenges {
    fn insert(&self, ceremony: Ceremony) -> Result<String, ApiError> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, p| p.expires > now);
        if map.len() >= MAX_PENDING {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too many pending sign-in attempts",
            ));
        }
        let id = random_token();
        map.insert(
            id.clone(),
            Pending {
                ceremony,
                expires: now + CHALLENGE_TTL,
            },
        );
        Ok(id)
    }

    fn take(&self, id: &str) -> Option<Pending> {
        let p = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)?;
        (p.expires > Instant::now()).then_some(p)
    }
}

pub(super) fn random_bytes() -> Vec<u8> {
    let mut b = vec![0u8; 32];
    rand::fill(&mut b[..]);
    b
}

pub(super) fn random_token() -> String {
    b64(&random_bytes())
}

pub(super) fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub fn create_invite(db: &Db, ttl_secs: i64) -> Result<(String, i64)> {
    let token = random_token();
    let expires = db.create_invite(&hash(&token), ttl_secs)?;
    Ok((token, expires))
}

/// The signed-in session, available to handlers behind `require_session`.
#[derive(Clone)]
pub struct Session {
    pub principal: Principal,
    pub token_hash: Vec<u8>,
}

fn cookie_name(app: &AppState) -> &'static str {
    // The __Host- prefix pins the cookie to this exact origin, but needs https.
    if app.secure_cookies {
        "__Host-dw_session"
    } else {
        "dw_session"
    }
}

fn session_token(app: &AppState, headers: &HeaderMap) -> Option<String> {
    let name = cookie_name(app);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

pub(super) fn current_session(app: &AppState, headers: &HeaderMap) -> Option<Session> {
    let token = session_token(app, headers)?;
    let token_hash = hash(&token);
    let principal = app.db.session(&token_hash).ok()??;
    Some(Session {
        principal,
        token_hash,
    })
}

pub(super) fn session_cookie(app: &AppState, token: &str, max_age: i64) -> String {
    format!(
        "{}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{}",
        cookie_name(app),
        if app.secure_cookies { "; Secure" } else { "" }
    )
}

/// Starts a session and returns its `Set-Cookie` value.
pub(super) fn start_session(app: &AppState, principal: &Principal) -> Result<String, ApiError> {
    let token = random_token();
    match principal {
        Principal::Passkey(id) => app.db.create_session(&hash(&token), id, SESSION_TTL)?,
        Principal::Identity(id) => {
            app.db
                .create_identity_session(&hash(&token), *id, SESSION_TTL)?
        }
    }
    Ok(session_cookie(app, &token, SESSION_TTL))
}

/// Whether passkeys may be used to sign in. Turning them off only takes
/// effect once single sign-on is a working way in: an identity is linked, or
/// auto-register lets the provider's users in without one. So a fresh
/// install can't lock itself out.
pub(super) fn passkey_login_enabled(app: &AppState) -> Result<bool, ApiError> {
    if app.cfg.oidc.passkey_login {
        return Ok(true);
    }
    Ok(match &app.oidc {
        Some(o) => !o.auto_register() && app.db.identity_count(o.issuer())? == 0,
        None => true,
    })
}

/// No passkey and no usable linked identity yet: only an invite gets you in.
/// With auto-register on, single sign-on gets you in without any setup.
fn setup_required(app: &AppState) -> Result<bool, ApiError> {
    let identities = match &app.oidc {
        Some(o) if o.auto_register() => return Ok(false),
        Some(o) => app.db.identity_count(o.issuer())?,
        None => 0,
    };
    Ok(app.db.passkey_count()? == 0 && identities == 0)
}

/// Requests that change state must come from our own origin. Browsers always
/// send `Origin` on such requests; together with SameSite=Strict cookies and
/// JSON bodies this closes off CSRF.
fn origin_ok(app: &AppState, req: &Request) -> bool {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    match req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        Some(o) => o == app.rp.origin,
        None => false,
    }
}

/// For what has no session, such as `/mcp` and `/api/v1`: a browser page on
/// another origin must not reach it, also not with a GET. Programs send no
/// `Origin` at all.
pub(super) fn origin_allowed(app: &AppState, headers: &HeaderMap) -> bool {
    match headers.get(header::ORIGIN) {
        None => true,
        Some(o) => o.to_str().is_ok_and(|o| o == app.rp.origin),
    }
}

pub async fn require_session(State(app): State<App>, mut req: Request, next: Next) -> Response {
    if !origin_ok(&app, &req) {
        return ApiError::new(StatusCode::FORBIDDEN, "cross-origin request rejected")
            .into_response();
    }
    match current_session(&app, req.headers()) {
        Some(s) => {
            req.extensions_mut().insert(s);
            next.run(req).await
        }
        None => ApiError::new(StatusCode::UNAUTHORIZED, "sign in required").into_response(),
    }
}

pub async fn check_origin(State(app): State<App>, req: Request, next: Next) -> Response {
    if !origin_ok(&app, &req) {
        return ApiError::new(StatusCode::FORBIDDEN, "cross-origin request rejected")
            .into_response();
    }
    next.run(req).await
}

// ---- handlers ----

pub async fn status(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(json!({
        "authenticated": current_session(&app, &headers).is_some(),
        "setupRequired": setup_required(&app)?,
        "rpId": app.rp.id,
        "version": crate::VERSION,
        "passkeyLogin": passkey_login_enabled(&app)?,
        "oidc": app.oidc.as_ref().map(|_| json!({ "label": app.cfg.oidc.button_label })),
    })))
}

fn require_passkey_login(app: &AppState) -> Result<(), ApiError> {
    if passkey_login_enabled(app)? {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "passkey sign-in is turned off; use single sign-on or an invite link",
        ))
    }
}

pub async fn login_begin(State(app): State<App>) -> Result<impl IntoResponse, ApiError> {
    require_passkey_login(&app)?;
    let (options, state) = app.rp.start_login().map_err(ApiError::internal)?;
    let id = app.challenges.insert(Ceremony::Login(state))?;
    Ok(Json(json!({ "challengeId": id, "options": options })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginFinish {
    challenge_id: String,
    credential: PublicKeyCredential,
}

pub async fn login_finish(
    State(app): State<App>,
    Json(body): Json<LoginFinish>,
) -> Result<Response, ApiError> {
    require_passkey_login(&app)?;
    let Some(Pending {
        ceremony: Ceremony::Login(state),
        ..
    }) = app.challenges.take(&body.challenge_id)
    else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "sign-in attempt expired, please try again",
        ));
    };
    let id = body.credential.raw_id.clone();
    let pk = app.db.passkey(&id)?.ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "this passkey is not registered here",
        )
    })?;
    let stored = match &pk.credential {
        Some(json) => Stored::Passkey(json),
        None => Stored::Legacy {
            cose: &pk.public_key,
            sign_count: pk.sign_count,
        },
    };
    let (passkey, count) = app
        .rp
        .finish_login(&body.credential, state, stored)
        .map_err(|e| {
            tracing::warn!("passkey sign-in failed: {e:#}");
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                format!("passkey verification failed: {e}"),
            )
        })?;
    if pk.credential.is_none() {
        tracing::info!("converted passkey '{}' to the webauthn-rs format", pk.name);
    }
    let json = serde_json::to_string(&passkey).map_err(ApiError::internal)?;
    app.db.passkey_used(&id, count, &json)?;
    let cookie = start_session(&app, &Principal::Passkey(id))?;
    tracing::info!("signed in with passkey '{}'", pk.name);
    Ok(([(header::SET_COOKIE, cookie)], Json(json!({ "ok": true }))).into_response())
}

#[derive(Deserialize, Default)]
pub struct RegisterBegin {
    invite: Option<String>,
}

pub async fn register_begin(
    State(app): State<App>,
    headers: HeaderMap,
    body: Option<Json<RegisterBegin>>,
) -> Result<impl IntoResponse, ApiError> {
    let invite = body.and_then(|b| b.0.invite).filter(|s| !s.is_empty());
    let invite_hash = match (current_session(&app, &headers), invite) {
        (Some(_), _) => None,
        (None, Some(token)) => {
            let h = hash(&token);
            if !app.db.invite_valid(&h)? {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "this invite link is invalid, used or expired",
                ));
            }
            Some(h)
        }
        (None, None) => {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "an invite link or a session is required",
            ));
        }
    };
    let user_handle =
        unb64(&app.db.meta_get("user_handle")?.unwrap_or_default()).map_err(ApiError::internal)?;
    let exclude: Vec<Vec<u8>> = app.db.passkeys()?.into_iter().map(|p| p.id).collect();
    let (options, state) = app
        .rp
        .start_registration(&user_handle, exclude)
        .map_err(ApiError::internal)?;
    let id = app
        .challenges
        .insert(Ceremony::Register { state, invite_hash })?;
    Ok(Json(json!({ "challengeId": id, "options": options })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterFinish {
    challenge_id: String,
    name: String,
    credential: RegisterPublicKeyCredential,
}

pub async fn register_finish(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<RegisterFinish>,
) -> Result<Response, ApiError> {
    let pending = app.challenges.take(&body.challenge_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "registration expired, please try again",
        )
    })?;
    let Ceremony::Register { state, invite_hash } = pending.ceremony else {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "wrong ceremony"));
    };
    let session = current_session(&app, &headers);
    if session.is_none() && invite_hash.is_none() {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "sign in required"));
    }
    let passkey = app
        .rp
        .finish_registration(&body.credential, &state)
        .map_err(|e| {
            tracing::warn!("passkey registration failed: {e:#}");
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("passkey verification failed: {e}"),
            )
        })?;
    if let Some(h) = &invite_hash
        && !app.db.consume_invite(h)?
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "this invite link was already used or has expired",
        ));
    }
    let name = clean_name(&body.name, "Passkey");
    let id = passkey.cred_id().to_vec();
    let json = serde_json::to_string(&passkey).map_err(ApiError::internal)?;
    app.db.insert_passkey(&id, &name, &json)?;
    tracing::info!("registered passkey '{name}'");
    let mut res = Json(json!({ "ok": true })).into_response();
    if session.is_none() {
        let cookie = start_session(&app, &Principal::Passkey(id))?;
        res.headers_mut().insert(
            header::SET_COOKIE,
            cookie.parse().map_err(ApiError::internal)?,
        );
    }
    Ok(res)
}

pub async fn logout(State(app): State<App>, headers: HeaderMap) -> Result<Response, ApiError> {
    if let Some(token) = session_token(&app, &headers) {
        app.db.delete_session(&hash(&token))?;
    }
    Ok((
        [(header::SET_COOKIE, session_cookie(&app, "", 0))],
        Json(json!({ "ok": true })),
    )
        .into_response())
}

pub fn clean_name(s: &str, fallback: &str) -> String {
    let s: String = s
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if s.is_empty() {
        fallback.to_string()
    } else {
        s
    }
}
