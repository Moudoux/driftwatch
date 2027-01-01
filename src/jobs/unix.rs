//! Requests over a Unix socket: from `docker-jobs` to Docker, and from the agent to `docker-jobs`.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use driftwatch_proto::Reason;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;

use crate::http;

/// For what should be quick.
pub const QUICK: Duration = Duration::from_secs(30);

/// A request that didn't work out.
#[derive(Debug)]
pub struct Refused {
    /// `None` if there was no answer.
    pub status: Option<StatusCode>,
    /// Only `docker-jobs` gives one.
    pub reason: Option<Reason>,
    pub message: String,
}

impl Refused {
    pub fn silent(message: impl fmt::Display) -> Self {
        Self {
            status: None,
            reason: None,
            message: message.to_string(),
        }
    }

    pub fn is(&self, status: StatusCode) -> bool {
        self.status == Some(status)
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// Both Docker and `docker-jobs` explain themselves like this.
#[derive(Deserialize)]
struct Explanation {
    message: String,
    #[serde(default)]
    reason: Option<Reason>,
}

/// The answer, if it was a success, or what it says is wrong.
pub async fn explained(
    response: Response<Incoming>,
    name: &str,
) -> Result<Response<Incoming>, Refused> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    // `read_ok` would put the status in front of the JSON.
    let text = http_body_util::BodyExt::collect(http_body_util::Limited::new(
        response.into_body(),
        1 << 20,
    ))
    .await
    .map(|b| b.to_bytes())
    .unwrap_or_default();
    let (message, reason) = match serde_json::from_slice::<Explanation>(&text).ok() {
        Some(e) => (e.message, e.reason),
        None => (format!("{name} answered HTTP {status}"), None),
    };
    Err(Refused {
        status: Some(status),
        reason,
        message,
    })
}

#[derive(Clone, Debug)]
pub struct Client {
    socket: PathBuf,
    /// Who is there, for messages.
    name: &'static str,
    /// For `get`.
    quick: Duration,
}

impl Client {
    pub fn new(socket: PathBuf, name: &'static str) -> Self {
        Self {
            socket,
            name,
            quick: QUICK,
        }
    }

    #[cfg(test)]
    pub fn with_quick(mut self, quick: Duration) -> Self {
        self.quick = quick;
        self
    }

    /// Sends a request and returns the answer with its body still to come, if it was a success. Dropping the future or the
    /// answer closes the connection, which is how a pull is cancelled.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<Response<Incoming>, Refused> {
        self.send_with(method, path, body, None).await
    }

    /// With one more header.
    pub async fn send_with(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
        more: Option<(HeaderName, HeaderValue)>,
    ) -> Result<Response<Incoming>, Refused> {
        let io = UnixStream::connect(&self.socket).await.map_err(|e| {
            Refused::silent(format!(
                "connect to {} at {}: {e}",
                self.name,
                self.socket.display()
            ))
        })?;
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "localhost");
        if let Some((name, value)) = more {
            request = request.header(name, value);
        }
        let body = match body {
            None => Bytes::new(),
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                serde_json::to_vec(body).map_err(Refused::silent)?.into()
            }
        };
        let request = request.body(Full::new(body)).map_err(Refused::silent)?;
        let response = http::send(io, request)
            .await
            .map_err(|e| Refused::silent(format!("{}: {e:#}", self.name)))?;
        explained(response, self.name).await
    }

    /// A request whose whole answer has to come within `limit`.
    pub async fn bytes(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
        limit: Option<Duration>,
    ) -> Result<Bytes, Refused> {
        let whole = async {
            let response = self.send(method, path, body).await?;
            http::read_ok_within(response, 16 << 20)
                .await
                .map_err(|e| Refused::silent(format!("{}: {e:#}", self.name)))
        };
        match limit {
            None => whole.await,
            Some(limit) => tokio::time::timeout(limit, whole)
                .await
                .unwrap_or_else(|_| {
                    Err(Refused::silent(format!(
                        "{} didn't answer in time",
                        self.name
                    )))
                }),
        }
    }

    pub async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
        limit: Option<Duration>,
    ) -> Result<T, Refused> {
        let bytes = self.bytes(method, path, body, limit).await?;
        // Without serde's message, which can quote what it read.
        serde_json::from_slice(&bytes)
            .map_err(|_| Refused::silent(format!("{} gave an unexpected answer", self.name)))
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Refused> {
        self.get_within(path, self.quick).await
    }

    pub async fn get_within<T: DeserializeOwned>(
        &self,
        path: &str,
        limit: Duration,
    ) -> Result<T, Refused> {
        self.json(Method::GET, path, None::<&()>, Some(limit)).await
    }
}
