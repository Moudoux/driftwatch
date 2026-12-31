//! HTTP(S) client for the services the control server calls on its own: the
//! OpenID Connect issuer, Switchboard and power control. hyper over rustls (aws-lc-rs).
//! Redirects are never followed, so a secret sent to one address can't be
//! sent on to another.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::http::{HeaderValue, Method, Request, Response, StatusCode, header};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use serde::de::DeserializeOwned;
use tokio_rustls::TlsConnector;

const MAX_BODY: usize = 1 << 20;

#[derive(Clone)]
pub struct HttpClient {
    tls: Arc<rustls::ClientConfig>,
    /// Hosts plain `http://` may go to; everything else needs https.
    plain_ok: fn(&str) -> bool,
    timeout: Duration,
}

impl HttpClient {
    pub fn new(
        tls: Arc<rustls::ClientConfig>,
        plain_ok: fn(&str) -> bool,
        timeout: Duration,
    ) -> Self {
        Self {
            tls,
            plain_ok,
            timeout,
        }
    }

    pub async fn get_json<T: DeserializeOwned>(&self, what: &str, url: &str) -> Result<T> {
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
    /// the client's timeout.
    pub async fn send(&self, req: Request<Vec<u8>>) -> Result<(StatusCode, Bytes)> {
        let res = self.fetch(req).await?;
        Ok((res.status(), res.into_body()))
    }

    /// `send`, with the answer's headers.
    pub async fn fetch(&self, req: Request<Vec<u8>>) -> Result<Response<Bytes>> {
        match tokio::time::timeout(self.timeout, self.send_inner(req)).await {
            Ok(r) => r,
            Err(_) => bail!("request timed out"),
        }
    }

    async fn send_inner(&self, req: Request<Vec<u8>>) -> Result<Response<Bytes>> {
        let (mut parts, body) = req.into_parts();
        let uri = parts.uri.clone();
        let https = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => bail!("unsupported URL {uri}"),
        };
        let host = uri.host().context("URL has no host")?.to_string();
        if !https && !(self.plain_ok)(&host) {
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
        let (head, body) = res.into_parts();
        let body = Limited::new(body, MAX_BODY)
            .collect()
            .await
            .map_err(|e| anyhow!("read response from {host}: {e}"))?
            .to_bytes();
        Ok(Response::from_parts(head, body))
    }
}
