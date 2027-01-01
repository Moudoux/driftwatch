//! OpenID Connect single sign-on: the authorization code flow with PKCE
//! (S256), `state` and `nonce`, for a confidential client. Endpoints and keys
//! are discovered from `<issuer>/.well-known/openid-configuration`; `client`
//! fetches them, exchanges the code and checks the ID token (signature against
//! the provider's JWKS with an algorithm allowlist, `iss`, `aud`, `azp`, `exp`,
//! `nbf`, `iat`, `nonce`, `at_hash`) with `jsonwebtoken`.
//!
//! An identity is keyed by (issuer, `sub`) and is only accepted once it is
//! linked: from the settings page while signed in, through an invite link, or
//! (with `DRIFTWATCH_OIDC_AUTO_REGISTER=true`) automatically on its first
//! sign-in. `DRIFTWATCH_OIDC_ALLOWED_GROUPS` additionally requires one of the
//! listed groups in the ID token's `groups` claim.
//!
//! The flow's secrets (state, nonce, PKCE verifier) stay in memory on the
//! server, like the passkey challenges. The browser only carries an opaque,
//! single-use flow id in a short-lived `SameSite=Lax` cookie, which survives
//! the top-level redirect back from the provider.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;

use super::api::ApiError;
use super::auth::{self, Session, current_session, hash};
use super::db::Principal;
use super::{App, AppState};
use crate::config::OidcConfig;

mod client;

const FLOW_TTL: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 256;

pub const CALLBACK_PATH: &str = "/api/auth/oidc/callback";

/// What a finished sign-in is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Purpose {
    /// Sign in with an already linked identity.
    Login,
    /// Link the identity to the account of this (hashed) session token.
    Link { session_hash: Vec<u8> },
    /// Link the identity through a one-time invite (hashed token) and sign in.
    Invite { invite_hash: Vec<u8> },
}

struct Flow {
    state: String,
    nonce: String,
    /// The PKCE code verifier; only its S256 challenge left the server.
    verifier: String,
    purpose: Purpose,
    expires: Instant,
}

/// A verified identity from the provider.
#[derive(Debug, Clone)]
pub struct Verified {
    pub subject: String,
    pub name: String,
    /// The `groups` claim, empty if the provider sent none.
    pub groups: Vec<String>,
}

/// Why a callback was rejected. `code()` is what the UI gets to show.
#[derive(Debug)]
pub enum Rejection {
    /// No matching flow: expired, already used, or started in another browser.
    Expired,
    /// The `state` parameter does not match this browser's flow.
    State,
    /// The provider returned an error (e.g. the user cancelled).
    Provider(String),
    /// Code exchange or ID token verification failed.
    Failed(String),
    /// Valid identity, but not linked to this Driftwatch.
    NotLinked,
    /// The invite was used up or expired in the meantime.
    Invite,
    /// Not in any of `DRIFTWATCH_OIDC_ALLOWED_GROUPS`.
    Groups,
}

impl Rejection {
    pub fn code(&self) -> &'static str {
        match self {
            Rejection::Expired => "expired",
            Rejection::State => "state",
            Rejection::Provider(_) => "provider",
            Rejection::Failed(_) => "failed",
            Rejection::NotLinked => "not_linked",
            Rejection::Invite => "invite",
            Rejection::Groups => "groups",
        }
    }
}

pub struct Oidc {
    /// Kept exactly as configured: `iss` must match it byte for byte.
    issuer: String,
    allowed_groups: Vec<String>,
    auto_register: bool,
    redirect: String,
    client: client::Client,
    flows: Mutex<HashMap<String, Flow>>,
}

