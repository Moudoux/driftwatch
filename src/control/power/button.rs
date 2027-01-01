//! A power button on the network: an ESP8266 wired to the motherboard's power
//! pins, with `POST /press` (a short press), `POST /force-off` (held for 6
//! seconds) and a page at `/`, all behind an HTTP digest login.
//!
//! What its web server (ESP8266WebServer 3.1.2, `authenticateDigest` and
//! `requestAuthentication`) needs from a client:
//!
//! - It knows one nonce at a time, and every request without a valid login
//!   replaces it. So a login can be refused because someone else asked in
//!   between, and is tried once more. That is safe: a 401 means no press.
//! - It looks for `nonce="` as text, which is also in `cnonce="`: `nonce` must
//!   come first in the header.
//!
//! A press is never sent again after anything but a 401, such as no answer:
//! two presses could turn a machine on and off again.

use anyhow::{Context, Result, anyhow, bail};
use axum::http::{Method, Request, Response, StatusCode, header};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use url::Url;

use super::{Action, NotDone};
use crate::control::outbound::HttpClient;

#[derive(Clone, Serialize, Deserialize)]
pub struct PowerButton {
    /// Host name or IP address, with a port if it isn't 80.
    pub address: String,
    pub username: String,
    password: String,
}

#[derive(Deserialize)]
pub struct Input {
    address: String,
    username: String,
    /// Missing or empty keeps the stored one.
    password: Option<String>,
}

fn clean_address(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix("http://")
        .unwrap_or(raw)
        .trim_end_matches('/');
    let bad = || "the address must be a host name or IP address, such as 192.168.1.50".to_string();
    if raw.is_empty() || raw.contains(['/', '@', '?', '#', '\\']) {
        return Err(bad());
    }
    let url = Url::parse(&format!("http://{raw}/")).map_err(|_| bad())?;
    let host = url.host_str().ok_or_else(bad)?;
    Ok(match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    })
}

impl Input {
    pub fn complete(self, old: Option<PowerButton>) -> Result<PowerButton, String> {
        let address = clean_address(&self.address)?;
        let username = self.username.trim().to_string();
        // It goes between quotes in a header, and before a colon in the hash.
        if username.is_empty()
            || username.len() > 64
            || !username
                .bytes()
                .all(|b| (b' '..=b'~').contains(&b) && !matches!(b, b'"' | b'\\' | b':'))
        {
            return Err("this user name can't be used".into());
        }
        let password = match self.password.filter(|p| !p.is_empty()) {
            Some(p) if p.len() > 256 => return Err("the password is too long".into()),
            Some(p) => p,
            // Not for another address: it would get a login it can guess the
            // password from.
            None => old
                .filter(|o| o.address == address)
                .map(|o| o.password)
                .ok_or("enter the password")?,
        };
        Ok(PowerButton {
            address,
            username,
            password,
        })
    }
}

/// What a `WWW-Authenticate: Digest` header asks for.
#[derive(Debug, PartialEq)]
struct Challenge {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    qop: bool,
}

impl Challenge {
    fn parse(header: &str) -> Option<Self> {
        let (scheme, mut rest) = header.trim().split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("digest") {
            return None;
        }
        let (mut realm, mut nonce, mut opaque, mut qop) = (None, None, None, false);
        while let Some((key, after)) = rest.split_once('=') {
            let after = after.trim_start();
            let (value, next) = match after.strip_prefix('"') {
                Some(quoted) => quoted.split_once('"')?,
                None => after.split_at(after.find(',').unwrap_or(after.len())),
            };
            // An escaped quote: nothing this is for sends one.
            if value.contains('\\') {
                return None;
            }
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "realm" => realm = Some(value.to_string()),
                "nonce" => nonce = Some(value.to_string()),
                "opaque" => opaque = Some(value.to_string()),
                "qop" => qop = value.split(',').any(|q| q.trim() == "auth"),
                "algorithm" if !value.eq_ignore_ascii_case("md5") => return None,
                _ => {}
            }
            rest = next.trim_start().trim_start_matches(',');
        }
        Some(Challenge {
            realm: realm?,
            nonce: nonce?,
            opaque,
            qop,
        })
    }
}

