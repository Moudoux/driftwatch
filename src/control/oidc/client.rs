//! The OpenID Connect relying party: discovery, the provider's keys (JWKS),
//! the authorization URL, the code exchange and every check on the ID token
//! (OpenID Connect Core 3.1.3.7). Written by hand on `jsonwebtoken` (aws-lc-rs,
//! verification only) and the hyper client below, as in Switchboard and
//! CashPulse: the `openidconnect` crate pulled in an `rsa` with a known timing
//! weakness and `chrono`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::http::{HeaderValue, Method, Request, header};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, KeyAlgorithm, PublicKeyUse};
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256, Sha384, Sha512};
use tokio_rustls::TlsConnector;
use url::{Url, form_urlencoded};

/// The discovery document and the keys are fetched again after this, so
/// changed endpoints and rotated or withdrawn keys are picked up.
const PROVIDER_TTL: Duration = Duration::from_secs(300);
/// An ID token signed with a key ID that isn't known fetches the keys again,
/// but not more often than this, so forged tokens can't hammer the provider.
const JWKS_MIN_REFRESH: Duration = Duration::from_secs(60);
/// Allowed clock difference to the provider for `exp`, `nbf` and `iat`.
const LEEWAY: u64 = 60;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY: usize = 1 << 20;

/// The ID token algorithms accepted, if the provider announces them too.
/// Never `none`. HMAC only ever with the client secret as the key.
const ALLOWED_ALGS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
    Algorithm::HS256,
    Algorithm::HS384,
    Algorithm::HS512,
];

/// The parts of the discovery document that are used.
#[derive(Debug, Deserialize)]
pub(super) struct Discovery {
    issuer: String,
    authorization_endpoint: Url,
    token_endpoint: Url,
    jwks_uri: Url,
    /// Names, as a provider may list algorithms that aren't supported here.
    #[serde(default = "default_algorithms")]
    id_token_signing_alg_values_supported: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Option<Vec<String>>,
}

/// What OpenID Connect uses unless something else was agreed on.
fn default_algorithms() -> Vec<String> {
    vec!["RS256".into()]
}

impl Discovery {
    /// client_secret_basic, unless the provider only offers client_secret_post.
    fn post_only(&self) -> bool {
        self.token_endpoint_auth_methods_supported
            .as_ref()
            .is_some_and(|m| {
                m.iter().any(|m| m == "client_secret_post")
                    && !m.iter().any(|m| m == "client_secret_basic")
            })
    }
}

/// The ID token's claims that are used.
#[derive(Debug, Deserialize)]
pub struct Claims {
    iss: String,
    pub sub: String,
    aud: Audience,
    azp: Option<String>,
    nonce: Option<String>,
    at_hash: Option<String>,
    /// NumericDate; a number, possibly with a fraction.
    iat: f64,
    pub preferred_username: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    /// Not a standard claim, but what Pocket ID, Authelia, Keycloak (with a
    /// mapper) and others send. Kept as raw JSON, so that a provider sending
    /// something other than a list of names doesn't break signing in.
    groups: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Claims {
    /// The group names: a list of strings, or a single string.
    pub fn groups(&self) -> Vec<String> {
        match &self.groups {
            Some(Value::Array(list)) => list
                .iter()
                .filter_map(|g| g.as_str().map(str::to_string))
                .collect(),
            Some(Value::String(g)) => vec![g.clone()],
            _ => Vec::new(),
        }
    }
}

#[derive(Default)]
struct Cache {
    discovery: Option<(Instant, Arc<Discovery>)>,
    keys: Option<(Instant, Arc<Vec<Jwk>>)>,
    /// When an unknown key ID last made the keys be fetched again.
    refreshed: Option<Instant>,
}

pub struct Client {
    /// Kept exactly as configured: `iss` must match it byte for byte.
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    /// Requested besides `openid`.
    scopes: Vec<String>,
    http: HttpClient,
    cache: tokio::sync::Mutex<Cache>,
}

impl Client {
    pub fn new(
        issuer: String,
        client_id: String,
        client_secret: String,
        redirect_uri: String,
        scopes: Vec<String>,
        tls: Arc<rustls::ClientConfig>,
    ) -> Self {
        Self {
            issuer,
            client_id,
            client_secret,
            redirect_uri,
            scopes,
            http: HttpClient { tls },
            cache: Default::default(),
        }
    }