pub(super) fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn sha(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

impl Oidc {
    /// Builds the OIDC client from the configuration, or returns `None` when
    /// no issuer is set. Talks to nobody yet: discovery happens on first use,
    /// so an unreachable provider doesn't stop the server from starting.
    pub fn from_config(cfg: &OidcConfig, public_origin: &str) -> Result<Option<Self>> {
        let Some(issuer) = cfg
            .issuer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let url = Url::parse(issuer).context("DRIFTWATCH_OIDC_ISSUER is not a URL")?;
        if url.scheme() != "https" && !url.host_str().is_some_and(is_loopback) {
            bail!("DRIFTWATCH_OIDC_ISSUER must use https");
        }
        let client_id = cfg
            .client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("DRIFTWATCH_OIDC_CLIENT_ID is required when DRIFTWATCH_OIDC_ISSUER is set")?;
        let client_secret = crate::config::read_secret(
            "DRIFTWATCH_OIDC_CLIENT_SECRET",
            cfg.client_secret.as_deref(),
            cfg.client_secret_file.as_deref(),
        )?
        .context("DRIFTWATCH_OIDC_CLIENT_SECRET is required when DRIFTWATCH_OIDC_ISSUER is set")?;
        let extra_ca = match &cfg.ca_file {
            Some(path) => Some(
                std::fs::read_to_string(path)
                    .with_context(|| format!("read DRIFTWATCH_OIDC_CA_FILE {}", path.display()))?,
            ),
            None => None,
        };
        let tls = crate::pki::web_client_config(extra_ca.as_deref())
            .context("DRIFTWATCH_OIDC_CA_FILE")?;
        let mut scopes: Vec<String> = cfg
            .scopes
            .split([' ', ','])
            .filter(|s| !s.is_empty() && *s != "openid")
            .map(String::from)
            .collect();
        let allowed_groups: Vec<String> = cfg
            .allowed_groups
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(String::from)
            .collect();
        if !allowed_groups.is_empty() {
            scopes.push("groups".into());
        }
        let mut seen = std::collections::HashSet::new();
        scopes.retain(|s| seen.insert(s.clone()));
        let redirect = format!("{public_origin}{CALLBACK_PATH}");
        Url::parse(&redirect).context("DRIFTWATCH_PUBLIC_URL")?;
        Ok(Some(Oidc {
            client: client::Client::new(
                issuer.to_string(),
                client_id.to_string(),
                client_secret,
                redirect.clone(),
                scopes,
                tls,
            ),
            issuer: issuer.to_string(),
            allowed_groups,
            auto_register: cfg.auto_register,
            redirect,
            flows: Default::default(),
        }))
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    pub fn redirect_url(&self) -> &str {
        &self.redirect
    }

    /// Unknown identities are linked on their first sign-in.
    pub fn auto_register(&self) -> bool {
        self.auto_register
    }

    pub fn allowed_groups(&self) -> &[String] {
        &self.allowed_groups
    }

    /// With allowed groups configured, the identity needs at least one.
    fn group_ok(&self, groups: &[String]) -> bool {
        self.allowed_groups.is_empty() || groups.iter().any(|g| self.allowed_groups.contains(g))
    }

    fn flows(&self) -> std::sync::MutexGuard<'_, HashMap<String, Flow>> {
        self.flows.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts a flow: returns the flow id (for the cookie) and the provider's
    /// authorization URL to send the browser to.
    pub async fn begin(&self, purpose: Purpose) -> Result<(String, Url), ApiError> {
        let state = auth::random_token();
        let nonce = auth::random_token();
        // 32 random bytes, 43 characters: RFC 7636's minimum length.
        let verifier = auth::random_token();
        let url = self
            .client
            .authorize_url(&state, &nonce, &verifier)
            .await
            .map_err(|e| {
                tracing::warn!("single sign-on unavailable: {e:#}");
                ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "the single sign-on provider is unreachable",
                )
            })?;

        let id = auth::random_token();
        let now = Instant::now();
        let mut flows = self.flows();
        flows.retain(|_, f| f.expires > now);
        if flows.len() >= MAX_PENDING {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too many pending sign-in attempts",
            ));
        }
        flows.insert(
            id.clone(),
            Flow {
                state,
                nonce,
                verifier,
                purpose,
                expires: now + FLOW_TTL,
            },
        );
        Ok((id, url))
    }

    /// Finishes a flow from the provider's redirect. The flow is single use:
    /// it is removed whether or not the callback checks out.
    pub async fn complete(
        &self,
        flow_id: Option<&str>,
        q: &CallbackQuery,
    ) -> Result<(Purpose, Verified), Rejection> {
        let flow = flow_id
            .and_then(|id| self.flows().remove(id))
            .filter(|f| f.expires > Instant::now())
            .ok_or(Rejection::Expired)?;
        // Compare digests so the comparison time says nothing about the state.
        if q.state.as_deref().map(sha) != Some(sha(&flow.state)) {
            return Err(Rejection::State);
        }
        if let Some(err) = &q.error {
            let detail = q.error_description.as_deref().unwrap_or_default();
            return Err(Rejection::Provider(format!("{err} {detail}").trim().into()));
        }
        let code = q
            .code
            .as_deref()
            .filter(|c| !c.is_empty())
            .ok_or_else(|| Rejection::Failed("no authorization code".into()))?;

        let claims = self
            .client
            .exchange(code, &flow.verifier, &flow.nonce)
            .await
            .map_err(|e| Rejection::Failed(format!("{e:#}")))?;
        let groups = claims.groups();
        let name = claims
            .preferred_username
            .or(claims.email)
            .or(claims.name)
            .unwrap_or_else(|| claims.sub.clone());
        Ok((
            flow.purpose,
            Verified {
                subject: claims.sub,
                name: auth::clean_name(&name, "Single sign-on"),
                groups,
            },
        ))
    }
}

/// What a successful callback did.
#[derive(Debug)]
pub enum Outcome {
    /// Signed in; carries the session's `Set-Cookie` value.
    SignedIn(String),
    /// Linked to the signed-in account.
    Linked,
}

/// Applies a verified identity: only linked identities may sign in (unknown
/// ones are linked first when auto-register is on), and linking needs a live
/// session or an unused invite. Allowed groups, when set, gate every purpose:
/// an identity outside them could never sign in, so it isn't linked either.
pub fn finish(app: &AppState, purpose: &Purpose, who: &Verified) -> Result<Outcome, Rejection> {
    let oidc = app.oidc.as_ref().ok_or(Rejection::Expired)?;
    let issuer = oidc.issuer();
    if !oidc.group_ok(&who.groups) {
        return Err(Rejection::Groups);
    }
    let internal = |e: anyhow::Error| {
        tracing::error!("single sign-on: {e:#}");
        Rejection::Failed("internal error".into())
    };
    let session = |id: i64| {
        auth::start_session(app, &Principal::Identity(id))
            .map_err(|_| Rejection::Failed("could not start a session".into()))
    };
    match purpose {
        Purpose::Login => {
            let row = app.db.identity(issuer, &who.subject).map_err(internal)?;
            let Some(row) = row else {
                if !oidc.auto_register() {
                    return Err(Rejection::NotLinked);
                }
                // Link and start the session in one transaction.
                let token = auth::random_token();
                app.db
                    .register_identity(
                        issuer,
                        &who.subject,
                        &who.name,
                        &hash(&token),
                        auth::SESSION_TTL,
                    )
                    .map_err(internal)?;
                tracing::info!(
                    "linked single sign-on identity '{}' on first sign-in (auto-register)",
                    who.name
                );
                return Ok(Outcome::SignedIn(auth::session_cookie(
                    app,
                    &token,
                    auth::SESSION_TTL,
                )));
            };
            app.db.identity_used(row.id, &who.name).map_err(internal)?;
            tracing::info!("signed in with single sign-on as '{}'", who.name);
            Ok(Outcome::SignedIn(session(row.id)?))
        }
        Purpose::Link { session_hash } => {
            // The session cookie is SameSite=Strict and may not come back on
            // the provider's redirect, so the session was captured at begin.
            if app.db.session(session_hash).map_err(internal)?.is_none() {
                return Err(Rejection::Expired);
            }
            app.db
                .link_identity(issuer, &who.subject, &who.name)
                .map_err(internal)?;
            tracing::info!("linked single sign-on identity '{}'", who.name);
            Ok(Outcome::Linked)
        }
        Purpose::Invite { invite_hash } => {
            if !app.db.consume_invite(invite_hash).map_err(internal)? {
                return Err(Rejection::Invite);
            }
            let id = app
                .db
                .link_identity(issuer, &who.subject, &who.name)
                .map_err(internal)?;
            tracing::info!(
                "linked single sign-on identity '{}' with an invite",
                who.name
            );
            Ok(Outcome::SignedIn(session(id)?))
        }
    }
}

// ---- cookies ----

fn flow_cookie_name(app: &AppState) -> &'static str {
    if app.secure_cookies {
        "__Host-dw_oidc"
    } else {
        "dw_oidc"
    }
}