fn md5_hex(s: &str) -> String {
    format!("{:x}", md5::compute(s))
}

/// The `Authorization` header (RFC 2617, or RFC 2069 without `qop`).
fn authorization(
    c: &Challenge,
    username: &str,
    password: &str,
    method: &Method,
    path: &str,
    cnonce: &str,
) -> String {
    let Challenge { realm, nonce, .. } = c;
    let ha1 = md5_hex(&format!("{username}:{realm}:{password}"));
    let ha2 = md5_hex(&format!("{method}:{path}"));
    let (response, qop) = if c.qop {
        (
            md5_hex(&format!("{ha1}:{nonce}:00000001:{cnonce}:auth:{ha2}")),
            format!(", qop=auth, nc=00000001, cnonce=\"{cnonce}\""),
        )
    } else {
        (md5_hex(&format!("{ha1}:{nonce}:{ha2}")), String::new())
    };
    let opaque = match &c.opaque {
        Some(o) => format!(", opaque=\"{o}\""),
        None => String::new(),
    };
    format!(
        "Digest username=\"{username}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{path}\"{qop}, response=\"{response}\"{opaque}"
    )
}

impl PowerButton {
    pub async fn check(&self, http: &HttpClient) -> Result<()> {
        self.request(http, Method::GET, "/")
            .await
            .map_err(NotDone::error)
    }

    pub async fn run(&self, http: &HttpClient, action: Action) -> Result<(), NotDone> {
        let path = match action {
            Action::On | Action::Off => "/press",
            Action::ForceOff => "/force-off",
        };
        self.request(http, Method::POST, path).await
    }

    async fn request(&self, http: &HttpClient, method: Method, path: &str) -> Result<(), NotDone> {
        let mut res = self.ask(http).await.map_err(NotDone::Nothing)?;
        for _ in 0..2 {
            let request = self
                .challenge(&res)
                .and_then(|c| self.build(&method, path, Some(&c)))
                .map_err(NotDone::Nothing)?;
            res = http.fetch(request).await.map_err(|e| {
                if method == Method::POST {
                    NotDone::Unknown(anyhow!("no answer from the power button ({e:#}). It may have pressed anyway: see what the machine does before you try again"))
                } else {
                    NotDone::Nothing(self.unreachable(e))
                }
            })?;
            if res.status() != StatusCode::UNAUTHORIZED {
                break;
            }
        }
        match res.status() {
            s if s.is_success() => Ok(()),
            StatusCode::UNAUTHORIZED => Err(NotDone::Nothing(anyhow!(
                "the power button doesn't take this user name and password"
            ))),
            // By somebody else, so what comes of it isn't known here.
            StatusCode::CONFLICT => Err(NotDone::Unknown(anyhow!(
                "the button is being pressed right now"
            ))),
            s => Err(NotDone::Unknown(anyhow!(
                "the power button answered with HTTP {s}"
            ))),
        }
    }

    /// The page first, always: it presses nothing, and says what to log in to.
    async fn ask(&self, http: &HttpClient) -> Result<Response<Bytes>> {
        let res = http
            .fetch(self.build(&Method::GET, "/", None)?)
            .await
            .map_err(|e| self.unreachable(e))?;
        if res.status() == StatusCode::SERVICE_UNAVAILABLE {
            bail!("the power button has no password yet; set one with its setup_wifi.py");
        }
        if res.status() != StatusCode::UNAUTHORIZED {
            bail!(
                "something answered at {}, but it doesn't ask for a login as the power button does",
                self.address
            );
        }
        Ok(res)
    }

    fn unreachable(&self, e: anyhow::Error) -> anyhow::Error {
        // Multicast DNS doesn't leave a container's network.
        let hint = if self.address.ends_with(".local") {
            ". Names in .local usually don't work from a container: use its IP address"
        } else {
            ""
        };
        anyhow!(
            "couldn't reach the power button at {}: {e:#}{hint}",
            self.address
        )
    }