    #[cfg(test)]
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// The discovery document, fetched again once it's old.
    async fn discovery(&self) -> Result<Arc<Discovery>> {
        let mut cache = self.cache.lock().await;
        if let Some((at, d)) = &cache.discovery
            && at.elapsed() < PROVIDER_TTL
        {
            return Ok(d.clone());
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.issuer.trim_end_matches('/')
        );
        let d: Discovery = self.http.get_json("discovery", &url).await?;
        ensure!(
            d.issuer == self.issuer,
            "discovery: expected the issuer {}, but the document says {}",
            self.issuer,
            d.issuer
        );
        let d = Arc::new(d);
        cache.discovery = Some((Instant::now(), d.clone()));
        Ok(d)
    }

    /// The provider's signing keys. `refresh` fetches them again (an unknown
    /// key ID), unless that was done very recently.
    async fn keys(&self, d: &Discovery, refresh: bool) -> Result<Arc<Vec<Jwk>>> {
        let mut cache = self.cache.lock().await;
        if let Some((at, keys)) = &cache.keys {
            let may_refresh = cache
                .refreshed
                .is_none_or(|t| t.elapsed() >= JWKS_MIN_REFRESH);
            if at.elapsed() < PROVIDER_TTL && !(refresh && may_refresh) {
                return Ok(keys.clone());
            }
            if refresh {
                cache.refreshed = Some(Instant::now());
            }
        }
        #[derive(Deserialize)]
        struct Jwks {
            keys: Vec<Value>,
        }
        let jwks: Jwks = self.http.get_json("keys", d.jwks_uri.as_str()).await?;
        // One by one, so that a kind of key that isn't known doesn't rule out
        // the others.
        let keys: Arc<Vec<Jwk>> = Arc::new(
            jwks.keys
                .into_iter()
                .filter_map(|k| serde_json::from_value(k).ok())
                .collect(),
        );
        cache.keys = Some((Instant::now(), keys.clone()));
        Ok(keys)
    }

    /// Where to send the browser to sign in. Only the challenge of the PKCE
    /// verifier goes along.
    pub async fn authorize_url(&self, state: &str, nonce: &str, verifier: &str) -> Result<Url> {
        let d = self.discovery().await?;
        let scope = std::iter::once("openid")
            .chain(self.scopes.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = d.authorization_endpoint.clone();
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", &scope)
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(url)
    }

    /// Swaps the code for tokens, with the PKCE verifier, and checks the ID
    /// token. Errors never quote a token or a response body.
    pub async fn exchange(&self, code: &str, verifier: &str, nonce: &str) -> Result<Claims> {
        #[derive(Deserialize)]
        struct Tokens {
            access_token: String,
            id_token: Option<String>,
        }
        #[derive(Default, Deserialize)]
        struct Refusal {
            error: Option<String>,
            error_description: Option<String>,
        }
        let d = self.discovery().await?;
        let post_only = d.post_only();
        let body = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("grant_type", "authorization_code")
                .append_pair("code", code)
                .append_pair("code_verifier", verifier)
                .append_pair("redirect_uri", &self.redirect_uri);
            if post_only {
                form.append_pair("client_id", &self.client_id)
                    .append_pair("client_secret", &self.client_secret);
            }
            form.finish()
        };
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(d.token_endpoint.as_str())
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if !post_only {
            req = req.header(header::AUTHORIZATION, self.basic_auth());
        }
        let req = req.body(body.into_bytes())?;
        let (status, body) = self
            .http
            .send(req)
            .await
            .map_err(|e| anyhow!("token request: {e:#}"))?;
        if !status.is_success() {
            // Only the standard error fields are logged, never the body.
            let r: Refusal = serde_json::from_slice(&body).unwrap_or_default();
            bail!(
                "token request: HTTP {status} {} {}",
                r.error.unwrap_or_default(),
                r.error_description.unwrap_or_default()
            );
        }
        // Without serde's message, which can quote a part of the body.
        let tokens: Tokens = serde_json::from_slice(&body)
            .map_err(|_| anyhow!("token request: the answer doesn't parse"))?;
        let id_token = tokens
            .id_token
            .context("the provider returned no ID token")?;
        self.verify(&d, &id_token, &tokens.access_token, nonce)
            .await
            .map_err(|e| anyhow!("ID token: {e:#}"))
    }

