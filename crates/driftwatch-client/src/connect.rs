//! The way to Driftwatch: the LAN address in the key first, then its name. What is asked for becomes a byte stream.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use driftwatch_proto::key::{JobKey, KeyInfo};
use driftwatch_proto::{PROTOCOL, Secret, TOKEN_HEADER};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::OnceCell;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

use crate::Error;

const CONNECT: Duration = Duration::from_secs(10);
/// A wrong key is answered after a second.
const ANSWER: Duration = Duration::from_secs(20);

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}
pub type Stream = Box<dyn Io>;

/// Why there is no stream.
#[derive(Debug)]
pub enum Failed {
    /// It may work later.
    Connection(String),
    /// Driftwatch said no.
    Refused(StatusCode),
}

impl From<io::Error> for Failed {
    fn from(e: io::Error) -> Self {
        Self::Connection(e.to_string())
    }
}

impl From<hyper::Error> for Failed {
    fn from(e: hyper::Error) -> Self {
        Self::Connection(e.to_string())
    }
}

pub struct Server {
    lan: Option<SocketAddr>,
    host: String,
    port: u16,
    /// For the `Host` header: with the port, if it isn't the usual one.
    authority: HeaderValue,
    authorization: HeaderValue,
    /// `None` without TLS, which only works on this machine.
    name: Option<ServerName<'static>>,
    ca: Option<[u8; 32]>,
    tls: OnceCell<Arc<ClientConfig>>,
}

impl Server {
    pub fn new(key: &str) -> Result<Self, Error> {
        let key = key.trim();
        let JobKey { ca, lan, url, .. } = JobKey::parse(key).map_err(|_| Error::BadKey)?;
        let (https, authority) = match url.split_once("://") {
            Some(("https", a)) => (true, a),
            Some(("http", a)) => (false, a),
            _ => return Err(Error::BadKey),
        };
        let usual = if https { 443 } else { 80 };
        // The colons of an IPv6 address are in brackets.
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => {
                (host, port.parse().map_err(|_| Error::BadKey)?)
            }
            _ => (authority, usual),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if !https && host != "localhost" {
            return Err(Error::BadKey);
        }
        let name = ServerName::try_from(host.to_string()).map_err(|_| Error::BadKey)?;
        let mut authorization =
            HeaderValue::try_from(format!("Bearer {key}")).map_err(|_| Error::BadKey)?;
        authorization.set_sensitive(true);
        Ok(Self {
            lan,
            host: host.into(),
            port,
            authority: HeaderValue::try_from(authority).map_err(|_| Error::BadKey)?,
            authorization,
            name: https.then_some(name),
            ca,
            tls: OnceCell::new(),
        })
    }