    fn challenge(&self, res: &Response<Bytes>) -> Result<Challenge> {
        res.headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|h| h.to_str().ok())
            .and_then(Challenge::parse)
            .with_context(|| {
                format!(
                    "{} asks for another kind of login than the power button does",
                    self.address
                )
            })
    }

    fn build(
        &self,
        method: &Method,
        path: &str,
        challenge: Option<&Challenge>,
    ) -> Result<Request<Vec<u8>>> {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("http://{}{path}", self.address));
        if let Some(c) = challenge {
            let cnonce = format!("{:016x}", rand::random::<u64>());
            let value = authorization(c, &self.username, &self.password, method, path, &cnonce);
            let mut value = header::HeaderValue::from_str(&value)?;
            value.set_sensitive(true);
            req = req.header(header::AUTHORIZATION, value);
        }
        Ok(req.body(Vec::new())?)
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::Router;
    use axum::extract::State;
    use axum::http::{HeaderMap, Uri};
    use axum::response::IntoResponse;

    use super::*;

    pub const PASSWORD: &str = "correct horse";
    const REALM: &str = "PC power button";

    #[derive(Default)]
    struct Inner {
        nonce: String,
        presses: Vec<String>,
        /// Logins to refuse, as when another client took the nonce.
        steal: u32,
        /// Presses, but never answers.
        hang: bool,
    }

    /// Checks logins the way the firmware's web server does.
    pub struct FakeButton {
        pub address: String,
        inner: Arc<Mutex<Inner>>,
    }

    /// `_extractParam`: whatever follows the first match.
    fn param<'a>(h: &'a str, name: &str, end: char) -> &'a str {
        let Some(at) = h.find(name) else { return "" };
        let rest = &h[at + name.len()..];
        &rest[..rest.find(end).unwrap_or(rest.len())]
    }

    fn valid(h: &str, method: &Method, nonce: &str) -> bool {
        let q = |name| param(h, name, '"');
        let ha1 = md5_hex(&format!("power:{REALM}:{PASSWORD}"));
        let ha2 = md5_hex(&format!("{method}:{}", q("uri=\"")));
        let (nc, cnonce) = (param(h, "nc=", ','), q("cnonce=\""));
        h.starts_with("Digest")
            && q("username=\"") == "power"
            && q("realm=\"") == REALM
            && !nonce.is_empty()
            && q("nonce=\"") == nonce
            && q("opaque=\"") == "0p"
            && h.contains("qop=auth")
            && q("response=\"") == md5_hex(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"))
    }

    async fn handle(
        State(inner): State<Arc<Mutex<Inner>>>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
    ) -> axum::response::Response {
        let hang = {
            let mut i = inner.lock().unwrap();
            let auth = headers
                .get(header::AUTHORIZATION)
                .and_then(|h| h.to_str().ok());
            if auth.is_some() && i.steal > 0 {
                i.steal -= 1;
                i.nonce = "stolen".into();
            }
            if !auth.is_some_and(|h| valid(h, &method, &i.nonce)) {
                i.nonce = format!("{:032x}", rand::random::<u128>());
                let ask = format!(
                    "Digest realm=\"{REALM}\", qop=\"auth\", nonce=\"{}\", opaque=\"0p\"",
                    i.nonce
                );
                return (
                    StatusCode::UNAUTHORIZED,
                    [(header::WWW_AUTHENTICATE, ask)],
                    "Log in.",
                )
                    .into_response();
            }
            if method == Method::POST {
                i.presses.push(uri.path().to_string());
            }
            i.hang && method == Method::POST
        };
        if hang {
            std::future::pending::<()>().await;
        }
        "Pressed.\n".into_response()
    }

    impl FakeButton {
        pub async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let inner = Arc::new(Mutex::new(Inner::default()));
            let router = Router::new().fallback(handle).with_state(inner.clone());
            tokio::spawn(async move { axum::serve(listener, router).await });
            FakeButton { address, inner }
        }

        pub fn presses(&self) -> Vec<String> {
            self.inner.lock().unwrap().presses.clone()
        }

        /// Presses, but never answers.
        pub fn hang(&self, hang: bool) {
            self.inner.lock().unwrap().hang = hang;
        }

        fn client(&self, password: &str) -> PowerButton {
            PowerButton {
                address: self.address.clone(),
                username: "power".into(),
                password: password.into(),
            }
        }
    }

    fn http() -> HttpClient {
        HttpClient::new(
            crate::pki::web_client_config(None).unwrap(),
            |_| true,
            Duration::from_millis(500),
        )
    }

    /// The example in RFC 2617, section 3.5.
    #[test]
    fn rfc_example() {
        let c = Challenge::parse(
            "Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", \
             nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
        )
        .unwrap();
        let h = authorization(
            &c,
            "Mufasa",
            "Circle Of Life",
            &Method::GET,
            "/dir/index.html",
            "0a4f113b",
        );
        assert!(
            h.contains("response=\"6629fae49393a05397450978507c4ef1\""),
            "{h}"
        );
        assert!(h.find("nonce=\"") < h.find("cnonce=\""));
    }

    #[test]
    fn challenges() {
        for bad in [
            "",
            "Basic realm=\"x\"",
            "Digest realm=\"x\"",
            "Digest realm=\"x\", nonce=\"y\", algorithm=SHA-256",
            "Digest realm=\"x, nonce=",
        ] {
            assert_eq!(Challenge::parse(bad), None, "{bad}");
        }
        let c = Challenge::parse("digest nonce=\"a=b\",algorithm=MD5, realm=\"\"").unwrap();
        assert_eq!((c.nonce.as_str(), c.qop, c.opaque), ("a=b", false, None));
    }

    #[test]
    fn addresses() {
        for (raw, want) in [
            (" 192.168.1.50 ", Some("192.168.1.50")),
            ("http://Z97-Power.local/", Some("z97-power.local")),
            ("button:8080", Some("button:8080")),
            ("[fe80::1]", Some("[fe80::1]")),
            ("https://button", None),
            ("button/press", None),
            ("user@button", None),
            ("", None),
            ("a b", None),
        ] {
            assert_eq!(clean_address(raw).ok().as_deref(), want, "{raw}");
        }
    }

    #[tokio::test]
    async fn pressing() {
        let b = FakeButton::start().await;
        let good = b.client(PASSWORD);
        good.check(&http()).await.unwrap();
        assert!(b.presses().is_empty());
        good.run(&http(), Action::On).await.unwrap();
        good.run(&http(), Action::ForceOff).await.unwrap();
        assert_eq!(b.presses(), ["/press", "/force-off"]);

        let e = b
            .client("wrong")
            .run(&http(), Action::On)
            .await
            .unwrap_err();
        assert!(matches!(e, NotDone::Nothing(_)), "it may be tried again");
        let e = e.error();
        assert!(e.to_string().contains("user name and password"), "{e}");
        assert_eq!(b.presses().len(), 2);

        // Someone else's request took the nonce: once more is enough.
        b.inner.lock().unwrap().steal = 1;
        good.run(&http(), Action::On).await.unwrap();
        assert_eq!(b.presses().len(), 3);
    }

    /// No answer could be a lost one: the press isn't repeated.
    #[tokio::test]
    async fn no_second_press_after_a_timeout() {
        let b = FakeButton::start().await;
        b.inner.lock().unwrap().hang = true;
        let e = b
            .client(PASSWORD)
            .run(&http(), Action::On)
            .await
            .unwrap_err();
        assert!(matches!(e, NotDone::Unknown(_)), "it would press again");
        let e = e.error();
        assert!(e.to_string().contains("may have pressed"), "{e}");
        assert_eq!(b.presses(), ["/press"]);
    }

    #[tokio::test]
    async fn not_a_button() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let router = Router::new().fallback(|| async { "router" });
        tokio::spawn(async move { axum::serve(listener, router).await });
        let b = PowerButton {
            address,
            username: "power".into(),
            password: "x".into(),
        };
        assert!(b.check(&http()).await.is_err());
    }
}