    /// Checks an ID token, fetching the keys again once if it was signed with
    /// a key ID that isn't known (the provider rotated its keys).
    async fn verify(
        &self,
        d: &Discovery,
        id_token: &str,
        access_token: &str,
        nonce: &str,
    ) -> Result<Claims> {
        let keys = self.keys(d, false).await?;
        match self.check(d, &keys, id_token, access_token, nonce) {
            Err(e) if e.is::<UnknownKey>() => {
                let keys = self.keys(d, true).await?;
                self.check(d, &keys, id_token, access_token, nonce)
            }
            r => r,
        }
    }

    /// HTTP Basic for the token endpoint. RFC 6749, 2.3.1 has the ID and
    /// secret form-encoded first, which ordinary Basic auth doesn't do.
    fn basic_auth(&self) -> String {
        let encode =
            |s: &str| -> String { form_urlencoded::byte_serialize(s.as_bytes()).collect() };
        let pair = format!(
            "{}:{}",
            encode(&self.client_id),
            encode(&self.client_secret)
        );
        format!("Basic {}", STANDARD.encode(pair))
    }

    /// Checks an ID token as OpenID Connect Core 3.1.3.7 says, against the
    /// given discovery document and keys.
    fn check(
        &self,
        d: &Discovery,
        keys: &[Jwk],
        id_token: &str,
        access_token: &str,
        nonce: &str,
    ) -> Result<Claims> {
        let header = decode_header(id_token)?;
        ensure!(
            header.typ.as_deref().is_none_or(|t| {
                t.eq_ignore_ascii_case("JWT") || t.eq_ignore_ascii_case("application/jwt")
            }),
            "unexpected type"
        );
        ensure!(header.cty.is_none(), "unexpected content type");
        ensure!(header.crit.is_none(), "unsupported critical header");

        // The header is the token's own word, so it only picks among what is
        // allowed here and what the provider announced.
        let alg = header.alg;
        ensure!(ALLOWED_ALGS.contains(&alg), "algorithm {alg:?} not allowed");
        ensure!(
            d.id_token_signing_alg_values_supported
                .iter()
                .any(|name| name.parse::<Algorithm>().is_ok_and(|a| a == alg)),
            "the provider doesn't announce the algorithm {alg:?}"
        );
        let key = if alg.family() == AlgorithmFamily::Hmac {
            // A shared secret is the client secret, never a published key.
            DecodingKey::from_secret(self.client_secret.as_bytes())?
        } else {
            let mut matching = keys
                .iter()
                .filter(|k| header.kid.is_none() || header.kid == k.common.key_id)
                .filter(|k| usable(k, alg));
            let key = matching.next().ok_or(UnknownKey)?;
            ensure!(
                matching.next().is_none(),
                "several of the provider's keys match"
            );
            DecodingKey::from_jwk(key)?
        };

        let mut v = Validation::new(alg);
        v.leeway = LEEWAY;
        v.validate_nbf = true;
        v.set_required_spec_claims(&["iss", "sub", "aud", "exp"]);
        v.set_issuer(&[&self.issuer]);
        v.set_audience(&[&self.client_id]);
        let claims = decode::<Claims>(id_token, &key, &v)?.claims;

        ensure!(claims.iss == self.issuer, "wrong issuer");
        ensure!(!claims.sub.is_empty(), "the subject is empty");
        // `jsonwebtoken` accepts a token that is also for others; those
        // aren't trusted here.
        let only_us = match &claims.aud {
            Audience::One(aud) => *aud == self.client_id,
            Audience::Many(list) => !list.is_empty() && list.iter().all(|a| *a == self.client_id),
        };
        ensure!(only_us, "it's for another audience too");
        ensure!(
            claims.azp.as_ref().is_none_or(|a| *a == self.client_id),
            "it was issued to another party"
        );
        let now = jsonwebtoken::get_current_timestamp() as f64;
        ensure!(
            claims.iat.is_finite() && claims.iat <= now + LEEWAY as f64,
            "issued in the future"
        );
        ensure!(
            claims
                .nonce
                .as_ref()
                .is_some_and(|n| same(n.as_bytes(), nonce.as_bytes())),
            "wrong nonce"
        );
        if let Some(expected) = &claims.at_hash {
            ensure!(
                same(
                    expected.as_bytes(),
                    access_token_hash(alg, access_token)?.as_bytes()
                ),
                "the access token hash is wrong"
            );
        }
        Ok(claims)
    }
}

/// None of the provider's keys match the token's key ID and algorithm.
#[derive(Debug)]
struct UnknownKey;

impl std::fmt::Display for UnknownKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("none of the provider's keys match")
    }
}