    async fn tcp(&self) -> Result<TcpStream, Failed> {
        let mut why = None;
        if let Some(lan) = self.lan {
            match timeout(CONNECT, TcpStream::connect(lan)).await {
                Ok(Ok(tcp)) => return Ok(tcp),
                Ok(Err(e)) => why = Some(format!("{lan}: {e}")),
                Err(_) => why = Some(format!("{lan} doesn't answer")),
            }
        }
        let at = (self.host.as_str(), self.port);
        let named = match timeout(CONNECT, TcpStream::connect(at)).await {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(e)) => format!("{}: {e}", self.host),
            Err(_) => format!("{} doesn't answer", self.host),
        };
        Err(Failed::Connection(match why {
            Some(why) => format!("{why}; {named}"),
            None => named,
        }))
    }

    async fn connect(&self) -> Result<Stream, Failed> {
        let Some(name) = &self.name else {
            let tcp = self.tcp().await?;
            tcp.set_nodelay(true)?;
            return Ok(Box::new(tcp));
        };
        let config = self.tls.get_or_try_init(|| self.trusted(name)).await?;
        Ok(Box::new(self.secured(config, name).await?))
    }

    async fn secured(
        &self,
        config: &Arc<ClientConfig>,
        name: &ServerName<'static>,
    ) -> Result<impl Io + use<>, Failed> {
        let tcp = self.tcp().await?;
        tcp.set_nodelay(true)?;
        let tls = TlsConnector::from(Arc::clone(config)).connect(name.clone(), tcp);
        match timeout(CONNECT, tls).await {
            Ok(tls) => tls.map_err(|e| Failed::Connection(format!("TLS: {e}"))),
            Err(_) => Err(Failed::Connection("TLS: no answer".into())),
        }
    }

    /// Whom to trust. With a hash in the key, the CA comes from Driftwatch itself, over a connection that isn't trusted yet.
    /// It gets no secret, and the hash says whether the answer is right.
    async fn trusted(&self, name: &ServerName<'static>) -> Result<Arc<ClientConfig>, Failed> {
        let mut roots = RootCertStore::empty();
        match self.ca {
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
            Some(hash) => {
                let provider = provider();
                let anyone = Arc::new(Anyone(Arc::clone(&provider)));
                let config = builder(provider)
                    .dangerous()
                    .with_custom_certificate_verifier(anyone)
                    .with_no_client_auth();
                let io = self.secured(&http1(config), name).await?;
                let request = self
                    .request("/api/v1/ca")
                    .body(Empty::new())
                    .expect("a path without anything unusual");
                let response = send(io, request).await?;
                let pem = whole(response, "the CA certificate").await?;
                let found = CertificateDer::pem_slice_iter(&pem)
                    .filter_map(Result::ok)
                    .find(|der| Sha256::digest(der)[..] == hash);
                let Some(ca) = found else {
                    return Err(Failed::Connection(
                        "Driftwatch's CA isn't the one in the key: a new CA needs new keys".into(),
                    ));
                };
                roots
                    .add(ca)
                    .map_err(|e| Failed::Connection(format!("the CA certificate: {e}")))?;
            }
        }
        let config = builder(provider())
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(http1(config))
    }

    fn request(&self, path: &str) -> hyper::http::request::Builder {
        Request::get(path)
            .header(header::HOST, &self.authority)
            .header(
                header::USER_AGENT,
                concat!("driftwatch-client/", env!("CARGO_PKG_VERSION")),
            )
    }

    /// What the key is good for.
    pub async fn key(&self) -> Result<KeyInfo, Error> {
        let asked = async {
            let io = self.connect().await?;
            let request = self
                .request("/api/v1/jobs/key")
                .header(header::AUTHORIZATION, &self.authorization)
                .body(Empty::new())
                .expect("a path without anything unusual");
            let response = send(io, request).await?;
            if response.status() != StatusCode::OK {
                return Err(Failed::Refused(response.status()));
            }
            let body = whole(response, "what the key is for").await?;
            KeyInfo::parse(&body)
                .ok_or_else(|| Failed::Connection("the answer isn't from Driftwatch".into()))
        };
        asked.await.map_err(|e| match e {
            Failed::Refused(StatusCode::UNAUTHORIZED) => Error::KeyRefused,
            Failed::Refused(status) => Error::Connection(format!("HTTP {status}")),
            Failed::Connection(why) => Error::Connection(why),
        })
    }

    /// Asks for a stream, with the key, and the job's own token if there is one.
    pub async fn stream(&self, path: &str, token: Option<&Secret>) -> Result<Stream, Failed> {
        let io = self.connect().await?;
        let mut request = self
            .request(path)
            .header(header::AUTHORIZATION, &self.authorization)
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, PROTOCOL);
        if let Some(token) = token {
            let mut value = HeaderValue::try_from(&token.0)
                .map_err(|_| Failed::Connection("the job's token isn't valid".into()))?;
            value.set_sensitive(true);
            request = request.header(TOKEN_HEADER, value);
        }
        let request = request
            .body(Empty::new())
            .map_err(|_| Failed::Connection("not a valid request".into()))?;
        let response = send(io, request).await?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(Failed::Refused(response.status()));
        }
        let upgrade = response.headers().get(header::UPGRADE);
        if upgrade.is_none_or(|u| u != PROTOCOL) {
            return Err(Failed::Connection(
                "the answer is for another protocol".into(),
            ));
        }
        let upgraded = hyper::upgrade::on(response).await?;
        Ok(Box::new(TokioIo::new(upgraded)))
    }
}

async fn send(
    io: impl Io + 'static,
    request: Request<Empty<Bytes>>,
) -> Result<Response<Incoming>, Failed> {
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
    tokio::spawn(async move {
        if let Err(e) = connection.with_upgrades().await {
            tracing::debug!("a connection to Driftwatch: {e}");
        }
    });
    match timeout(ANSWER, sender.send_request(request)).await {
        Ok(response) => Ok(response?),
        Err(_) => Err(Failed::Connection("no answer".into())),
    }
}

/// The body of a small answer.
async fn whole(response: Response<Incoming>, what: &str) -> Result<Bytes, Failed> {
    let body = Limited::new(response.into_body(), 64 << 10).collect();
    match timeout(ANSWER, body).await {
        Ok(Ok(body)) => Ok(body.to_bytes()),
        Ok(Err(e)) => Err(Failed::Connection(format!("{what}: {e}"))),
        Err(_) => Err(Failed::Connection(format!("{what}: no answer"))),
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn builder(
    provider: Arc<CryptoProvider>,
) -> rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier> {
    ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("the provider has both TLS versions")
}

/// An upgrade needs HTTP/1.1.
fn http1(mut config: ClientConfig) -> Arc<ClientConfig> {
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

/// Takes any certificate. Only for the one request that gets the CA, whose hash is in the key.
#[derive(Debug)]
struct Anyone(Arc<CryptoProvider>);

impl ServerCertVerifier for Anyone {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let all = &self.0.signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, all)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let all = &self.0.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, all)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