/// Lax, not Strict: it has to come back on the top-level redirect from the
/// provider, which is a cross-site navigation.
fn flow_cookie(app: &AppState, value: &str, max_age: u64) -> String {
    format!(
        "{}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{}",
        flow_cookie_name(app),
        if app.secure_cookies { "; Secure" } else { "" }
    )
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

// ---- handlers ----

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Login,
    Link,
    Invite,
}

#[derive(Deserialize)]
pub struct BeginRequest {
    mode: Mode,
    invite: Option<String>,
}

/// `POST /api/auth/oidc/begin`: a JSON call from the UI (so it passes the
/// Origin check), which then navigates to the returned URL.
pub async fn begin(
    State(app): State<App>,
    headers: HeaderMap,
    Json(req): Json<BeginRequest>,
) -> Result<Response, ApiError> {
    let oidc = app
        .oidc
        .as_ref()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "single sign-on is not configured"))?;
    let purpose = match req.mode {
        Mode::Login => Purpose::Login,
        Mode::Link => {
            let s = current_session(&app, &headers)
                .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "sign in required"))?;
            Purpose::Link {
                session_hash: s.token_hash,
            }
        }
        Mode::Invite => {
            let token = req.invite.filter(|t| !t.is_empty()).ok_or_else(|| {
                ApiError::new(StatusCode::BAD_REQUEST, "an invite token is required")
            })?;
            let h = hash(&token);
            if !app.db.invite_valid(&h)? {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "this invite link is invalid, used or expired",
                ));
            }
            Purpose::Invite { invite_hash: h }
        }
    };
    let (id, url) = oidc.begin(purpose).await?;
    Ok((
        [(
            header::SET_COOKIE,
            flow_cookie(&app, &id, FLOW_TTL.as_secs()),
        )],
        Json(json!({ "url": url.as_str() })),
    )
        .into_response())
}

#[derive(Deserialize, Default)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// `GET /api/auth/oidc/callback`: the provider redirects the browser here.
/// It is a GET, so the Origin check (which only guards state-changing
/// methods) lets it through; the flow cookie and `state` protect it instead.
pub async fn callback(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let Some(oidc) = app.oidc.as_ref() else {
        return (StatusCode::NOT_FOUND, "single sign-on is not configured").into_response();
    };
    let flow_id = cookie_value(&headers, flow_cookie_name(&app));
    let result = match oidc.complete(flow_id.as_deref(), &q).await {
        Ok((purpose, who)) => finish(&app, &purpose, &who).map(|o| (purpose, o)),
        Err(e) => Err(e),
    };
    let mut cookies = vec![flow_cookie(&app, "", 0)];
    let target = match result {
        Ok((_, Outcome::SignedIn(cookie))) => {
            cookies.push(cookie);
            "/#/".to_string()
        }
        Ok((_, Outcome::Linked)) => "/?sso=linked#/admin/passkeys".to_string(),
        Err(e) => {
            match &e {
                Rejection::Provider(m) | Rejection::Failed(m) => {
                    tracing::warn!("single sign-on failed: {m}")
                }
                other => tracing::warn!("single sign-on rejected: {}", other.code()),
            }
            // Send linking errors back to the settings page if still signed in.
            let back = if current_session(&app, &headers).is_some() {
                "#/admin/passkeys"
            } else {
                "#/"
            };
            format!("/?sso_error={}{back}", e.code())
        }
    };
    redirect_page(&target, cookies)
}