impl std::error::Error for UnknownKey {}

/// Compares in time that doesn't depend on where the inputs differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether a key from the provider's set is one to check `alg` signatures with.
fn usable(key: &Jwk, alg: Algorithm) -> bool {
    let for_signing =
        !matches!(&key.common.public_key_use, Some(u) if *u != PublicKeyUse::Signature);
    let for_alg = key
        .common
        .key_algorithm
        .is_none_or(|a| a == KeyAlgorithm::from(alg));
    let right_kind = match (&key.algorithm, alg) {
        (AlgorithmParameters::RSA(_), _) => alg.family() == AlgorithmFamily::Rsa,
        (AlgorithmParameters::EllipticCurve(p), Algorithm::ES256) => p.curve == EllipticCurve::P256,
        (AlgorithmParameters::EllipticCurve(p), Algorithm::ES384) => p.curve == EllipticCurve::P384,
        (AlgorithmParameters::OctetKeyPair(p), Algorithm::EdDSA) => {
            p.curve == EllipticCurve::Ed25519
        }
        _ => false,
    };
    for_signing && for_alg && right_kind
}

/// The `at_hash` for an access token: the left half of its hash, with the
/// signature's hash function.
fn access_token_hash(alg: Algorithm, access_token: &str) -> Result<String> {
    let token = access_token.as_bytes();
    let hash = match alg {
        Algorithm::HS256 | Algorithm::RS256 | Algorithm::PS256 | Algorithm::ES256 => {
            Sha256::digest(token).to_vec()
        }
        Algorithm::HS384 | Algorithm::RS384 | Algorithm::PS384 | Algorithm::ES384 => {
            Sha384::digest(token).to_vec()
        }
        Algorithm::HS512 | Algorithm::RS512 | Algorithm::PS512 | Algorithm::EdDSA => {
            Sha512::digest(token).to_vec()
        }
        _ => bail!("no hash function is known for {alg:?}"),
    };
    Ok(URL_SAFE_NO_PAD.encode(&hash[..hash.len() / 2]))
}

// ---- HTTP client ----

fn is_loopback(host: &str) -> bool {
    super::is_loopback(host)
}

/// HTTPS client for the issuer: hyper over rustls (aws-lc-rs), with the
/// built-in public roots plus `DRIFTWATCH_OIDC_CA_FILE`. Plain http is only
/// allowed to loopback addresses (local testing). Redirects are not followed,
/// so the client secret or a code can't be sent elsewhere.
#[derive(Clone)]
struct HttpClient {
    tls: Arc<rustls::ClientConfig>,
}

impl HttpClient {
    async fn get_json<T: DeserializeOwned>(&self, what: &str, url: &str) -> Result<T> {
        let req = Request::builder()
            .method(Method::GET)
            .uri(url)
            .header(header::ACCEPT, "application/json")
            .body(Vec::new())?;
        let (status, body) = self
            .send(req)
            .await
            .map_err(|e| anyhow!("{what} at {url}: {e:#}"))?;
        ensure!(status.is_success(), "{what} at {url}: HTTP {status}");
        serde_json::from_slice(&body).map_err(|e| anyhow!("{what} at {url}: {e}"))
    }

    /// Sends a request and reads the answer, up to `MAX_BODY` bytes, within
    /// `HTTP_TIMEOUT`.
    async fn send(&self, req: Request<Vec<u8>>) -> Result<(axum::http::StatusCode, Bytes)> {
        match tokio::time::timeout(HTTP_TIMEOUT, self.send_inner(req)).await {
            Ok(r) => r,
            Err(_) => bail!("request timed out"),
        }
    }

    async fn send_inner(&self, req: Request<Vec<u8>>) -> Result<(axum::http::StatusCode, Bytes)> {
        let (mut parts, body) = req.into_parts();
        let uri = parts.uri.clone();
        let https = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => bail!("unsupported URL {uri}"),
        };
        let host = uri.host().context("URL has no host")?.to_string();
        if !https && !is_loopback(&host) {
            bail!("refusing plain http to {host}");
        }
        let bare = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let addr = crate::dns::resolve(&bare, port, None).await?;
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .with_context(|| format!("connect to {host}:{port}"))?;

        let authority = uri.authority().context("URL has no host")?.to_string();
        parts.uri = uri
            .path_and_query()
            .map(|p| p.as_str())
            .unwrap_or("/")
            .parse()?;
        parts
            .headers
            .insert(header::HOST, HeaderValue::from_str(&authority)?);
        parts.headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static(concat!("driftwatch/", env!("CARGO_PKG_VERSION"))),
        );
        let req = hyper::Request::from_parts(parts, Full::new(Bytes::from(body)));

        let res = if https {
            let name =
                rustls_pki_types::ServerName::try_from(bare).context("invalid server name")?;
            let tls = TlsConnector::from(self.tls.clone())
                .connect(name, tcp)
                .await
                .with_context(|| format!("TLS handshake with {host}"))?;
            crate::http::send(tls, req).await?
        } else {
            crate::http::send(tcp, req).await?
        };
        let status = res.status();
        let body = Limited::new(res.into_body(), MAX_BODY)
            .collect()
            .await
            .map_err(|e| anyhow!("read response from {host}: {e}"))?
            .to_bytes();
        Ok((status, body))
    }
}

#[cfg(test)]
pub(super) mod tests {
    //! The ID token checks on their own, with every kind of provider key.
    //! The whole flow against a fake provider is tested in `oidc.rs`.

    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::rsa::KeySize;
    use aws_lc_rs::signature::{
        ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair, RSA_PKCS1_SHA256,
        RsaKeyPair,
    };
    use serde_json::json;

    use super::*;

    const ISSUER: &str = "https://auth.example.lan";
    const CLIENT_ID: &str = "driftwatch";
    const SECRET: &str = "a client+secret/with: signs, long enough";

    fn b64(data: impl AsRef<[u8]>) -> String {
        URL_SAFE_NO_PAD.encode(data)
    }