/// Returns a tiny page that moves on to `target` itself. A plain 302 would
/// keep the cross-site redirect chain going, and some browsers then hold
/// back the new SameSite=Strict session cookie on the next request.
fn redirect_page(target: &str, cookies: Vec<String>) -> Response {
    let body = format!(
        "<!doctype html><meta charset=utf-8><meta http-equiv=refresh content=\"0;url={target}\"><title>Signing in</title><a href=\"{target}\">Continue</a>"
    );
    let mut res = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response();
    for c in cookies {
        if let Ok(v) = HeaderValue::from_str(&c) {
            res.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    res
}

pub async fn list_identities(
    State(app): State<App>,
    Extension(s): Extension<Session>,
) -> Result<impl IntoResponse, ApiError> {
    let issuer = app.oidc.as_ref().map(|o| o.issuer());
    let list: Vec<_> = app
        .db
        .identities()?
        .into_iter()
        .map(|i| {
            json!({
                "id": i.id,
                "name": i.name,
                "subject": i.subject,
                "issuer": i.issuer,
                "active": Some(i.issuer.as_str()) == issuer,
                "createdAt": i.created_at,
                "lastUsedAt": i.last_used_at,
                "current": s.principal == Principal::Identity(i.id),
            })
        })
        .collect();
    Ok(Json(json!({
        "enabled": app.oidc.is_some(),
        "label": app.cfg.oidc.button_label,
        "issuer": issuer,
        "redirectUrl": app.oidc.as_ref().map(|o| o.redirect_url()),
        "passkeyLogin": auth::passkey_login_enabled(&app)?,
        "autoRegister": app.oidc.as_ref().is_some_and(|o| o.auto_register()),
        "allowedGroups": app.oidc.as_ref().map(|o| o.allowed_groups()).unwrap_or_default(),
        "identities": list,
    })))
}

pub async fn delete_identity(
    State(app): State<App>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, ApiError> {
    let issuer = app.oidc.as_ref().map(|o| o.issuer());
    let sso_open = app.oidc.as_ref().is_some_and(|o| o.auto_register());
    app.db
        .delete_identity(id, issuer, sso_open)?
        .map_err(|e| ApiError::new(StatusCode::CONFLICT, e))?;
    tracing::info!("unlinked single sign-on identity {id}");
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    //! End-to-end tests of the flow against an in-process fake provider that
    //! signs ID tokens (ES256 by default), checks client authentication and
    //! PKCE, and can rotate its keys or misbehave.

    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::extract::{Form, State};
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use base64::Engine;
    use clap::Parser;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use url::Url;

    use super::super::auth::{self, hash};
    use super::super::db::{Db, Principal};
    use super::super::webauthn::b64;
    use super::super::{App, AppState, load_or_create_ca, machines::Registry, webauthn};
    use super::client::tests::{TestKey, at_hash};
    use super::*;
    use crate::config::Cli;

    const CLIENT_ID: &str = "driftwatch-test";
    const CLIENT_SECRET: &str = "test-secret";

    #[derive(Default)]
    struct Grant {
        challenge: String,
        nonce: String,
        sub: String,
        /// The `groups` claim to put in the ID token, if any.
        groups: Option<serde_json::Value>,
        /// Sign the ID token with this `iss` instead of the provider's own.
        iss: Option<String>,
        /// Claims to set (or, with `null`, remove) in the ID token.
        overrides: Vec<(&'static str, Value)>,
    }

    /// How the fake provider behaves; tests change it as they go.
    struct Settings {
        /// The signing key and its key ID; the JWKS publishes it.
        key: (String, TestKey),
        /// Sign with this key instead of the published one (key ID, key).
        signer: Option<(String, TestKey)>,
        /// The `issuer` the discovery document claims, if not its own.
        discovery_issuer: Option<String>,
        /// Only offer client_secret_post at the token endpoint.
        post_only: bool,
        jwks_fetches: usize,
    }

    struct Provider {
        issuer: String,
        settings: Mutex<Settings>,
        grants: Mutex<HashMap<String, Grant>>,
    }

    impl Provider {
        fn st(&self) -> std::sync::MutexGuard<'_, Settings> {
            self.settings.lock().unwrap()
        }

        fn id_token(&self, g: &Grant, access_token: &str) -> String {
            let now = super::super::db::now();
            let mut claims = json!({ "iss": g.iss.as_deref().unwrap_or(&self.issuer),
                "sub": g.sub, "aud": CLIENT_ID,
                "iat": now, "exp": now + 300, "nonce": g.nonce,
                "preferred_username": format!("{}-name", g.sub) });
            if let Some(groups) = &g.groups {
                claims["groups"] = groups.clone();
            }
            let st = self.st();
            let (kid, key) = st.signer.as_ref().unwrap_or(&st.key);
            claims["at_hash"] = json!(at_hash(key, access_token));
            for (name, value) in &g.overrides {
                if value.is_null() {
                    claims.as_object_mut().unwrap().remove(*name);
                } else {
                    claims[*name] = value.clone();
                }
            }
            key.sign(kid, &claims)
        }
    }

    fn token_error() -> axum::response::Response {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_grant" })),
        )
            .into_response()
    }

    async fn token(
        State(p): State<Arc<Provider>>,
        headers: HeaderMap,
        Form(f): Form<HashMap<String, String>>,
    ) -> axum::response::Response {
        let auth_ok = if p.st().post_only {
            f.get("client_id").map(String::as_str) == Some(CLIENT_ID)
                && f.get("client_secret").map(String::as_str) == Some(CLIENT_SECRET)
                && headers.get(header::AUTHORIZATION).is_none()
        } else {
            let basic = base64::engine::general_purpose::STANDARD
                .encode(format!("{CLIENT_ID}:{CLIENT_SECRET}"));
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                == Some(format!("Basic {basic}").as_str())
                && !f.contains_key("client_secret")
        };
        let grant = f
            .get("code")
            .and_then(|c| p.grants.lock().unwrap().remove(c));
        let (Some(grant), true) = (grant, auth_ok) else {
            return token_error();
        };
        let verifier = f.get("code_verifier").cloned().unwrap_or_default();
        if b64(&Sha256::digest(verifier.as_bytes())) != grant.challenge
            || f.get("grant_type").map(String::as_str) != Some("authorization_code")
            || f.get("redirect_uri").map(String::as_str)
                != Some("http://localhost:8080/api/auth/oidc/callback")
        {
            return token_error();
        }
        Json(
            json!({ "access_token": "at", "token_type": "Bearer", "expires_in": 60,
                     "id_token": p.id_token(&grant, "at") }),
        )
        .into_response()
    }

    async fn provider() -> Arc<Provider> {
        provider_with(TestKey::p256()).await
    }

    async fn provider_with(key: TestKey) -> Arc<Provider> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let p = Arc::new(Provider {
            issuer: issuer.clone(),
            settings: Mutex::new(Settings {
                key: ("k1".into(), key),
                signer: None,
                discovery_issuer: None,
                post_only: false,
                jwks_fetches: 0,
            }),
            grants: Default::default(),
        });
        let discovery = |State(p): State<Arc<Provider>>| async move {
            let st = p.st();
            let auth = if st.post_only {
                "client_secret_post"
            } else {
                "client_secret_basic"
            };
            Json(json!({
                "issuer": st.discovery_issuer.as_deref().unwrap_or(&p.issuer),
                "authorization_endpoint": format!("{}/authorize", p.issuer),
                "token_endpoint": format!("{}/token", p.issuer),
                "jwks_uri": format!("{}/jwks", p.issuer),
                "response_types_supported": ["code"],
                "subject_types_supported": ["public"],
                "id_token_signing_alg_values_supported": ["ES256", "RS256", "EdDSA"],
                "token_endpoint_auth_methods_supported": [auth],
            }))
        };
        let jwks = |State(p): State<Arc<Provider>>| async move {
            let mut st = p.st();
            st.jwks_fetches += 1;
            let (kid, key) = &st.key;
            Json(json!({ "keys": [key.jwk(kid)] }))
        };
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/jwks", get(jwks))
            .route("/token", post(token))
            .with_state(p.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        p
    }

    struct TestApp {
        app: App,
        dir: std::path::PathBuf,
    }

    impl Drop for TestApp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn test_app(issuer: &str, extra: &[&str]) -> TestApp {
        let dir = std::env::temp_dir().join(format!("driftwatch-oidc-{}", auth::random_token()));
        let mut args = vec![
            "driftwatch",
            "--mode",
            "control",
            "--public-url",
            "http://localhost:8080",
            "--data-dir",
            dir.to_str().unwrap(),
            "--oidc-issuer",
            issuer,
            "--oidc-client-id",
            CLIENT_ID,
            "--oidc-client-secret",
            CLIENT_SECRET,
        ];
        args.extend_from_slice(extra);
        let cfg = Cli::parse_from(args).control;
        let db = Db::open(&dir.join("driftwatch.db")).unwrap();
        let ca = load_or_create_ca(&db).unwrap();
        let control = ca.issue_control().unwrap();
        let tls =
            crate::pki::client_config(&ca.cert_pem, &control.cert_pem, &control.key_pem).unwrap();
        let notify = crate::control::notify::Notifier::new(
            None,
            crate::pki::web_client_config(None).unwrap(),
            &db,
        )
        .unwrap();
        let app = Arc::new(AppState {
            jobs: crate::control::jobs::Jobs::new(None),
            notify,
            power: crate::control::power::Power::new(crate::pki::web_client_config(None).unwrap()),
            host_state: None,
            rp: webauthn::RelyingParty::new("localhost", "http://localhost:8080").unwrap(),
            secure_cookies: false,
            search_domain: None,
            challenges: Default::default(),
            local: None,
            registry: Arc::new(Registry::default()),
            oidc: Oidc::from_config(&cfg.oidc, "http://localhost:8080").unwrap(),
            db,
            ca,
            tls,
            cfg,
        });
        TestApp { app, dir }
    }

    fn cookie_header(pairs: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        if !pairs.is_empty() {
            h.insert(header::COOKIE, pairs.join("; ").parse().unwrap());
        }
        h
    }

    fn set_cookies(res: &axum::response::Response) -> Vec<String> {
        res.headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect()
    }

    /// Starts a flow through the begin handler; returns the flow cookie pair
    /// and the authorization URL's parameters.
    async fn start(
        t: &TestApp,
        mode: &str,
        invite: Option<&str>,
        cookies: &[&str],
    ) -> (String, HashMap<String, String>) {
        let req: BeginRequest =
            serde_json::from_value(json!({ "mode": mode, "invite": invite })).unwrap();
        let res = begin(State(t.app.clone()), cookie_header(cookies), Json(req))
            .await
            .unwrap_or_else(|e| panic!("begin failed: {}", e.into_response().status()));
        let flow = set_cookies(&res)[0].split(';').next().unwrap().to_string();
        assert!(flow.starts_with("dw_oidc="));
        assert!(set_cookies(&res)[0].contains("SameSite=Lax"));
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let url = Url::parse(v["url"].as_str().unwrap()).unwrap();
        let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["response_type"], "code");
        assert_eq!(
            params["redirect_uri"],
            "http://localhost:8080/api/auth/oidc/callback"
        );
        assert!(params["scope"].split(' ').any(|s| s == "openid"));
        (flow, params)
    }

    /// Plays the provider's part: the user signs in as `sub`; returns the
    /// query the browser would bring back to the callback.
    fn authorize(
        p: &Provider,
        params: &HashMap<String, String>,
        sub: &str,
        nonce: Option<&str>,
    ) -> CallbackQuery {
        authorize_with(
            p,
            params,
            Grant {
                sub: sub.into(),
                nonce: nonce.unwrap_or(&params["nonce"]).to_string(),
                ..Default::default()
            },
        )
    }

    /// Like `authorize`, with full control over the ID token's claims. The
    /// code challenge (and nonce, if left empty) come from `params`.
    fn authorize_with(
        p: &Provider,
        params: &HashMap<String, String>,
        mut grant: Grant,
    ) -> CallbackQuery {
        let code = auth::random_token();
        grant.challenge = params["code_challenge"].clone();
        if grant.nonce.is_empty() {
            grant.nonce = params["nonce"].clone();
        }
        p.grants.lock().unwrap().insert(code.clone(), grant);
        CallbackQuery {
            code: Some(code),
            state: Some(params["state"].clone()),
            ..Default::default()
        }
    }

    /// Runs the callback; returns (redirect target, Set-Cookie values).
    async fn back(t: &TestApp, cookies: &[&str], q: CallbackQuery) -> (String, Vec<String>) {
        let res = callback(State(t.app.clone()), cookie_header(cookies), Query(q)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let cookies = set_cookies(&res);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        let target = body
            .split("url=")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap()
            .to_string();
        (target, cookies)
    }

    fn session_cookie(cookies: &[String]) -> Option<String> {
        cookies
            .iter()
            .find(|c| c.starts_with("dw_session=") && !c.contains("Max-Age=0"))
            .map(|c| c.split(';').next().unwrap().to_string())
    }

    /// A passkey session, as if signed in with a passkey.
    fn passkey_session(t: &TestApp) -> String {
        t.app.db.insert_passkey(b"pk1", "Laptop", "{}").unwrap();
        let token = auth::random_token();
        t.app
            .db
            .create_session(&hash(&token), b"pk1", 3600)
            .unwrap();
        format!("dw_session={token}")
    }

    #[tokio::test]
    async fn unlinked_identity_is_rejected_then_linking_allows_sign_in() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);

        // Not linked yet: no session.
        let (flow, params) = start(&t, "login", None, &[]).await;
        let (target, cookies) = back(&t, &[&flow], authorize(&p, &params, "alice", None)).await;
        assert_eq!(target, "/?sso_error=not_linked#/");
        assert_eq!(session_cookie(&cookies), None);
        assert!(cookies.iter().any(|c| c.starts_with("dw_oidc=;")));

        // Link while signed in with a passkey. The Strict session cookie is
        // not sent on the provider's redirect, only the Lax flow cookie.
        let session = passkey_session(&t);
        let (flow, params) = start(&t, "link", None, &[&session]).await;
        let (target, cookies) = back(&t, &[&flow], authorize(&p, &params, "alice", None)).await;
        assert_eq!(target, "/?sso=linked#/admin/passkeys");
        assert_eq!(session_cookie(&cookies), None);
        let ids = t.app.db.identities().unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(
            (ids[0].issuer.as_str(), ids[0].subject.as_str()),
            (p.issuer.as_str(), "alice")
        );
        assert_eq!(ids[0].name, "alice-name");

        // Now alice can sign in, and gets an identity session.
        let (flow, params) = start(&t, "login", None, &[]).await;
        let (target, cookies) = back(&t, &[&flow], authorize(&p, &params, "alice", None)).await;
        assert_eq!(target, "/#/");
        let s = session_cookie(&cookies).expect("session cookie");
        assert!(cookies.iter().any(|c| c.contains("SameSite=Strict")));
        let token = s.trim_start_matches("dw_session=");
        assert_eq!(
            t.app.db.session(&hash(token)).unwrap(),
            Some(Principal::Identity(ids[0].id))
        );

        // Another subject at the same provider is still not linked.
        let (flow, params) = start(&t, "login", None, &[]).await;
        let (target, _) = back(&t, &[&flow], authorize(&p, &params, "mallory", None)).await;
        assert_eq!(target, "/?sso_error=not_linked#/");
    }

    #[tokio::test]
    async fn link_requires_a_session() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        let req: BeginRequest = serde_json::from_value(json!({ "mode": "link" })).unwrap();
        let err = begin(State(t.app.clone()), HeaderMap::new(), Json(req))
            .await
            .expect_err("must fail");
        assert_eq!(err.into_response().status(), StatusCode::UNAUTHORIZED);

        // Signing out between begin and callback cancels the link.
        let session = passkey_session(&t);
        let (flow, params) = start(&t, "link", None, &[&session]).await;
        let token = session.trim_start_matches("dw_session=");
        t.app.db.delete_session(&hash(token)).unwrap();
        let (target, _) = back(&t, &[&flow], authorize(&p, &params, "alice", None)).await;
        assert_eq!(target, "/?sso_error=expired#/");
        assert!(t.app.db.identities().unwrap().is_empty());
    }

    #[tokio::test]
    async fn state_mismatch_is_rejected_and_flow_is_single_use() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        let session = passkey_session(&t);
        let (flow, params) = start(&t, "link", None, &[&session]).await;
        let mut q = authorize(&p, &params, "alice", None);
        let good_state = q.state.clone();
        q.state = Some("forged".into());
        let code = q.code.clone();
        let (target, _) = back(&t, &[&flow], q).await;
        assert_eq!(target, "/?sso_error=state#/");
        // The flow is gone, so even the right state can't be replayed.
        let q = CallbackQuery {
            code,
            state: good_state,
            ..Default::default()
        };
        let (target, _) = back(&t, &[&flow], q).await;
        assert_eq!(target, "/?sso_error=expired#/");
        assert!(t.app.db.identities().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_flow_cookie_is_rejected() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        let (_, params) = start(&t, "login", None, &[]).await;
        let (target, _) = back(&t, &[], authorize(&p, &params, "alice", None)).await;
        assert_eq!(target, "/?sso_error=expired#/");
    }

    #[tokio::test]
    async fn nonce_mismatch_is_rejected() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        let session = passkey_session(&t);
        let (flow, params) = start(&t, "link", None, &[&session]).await;
        let q = authorize(&p, &params, "alice", Some("some-other-nonce"));
        let (target, _) = back(&t, &[&flow], q).await;
        assert_eq!(target, "/?sso_error=failed#/");
        assert!(t.app.db.identities().unwrap().is_empty());
    }

    #[tokio::test]
    async fn provider_error_is_reported() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        let (flow, params) = start(&t, "login", None, &[]).await;
        let q = CallbackQuery {
            state: Some(params["state"].clone()),
            error: Some("access_denied".into()),
            ..Default::default()
        };
        let (target, _) = back(&t, &[&flow], q).await;
        assert_eq!(target, "/?sso_error=provider#/");
    }

    #[tokio::test]
    async fn invite_links_identity_once() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        let (invite, _) = auth::create_invite(&t.app.db, 600).unwrap();
        let (flow, params) = start(&t, "invite", Some(&invite), &[]).await;
        let (target, cookies) = back(&t, &[&flow], authorize(&p, &params, "alice", None)).await;
        assert_eq!(target, "/#/");
        assert!(session_cookie(&cookies).is_some());
        assert_eq!(t.app.db.identities().unwrap().len(), 1);

        // The invite is used up.
        let req: BeginRequest =
            serde_json::from_value(json!({ "mode": "invite", "invite": invite })).unwrap();
        let err = begin(State(t.app.clone()), HeaderMap::new(), Json(req))
            .await
            .expect_err("must fail");
        assert_eq!(err.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn invite_used_during_flow_is_rejected() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        let (invite, _) = auth::create_invite(&t.app.db, 600).unwrap();
        let (flow, params) = start(&t, "invite", Some(&invite), &[]).await;
        assert!(t.app.db.consume_invite(&hash(&invite)).unwrap());
        let (target, cookies) = back(&t, &[&flow], authorize(&p, &params, "alice", None)).await;
        assert_eq!(target, "/?sso_error=invite#/");
        assert_eq!(session_cookie(&cookies), None);
        assert!(t.app.db.identities().unwrap().is_empty());
    }

    #[tokio::test]
    async fn passkey_login_turns_off_only_once_linked() {
        let p = provider().await;
        let t = test_app(&p.issuer, &["--passkey-login", "false"]);
        assert!(auth::passkey_login_enabled(&t.app).unwrap());
        t.app.db.link_identity(&p.issuer, "alice", "alice").unwrap();
        assert!(!auth::passkey_login_enabled(&t.app).unwrap());
        // An identity of another issuer doesn't count.
        let t2 = test_app(&p.issuer, &["--passkey-login", "false"]);
        t2.app
            .db
            .link_identity("https://other.example", "alice", "alice")
            .unwrap();
        assert!(auth::passkey_login_enabled(&t2.app).unwrap());
    }

    #[tokio::test]
    async fn identity_lookup_is_by_issuer_and_subject() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        let id = t
            .app
            .db
            .link_identity("https://a.example", "1", "x")
            .unwrap();
        assert_eq!(
            t.app
                .db
                .link_identity("https://a.example", "1", "y")
                .unwrap(),
            id
        );
        assert!(
            t.app
                .db
                .identity("https://b.example", "1")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            t.app
                .db
                .identity("https://a.example", "1")
                .unwrap()
                .unwrap()
                .name,
            "y"
        );
        // Can't remove the last way to sign in.
        assert!(
            t.app
                .db
                .delete_identity(id, Some("https://a.example"), false)
                .unwrap()
                .is_err()
        );
        t.app.db.insert_passkey(b"pk", "Laptop", "{}").unwrap();
        assert!(
            t.app
                .db
                .delete_identity(id, Some("https://a.example"), false)
                .unwrap()
                .is_ok()
        );
    }

    /// Signs in as `sub` with optional groups; returns the redirect target and
    /// the session cookie, if any.
    async fn sign_in(
        p: &Provider,
        t: &TestApp,
        sub: &str,
        groups: Option<serde_json::Value>,
    ) -> (String, Option<String>) {
        let (flow, params) = start(t, "login", None, &[]).await;
        let grant = Grant {
            sub: sub.into(),
            groups,
            ..Default::default()
        };
        let (target, cookies) = back(t, &[&flow], authorize_with(p, &params, grant)).await;
        (target, session_cookie(&cookies))
    }

    #[tokio::test]
    async fn auto_register_off_keeps_unlinked_identities_out() {
        let p = provider().await;
        let t = test_app(&p.issuer, &["--oidc-auto-register", "false"]);
        let (target, session) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/?sso_error=not_linked#/");
        assert_eq!(session, None);
        assert!(t.app.db.identities().unwrap().is_empty());
    }

    #[tokio::test]
    async fn auto_register_links_on_first_sign_in() {
        let p = provider().await;
        let t = test_app(&p.issuer, &["--oidc-auto-register", "true"]);
        let (target, session) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/#/");
        let session = session.expect("session cookie");
        let ids = t.app.db.identities().unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(
            (ids[0].issuer.as_str(), ids[0].subject.as_str()),
            (p.issuer.as_str(), "alice")
        );
        let token = session.trim_start_matches("dw_session=");
        assert_eq!(
            t.app.db.session(&hash(token)).unwrap(),
            Some(Principal::Identity(ids[0].id))
        );

        // The second sign-in reuses the identity.
        let (target, session) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/#/");
        assert!(session.is_some());
        assert_eq!(t.app.db.identities().unwrap().len(), 1);

        // Unlinking is allowed even with no passkey, and it isn't a block:
        // the next sign-in links the identity again.
        assert!(
            t.app
                .db
                .delete_identity(ids[0].id, Some(&p.issuer), true)
                .unwrap()
                .is_ok()
        );
        let (target, _) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/#/");
        assert_eq!(t.app.db.identities().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn auto_register_refuses_tokens_from_another_issuer() {
        let p = provider().await;
        let t = test_app(&p.issuer, &["--oidc-auto-register", "true"]);
        let (flow, params) = start(&t, "login", None, &[]).await;
        let grant = Grant {
            sub: "alice".into(),
            iss: Some("https://evil.example".into()),
            ..Default::default()
        };
        let (target, cookies) = back(&t, &[&flow], authorize_with(&p, &params, grant)).await;
        assert_eq!(target, "/?sso_error=failed#/");
        assert_eq!(session_cookie(&cookies), None);
        assert!(t.app.db.identities().unwrap().is_empty());
    }

    #[tokio::test]
    async fn identity_linked_at_another_issuer_is_not_accepted() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        t.app
            .db
            .link_identity("https://other.example", "alice", "alice")
            .unwrap();
        let (target, session) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/?sso_error=not_linked#/");
        assert_eq!(session, None);
    }

    #[tokio::test]
    async fn allowed_groups_gate_auto_register_and_sign_in() {
        let p = provider().await;
        let t = test_app(
            &p.issuer,
            &[
                "--oidc-auto-register",
                "true",
                "--oidc-allowed-groups",
                "admins, ops",
            ],
        );
        // The groups scope is requested.
        let (_, params) = start(&t, "login", None, &[]).await;
        assert!(params["scope"].split(' ').any(|s| s == "groups"));

        // No groups claim, or only other groups: refused, nothing linked.
        let (target, session) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/?sso_error=groups#/");
        assert_eq!(session, None);
        let (target, session) = sign_in(&p, &t, "alice", Some(json!(["users"]))).await;
        assert_eq!(target, "/?sso_error=groups#/");
        assert_eq!(session, None);
        assert!(t.app.db.identities().unwrap().is_empty());

        // One matching group is enough (a single string works too).
        let (target, session) = sign_in(&p, &t, "alice", Some(json!(["users", "ops"]))).await;
        assert_eq!(target, "/#/");
        assert!(session.is_some());
        let (target, _) = sign_in(&p, &t, "bob", Some(json!("admins"))).await;
        assert_eq!(target, "/#/");
        assert_eq!(t.app.db.identities().unwrap().len(), 2);

        // A linked identity that left the groups can't sign in any more.
        let (target, session) = sign_in(&p, &t, "alice", Some(json!(["users"]))).await;
        assert_eq!(target, "/?sso_error=groups#/");
        assert_eq!(session, None);
    }

    #[tokio::test]
    async fn allowed_groups_apply_without_auto_register() {
        let p = provider().await;
        let t = test_app(&p.issuer, &["--oidc-allowed-groups", "admins"]);
        t.app.db.link_identity(&p.issuer, "alice", "alice").unwrap();
        let (target, _) = sign_in(&p, &t, "alice", Some(json!(["users"]))).await;
        assert_eq!(target, "/?sso_error=groups#/");
        let (target, session) = sign_in(&p, &t, "alice", Some(json!(["admins"]))).await;
        assert_eq!(target, "/#/");
        assert!(session.is_some());
        // In the group but not linked, and auto-register is off.
        let (target, _) = sign_in(&p, &t, "bob", Some(json!(["admins"]))).await;
        assert_eq!(target, "/?sso_error=not_linked#/");
    }

    #[tokio::test]
    async fn passkey_login_off_applies_at_once_with_auto_register() {
        let p = provider().await;
        let t = test_app(
            &p.issuer,
            &["--passkey-login", "false", "--oidc-auto-register", "true"],
        );
        assert!(t.app.db.identities().unwrap().is_empty());
        assert!(!auth::passkey_login_enabled(&t.app).unwrap());
    }

    /// Signs in as `sub` with ID token claims changed; returns the target.
    async fn sign_in_with(
        p: &Provider,
        t: &TestApp,
        overrides: Vec<(&'static str, Value)>,
    ) -> String {
        let (flow, params) = start(t, "login", None, &[]).await;
        let grant = Grant {
            sub: "alice".into(),
            overrides,
            ..Default::default()
        };
        back(t, &[&flow], authorize_with(p, &params, grant)).await.0
    }

    #[tokio::test]
    async fn every_kind_of_provider_key_works() {
        for key in [TestKey::p256(), TestKey::rsa(), TestKey::ed25519()] {
            let alg = key.alg();
            let p = provider_with(key).await;
            let t = test_app(&p.issuer, &["--oidc-auto-register", "true"]);
            let (target, session) = sign_in(&p, &t, "alice", None).await;
            assert_eq!(target, "/#/", "{alg}");
            assert!(session.is_some(), "{alg}");
        }
    }

    #[tokio::test]
    async fn bad_id_tokens_are_rejected_through_the_flow() {
        let p = provider().await;
        let t = test_app(&p.issuer, &["--oidc-auto-register", "true"]);
        let now = super::super::db::now();
        let cases: [(&str, Vec<(&'static str, Value)>); 10] = [
            ("wrong audience", vec![("aud", json!("another-client"))]),
            ("extra audience", vec![("aud", json!([CLIENT_ID, "other"]))]),
            ("wrong issuer", vec![("iss", json!("https://evil.example"))]),
            ("expired", vec![("exp", json!(now - 3600))]),
            ("not yet valid", vec![("nbf", json!(now + 3600))]),
            ("issued in the future", vec![("iat", json!(now + 3600))]),
            ("no nonce", vec![("nonce", Value::Null)]),
            ("no sub", vec![("sub", Value::Null)]),
            ("no exp", vec![("exp", Value::Null)]),
            ("wrong at_hash", vec![("at_hash", json!("AAAA"))]),
        ];
        for (case, overrides) in cases {
            let target = sign_in_with(&p, &t, overrides).await;
            assert_eq!(target, "/?sso_error=failed#/", "{case}");
        }
        // Signed by another key under the published key's ID.
        p.st().signer = Some(("k1".into(), TestKey::p256()));
        let (target, _) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/?sso_error=failed#/", "wrong key");
        assert!(t.app.db.identities().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rotated_keys_are_fetched_again() {
        let p = provider().await;
        let t = test_app(&p.issuer, &["--oidc-auto-register", "true"]);
        let (target, _) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/#/");
        assert_eq!(p.st().jwks_fetches, 1);
        // Keys are cached: the next sign-in doesn't fetch them.
        let (target, _) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/#/");
        assert_eq!(p.st().jwks_fetches, 1);

        // The provider rotates to a new key with a new ID: the unknown key
        // ID makes Driftwatch fetch the keys again, once.
        p.st().key = ("k2".into(), TestKey::rsa());
        let (target, session) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/#/");
        assert!(session.is_some());
        assert_eq!(p.st().jwks_fetches, 2);

        // A token with a key ID nobody published, right after: refused,
        // without asking the provider again (rate limit).
        p.st().signer = Some(("k3".into(), TestKey::p256()));
        let (target, _) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/?sso_error=failed#/");
        assert_eq!(p.st().jwks_fetches, 2);
    }

    #[tokio::test]
    async fn client_secret_post_is_used_when_basic_is_not_offered() {
        let p = provider().await;
        p.st().post_only = true;
        let t = test_app(&p.issuer, &["--oidc-auto-register", "true"]);
        let (target, session) = sign_in(&p, &t, "alice", None).await;
        assert_eq!(target, "/#/");
        assert!(session.is_some());
    }

    #[tokio::test]
    async fn token_endpoint_refusal_is_reported() {
        let p = provider().await;
        let t = test_app(&p.issuer, &["--oidc-auto-register", "true"]);
        let (flow, params) = start(&t, "login", None, &[]).await;
        // A code the provider never issued.
        let q = CallbackQuery {
            code: Some("made-up".into()),
            state: Some(params["state"].clone()),
            ..Default::default()
        };
        let (target, cookies) = back(&t, &[&flow], q).await;
        assert_eq!(target, "/?sso_error=failed#/");
        assert_eq!(session_cookie(&cookies), None);

        // The right code, but a PKCE verifier for another challenge.
        let (flow, params) = start(&t, "login", None, &[]).await;
        let mut other = params.clone();
        other.insert("code_challenge".into(), b64(&Sha256::digest(b"other")));
        let q = authorize(&p, &other, "alice", Some(&params["nonce"]));
        let (target, _) = back(&t, &[&flow], q).await;
        assert_eq!(target, "/?sso_error=failed#/");
        assert!(t.app.db.identities().unwrap().is_empty());
    }

    #[tokio::test]
    async fn discovery_for_another_issuer_is_refused() {
        let p = provider().await;
        p.st().discovery_issuer = Some("https://evil.example".into());
        let t = test_app(&p.issuer, &[]);
        let req: BeginRequest = serde_json::from_value(json!({ "mode": "login" })).unwrap();
        let err = begin(State(t.app.clone()), HeaderMap::new(), Json(req))
            .await
            .expect_err("must fail");
        assert_eq!(err.into_response().status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn unreachable_provider_is_reported() {
        // Port 9 on loopback: nothing listens there.
        let t = test_app("http://127.0.0.1:9", &[]);
        let req: BeginRequest = serde_json::from_value(json!({ "mode": "login" })).unwrap();
        let err = begin(State(t.app.clone()), HeaderMap::new(), Json(req))
            .await
            .expect_err("must fail");
        assert_eq!(err.into_response().status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn authorization_url_carries_fresh_secrets() {
        let p = provider().await;
        let t = test_app(&p.issuer, &[]);
        let (_, a) = start(&t, "login", None, &[]).await;
        let (_, b) = start(&t, "login", None, &[]).await;
        assert_eq!(a["client_id"], CLIENT_ID);
        for k in ["state", "nonce", "code_challenge"] {
            assert_ne!(a[k], b[k], "{k}");
            assert!(a[k].len() >= 43, "{k}");
        }
        assert!(!a.contains_key("code_verifier"));
        assert!(!a.contains_key("client_secret"));
    }

    #[test]
    fn config_validation() {
        let parse = |args: &[&str]| {
            let mut v = vec!["driftwatch"];
            v.extend_from_slice(args);
            Oidc::from_config(&Cli::parse_from(v).control.oidc, "https://logs.example")
        };
        assert!(parse(&[]).unwrap().is_none());
        assert!(parse(&["--oidc-issuer", "https://auth.example"]).is_err());
        assert!(
            parse(&[
                "--oidc-issuer",
                "http://auth.example",
                "--oidc-client-id",
                "a",
                "--oidc-client-secret",
                "b"
            ])
            .is_err()
        );
        let o = parse(&[
            "--oidc-issuer",
            "https://auth.example",
            "--oidc-client-id",
            "a",
            "--oidc-client-secret",
            "b",
            "--oidc-scopes",
            "profile email",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            o.redirect_url(),
            "https://logs.example/api/auth/oidc/callback"
        );
        assert_eq!(o.client.scopes(), ["profile", "email"]);
        assert!(!o.auto_register());
        let o = parse(&[
            "--oidc-issuer",
            "https://auth.example",
            "--oidc-client-id",
            "a",
            "--oidc-client-secret",
            "b",
            "--oidc-allowed-groups",
            " admins,,ops ",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(o.allowed_groups(), ["admins", "ops"]);
        assert_eq!(o.client.scopes(), ["profile", "email", "groups"]);
    }
}