    fn now() -> i64 {
        jsonwebtoken::get_current_timestamp() as i64
    }

    /// A provider's signing key.
    pub enum TestKey {
        Ed25519(Ed25519KeyPair),
        P256(EcdsaKeyPair),
        Rsa(RsaKeyPair),
    }

    impl TestKey {
        pub fn ed25519() -> Self {
            Self::Ed25519(Ed25519KeyPair::generate().unwrap())
        }

        pub fn p256() -> Self {
            Self::P256(EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap())
        }

        pub fn rsa() -> Self {
            Self::Rsa(RsaKeyPair::generate(KeySize::Rsa2048).unwrap())
        }

        pub fn alg(&self) -> &'static str {
            match self {
                Self::Ed25519(_) => "EdDSA",
                Self::P256(_) => "ES256",
                Self::Rsa(_) => "RS256",
            }
        }

        pub fn jwk(&self, kid: &str) -> Value {
            let mut jwk = match self {
                Self::Ed25519(k) => {
                    json!({ "kty": "OKP", "crv": "Ed25519", "x": b64(k.public_key()) })
                }
                Self::P256(k) => {
                    // An uncompressed point: 4, x, y.
                    let p = k.public_key().as_ref();
                    json!({ "kty": "EC", "crv": "P-256", "x": b64(&p[1..33]), "y": b64(&p[33..]) })
                }
                Self::Rsa(k) => {
                    let n = k.public_key().modulus().big_endian_without_leading_zero();
                    let e = k.public_key().exponent().big_endian_without_leading_zero();
                    json!({ "kty": "RSA", "n": b64(n), "e": b64(e) })
                }
            };
            jwk["kid"] = json!(kid);
            jwk["use"] = json!("sig");
            jwk["alg"] = json!(self.alg());
            jwk
        }

        pub fn sign(&self, kid: &str, claims: &Value) -> String {
            self.sign_with(
                &json!({ "alg": self.alg(), "kid": kid, "typ": "JWT" }),
                claims,
            )
        }

        pub fn sign_with(&self, header: &Value, claims: &Value) -> String {
            let input = format!("{}.{}", b64(header.to_string()), b64(claims.to_string()));
            let rng = SystemRandom::new();
            let signature = match self {
                Self::Ed25519(k) => k.sign(input.as_bytes()).as_ref().to_vec(),
                Self::P256(k) => k.sign(&rng, input.as_bytes()).unwrap().as_ref().to_vec(),
                Self::Rsa(k) => {
                    let mut signature = vec![0; k.public_modulus_len()];
                    k.sign(&RSA_PKCS1_SHA256, &rng, input.as_bytes(), &mut signature)
                        .unwrap();
                    signature
                }
            };
            format!("{input}.{}", b64(signature))
        }
    }

    /// The `at_hash` as a provider with this key would send it.
    pub fn at_hash(key: &TestKey, access_token: &str) -> String {
        access_token_hash(key.alg().parse().unwrap(), access_token).unwrap()
    }

    fn client() -> Client {
        Client::new(
            ISSUER.into(),
            CLIENT_ID.into(),
            SECRET.into(),
            "http://localhost:8080/api/auth/oidc/callback".into(),
            vec![],
            crate::pki::web_client_config(None).unwrap(),
        )
    }

    fn discovery(algorithms: &[&str]) -> Discovery {
        serde_json::from_value(json!({
            "issuer": ISSUER,
            "authorization_endpoint": format!("{ISSUER}/authorize"),
            "token_endpoint": format!("{ISSUER}/token"),
            "jwks_uri": format!("{ISSUER}/jwks"),
            "id_token_signing_alg_values_supported": algorithms,
        }))
        .unwrap()
    }

    fn keys(jwks: &[Value]) -> Vec<Jwk> {
        jwks.iter()
            .map(|k| serde_json::from_value(k.clone()).unwrap())
            .collect()
    }

    fn claims() -> Value {
        json!({
            "iss": ISSUER, "sub": "user-1", "aud": CLIENT_ID, "nonce": "n1",
            "iat": now(), "exp": now() + 300,
        })
    }

    #[test]
    fn accepts_each_kind_of_key() {
        let client = client();
        let all = [TestKey::ed25519(), TestKey::p256(), TestKey::rsa()];
        let jwks = keys(&all.iter().map(|k| k.jwk(k.alg())).collect::<Vec<_>>());
        let d = discovery(&["EdDSA", "ES256", "RS256", "ES512"]);
        for key in &all {
            let alg = key.alg();
            let mut c = claims();
            c["at_hash"] = json!(at_hash(key, "access"));
            let token = key.sign(alg, &c);
            let got = client.check(&d, &jwks, &token, "access", "n1").unwrap();
            assert_eq!(got.sub, "user-1", "{alg}");
            assert!(
                client.check(&d, &jwks, &token, "other", "n1").is_err(),
                "{alg}"
            );
            // Without a key ID, the only key of the right kind is used.
            let token = key.sign_with(&json!({ "alg": alg }), &c);
            assert!(
                client.check(&d, &jwks, &token, "access", "n1").is_ok(),
                "{alg}"
            );
        }
        // Once the provider stops announcing an algorithm, its tokens aren't
        // accepted.
        let d = discovery(&["RS256"]);
        let token = all[0].sign("EdDSA", &claims());
        assert!(client.check(&d, &jwks, &token, "", "n1").is_err());
    }

    #[test]
    fn rejects_bad_tokens() {
        let client = client();
        let key = TestKey::ed25519();
        let d = discovery(&["EdDSA"]);
        let jwks = keys(&[key.jwk("k1")]);
        let check = |token: &str| client.check(&d, &jwks, token, "access", "n1");
        let with = |name: &str, value: Value| {
            let mut c = claims();
            c[name] = value;
            key.sign("k1", &c)
        };
        let without = |name: &str| {
            let mut c = claims();
            c.as_object_mut().unwrap().remove(name);
            key.sign("k1", &c)
        };
        let header = |extra: Value| {
            let mut h = json!({ "alg": "EdDSA", "kid": "k1" });
            h.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            key.sign_with(&h, &claims())
        };
        assert!(check(&key.sign("k1", &claims())).is_ok());
        assert!(check(&with("aud", json!([CLIENT_ID]))).is_ok());
        assert!(check(&with("azp", json!(CLIENT_ID))).is_ok());
        assert!(check(&header(json!({ "typ": "jwt" }))).is_ok());
        // Within the allowed clock difference.
        assert!(check(&with("exp", json!(now() - 30))).is_ok());
        assert!(check(&with("nbf", json!(now() + 30))).is_ok());
        assert!(check(&with("iat", json!(now() + 30))).is_ok());
        let cases = [
            ("wrong nonce", with("nonce", json!("n2"))),
            ("no nonce", without("nonce")),
            ("wrong issuer", with("iss", json!("https://evil.example"))),
            ("no issuer", without("iss")),
            ("wrong audience", with("aud", json!("other"))),
            (
                "another audience too",
                with("aud", json!([CLIENT_ID, "other"])),
            ),
            ("empty audience", with("aud", json!([]))),
            ("no audience", without("aud")),
            ("another party", with("azp", json!("other"))),
            ("expired", with("exp", json!(now() - 120))),
            ("no expiry", without("exp")),
            ("not yet valid", with("nbf", json!(now() + 120))),
            ("issued in the future", with("iat", json!(now() + 120))),
            ("no issued-at", without("iat")),
            ("empty subject", with("sub", json!(""))),
            ("no subject", without("sub")),
            ("wrong at_hash", with("at_hash", json!("AAAA"))),
            ("unknown key", key.sign("k2", &claims())),
            ("another key", TestKey::ed25519().sign("k1", &claims())),
            ("another type", header(json!({ "typ": "at+jwt" }))),
            ("nested", header(json!({ "cty": "JWT" }))),
            ("critical header", header(json!({ "crit": ["x"], "x": 1 }))),
            ("garbage", "not.a.jwt".into()),
        ];
        for (name, token) in cases {
            assert!(check(&token).is_err(), "{name}");
        }
        // An unknown key ID is told apart, so the keys get fetched again.
        let err = check(&key.sign("k2", &claims())).unwrap_err();
        assert!(err.is::<UnknownKey>());

        // A changed payload no longer matches the signature.
        let token = key.sign("k1", &claims());
        let parts: Vec<&str> = token.split('.').collect();
        let mut c = claims();
        c["sub"] = json!("admin");
        let forged = format!("{}.{}.{}", parts[0], b64(c.to_string()), parts[2]);
        assert!(check(&forged).is_err());
        let unsigned = format!("{}.{}.", b64(r#"{"alg":"none"}"#), parts[1]);
        assert!(check(&unsigned).is_err());
        // `none` isn't accepted even when the provider announces it.
        let d = discovery(&["none", "EdDSA"]);
        assert!(client.check(&d, &jwks, &unsigned, "access", "n1").is_err());

        // Two keys that could have signed it: not a guess, a refusal.
        let d = discovery(&["EdDSA"]);
        let jwks = keys(&[key.jwk("k1"), TestKey::ed25519().jwk("k1")]);
        assert!(client.check(&d, &jwks, &token, "access", "n1").is_err());
        // A key meant for encryption isn't used.
        let mut jwk = key.jwk("k1");
        jwk["use"] = json!("enc");
        assert!(
            client
                .check(&d, &keys(&[jwk]), &token, "access", "n1")
                .is_err()
        );
    }

    #[test]
    fn shared_secrets_are_only_the_client_secret() {
        let client = client();
        let hs256 = |secret: &[u8]| {
            jsonwebtoken::encode(
                &jsonwebtoken::Header::new(Algorithm::HS256),
                &claims(),
                &jsonwebtoken::EncodingKey::from_secret(secret).unwrap(),
            )
            .unwrap()
        };
        let key = TestKey::ed25519();
        let public = keys(&[key.jwk("k1")]);
        let token = hs256(SECRET.as_bytes());
        let d = discovery(&["HS256"]);
        assert!(client.check(&d, &[], &token, "", "n1").is_ok());
        assert!(client.check(&d, &[], &hs256(b"wrong"), "", "n1").is_err());
        let d = discovery(&["EdDSA"]);
        assert!(
            client.check(&d, &public, &token, "", "n1").is_err(),
            "not announced"
        );
        // Signed with the public key as the secret, which anyone could do.
        let d = discovery(&["EdDSA", "HS256"]);
        let x = URL_SAFE_NO_PAD
            .decode(key.jwk("k1")["x"].as_str().unwrap())
            .unwrap();
        assert!(client.check(&d, &public, &hs256(&x), "", "n1").is_err());
    }

    #[test]
    fn encodes_the_client_credentials() {
        let encoded = client().basic_auth();
        let decoded = STANDARD
            .decode(encoded.strip_prefix("Basic ").unwrap())
            .unwrap();
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            "driftwatch:a+client%2Bsecret%2Fwith%3A+signs%2C+long+enough"
        );
    }

    #[test]
    fn picks_the_token_endpoint_auth_method() {
        let mut d = discovery(&["RS256"]);
        assert!(!d.post_only());
        d.token_endpoint_auth_methods_supported = Some(vec!["client_secret_post".into()]);
        assert!(d.post_only());
        d.token_endpoint_auth_methods_supported = Some(vec![
            "client_secret_post".into(),
            "client_secret_basic".into(),
        ]);
        assert!(!d.post_only());
    }
}
