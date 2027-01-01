//! Streams over the LAN: the agent connects to Driftwatch's public port, with the address, name, CA and token that
//! Driftwatch gave it for this job alone.

use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use driftwatch_proto::{PROTOCOL, Reason, Secret};
use http_body_util::Empty;
use hyper::header::{self, HeaderValue};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustls_pki_types::ServerName;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use super::ports::{Stream, Streams};
use super::{Failure, JobId};
use crate::pki;

const CONNECT: Duration = Duration::from_secs(10);
/// Driftwatch answers once the submitter's stream is there, or after 10 seconds that it isn't.
const ANSWER: Duration = Duration::from_secs(20);

/// Where a job's data streams go.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Target {
    /// An IP address with a port: nothing is looked up.
    pub address: SocketAddr,
    /// The name in the certificate, and for a reverse proxy.
    pub server_name: String,
    /// The only CA to trust, as PEM. Without it, the public ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<String>,
    pub token: Secret,
}

pub struct Dial {
    job: JobId,
    address: SocketAddr,
    name: ServerName<'static>,
    host: HeaderValue,
    authorization: HeaderValue,
    tls: TlsConnector,
}

impl Dial {
    pub fn new(job: JobId, target: &Target) -> Result<Self, Failure> {
        let wrong = |what: &str| Failure::bad(format!("data: {what}"));
        let tls = match &target.ca {
            Some(ca) => pki::private_client_config(ca),
            None => pki::web_client_config(None),
        }
        .map_err(|_| wrong("the CA isn't valid"))?;
        let mut authorization = HeaderValue::try_from(format!("Bearer {}", target.token.0))
            .map_err(|_| wrong("the token isn't valid"))?;
        authorization.set_sensitive(true);
        Ok(Self {
            job,
            address: target.address,
            name: ServerName::try_from(target.server_name.clone())
                .map_err(|_| wrong("the server's name isn't valid"))?,
            host: HeaderValue::try_from(&target.server_name)
                .map_err(|_| wrong("the server's name isn't valid"))?,
            authorization,
            tls: tls.into(),
        })
    }

    async fn connect(&self) -> Result<TlsStream<TcpStream>> {
        let tcp = TcpStream::connect(self.address)
            .await
            .with_context(|| format!("connect to {}", self.address))?;
        tcp.set_nodelay(true)?;
        self.tls
            .connect(self.name.clone(), tcp)
            .await
            .with_context(|| format!("TLS with {}", self.address))
    }

    async fn connect_in_time(&self) -> Result<TlsStream<TcpStream>> {
        tokio::time::timeout(CONNECT, self.connect())
            .await
            .map_err(|_| anyhow!("{} doesn't answer", self.address))?
    }

    /// Whether Driftwatch can be reached at all. Otherwise the job's mounts would hang, and nothing would say why.
    pub async fn check(&self) -> Result<(), Failure> {
        const TRIES: u32 = 3;
        let mut tried = 0;
        loop {
            let Err(e) = self.connect_in_time().await else {
                return Ok(());
            };
            tried += 1;
            if tried == TRIES {
                return Err(Failure::new(
                    Reason::LanUnreachable,
                    format!("this machine can't reach Driftwatch over the LAN: {e:#}"),
                ));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn upgraded(&self) -> Result<TlsStream<TcpStream>> {
        let io = self.connect_in_time().await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
        tokio::spawn(async move {
            if let Err(e) = connection.with_upgrades().await {
                tracing::debug!("data stream: {e}");
            }
        });
        // Driftwatch takes each name once.
        let conn = pki::hex(&rand::random::<[u8; 16]>());
        let request = Request::get(format!("/api/v1/agent/jobs/{}/data/{conn}", self.job))
            .header(header::HOST, &self.host)
            .header(header::AUTHORIZATION, &self.authorization)
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, PROTOCOL)
            .header(
                header::USER_AGENT,
                concat!("driftwatch/", env!("CARGO_PKG_VERSION")),
            )
            .body(Empty::<Bytes>::new())?;
        let response = tokio::time::timeout(ANSWER, sender.send_request(request))
            .await
            .map_err(|_| anyhow!("no answer to the request for a stream"))??;
        ensure!(
            response.status() == StatusCode::SWITCHING_PROTOCOLS,
            "no stream: HTTP {}",
            response.status()
        );
        let upgrade = response.headers().get(header::UPGRADE);
        ensure!(
            upgrade.is_some_and(|u| u == PROTOCOL),
            "the answer is for another protocol"
        );
        let parts = hyper::upgrade::on(response)
            .await?
            .downcast::<TokioIo<TlsStream<TcpStream>>>()
            .map_err(|_| anyhow!("not the connection that was upgraded"))?;
        if !parts.read_buf.is_empty() {
            // The other end is a server: it has nothing to say before the first call.
            bail!("data before the first call");
        }
        Ok(parts.io.into_inner())
    }
}

impl Streams for Dial {
    fn open(&self) -> Pin<Box<dyn Future<Output = Result<Stream>> + Send + '_>> {
        Box::pin(async { Ok(Box::new(self.upgraded().await?) as Stream) })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Arc;

    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_rustls::TlsAcceptor;

    const NAME: &str = "pi.agent.driftwatch";

    /// A server with a certificate for `NAME` that gives every request the same answer, and then echoes.
    async fn server(answer: &'static str) -> (Target, mpsc::UnboundedReceiver<String>) {
        let (ca, key) = pki::Ca::generate().unwrap();
        let own = pki::Ca::load(&ca, &key).unwrap().issue_agent("pi").unwrap();
        let chain = vec![CertificateDer::from_pem_slice(own.cert_pem.as_bytes()).unwrap()];
        let key = PrivateKeyDer::from_pem_slice(own.key_pem.as_bytes()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    continue;
                };
                let mut io = BufReader::new(tls);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    if io.read_line(&mut head).await.unwrap_or(0) == 0 {
                        break;
                    }
                }
                if head.is_empty() {
                    continue;
                }
                let _ = tx.send(head);
                io.write_all(answer.as_bytes()).await.unwrap();
                io.flush().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0; 64];
                    while let Ok(n @ 1..) = io.read(&mut buf).await {
                        io.write_all(&buf[..n]).await.unwrap();
                        io.flush().await.unwrap();
                    }
                });
            }
        });
        let target = Target {
            address,
            server_name: NAME.into(),
            ca: Some(ca),
            token: Secret("hunter2".into()),
        };
        (target, requests)
    }

    /// Somewhere that can be reached, but never gives a stream. It lives as long as the tests.
    pub fn nowhere() -> &'static Target {
        static TARGET: std::sync::OnceLock<Target> = std::sync::OnceLock::new();
        TARGET.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let no = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
                    let (target, _requests) = server(no).await;
                    tx.send(target).unwrap();
                    std::future::pending::<()>().await;
                });
            });
            rx.recv().unwrap()
        })
    }

    fn dial(target: &Target) -> Dial {
        Dial::new(JobId::try_from("a".repeat(32)).unwrap(), target).unwrap()
    }

    async fn error(target: &Target) -> String {
        match dial(target).open().await {
            Ok(_) => panic!("got a stream"),
            Err(e) => format!("{e:#}"),
        }
    }

    const YES: &str = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: driftwatch-job/1\r\n\r\n";

    #[tokio::test]
    async fn a_request_becomes_a_stream() {
        let (target, mut requests) = server(YES).await;
        let dial = dial(&target);
        let mut names = vec![];
        for _ in 0..2 {
            let mut stream = dial.open().await.unwrap();
            stream.write_all(b"call").await.unwrap();
            stream.flush().await.unwrap();
            let mut back = [0; 4];
            stream.read_exact(&mut back).await.unwrap();
            assert_eq!(&back, b"call");
            let head = requests.recv().await.unwrap();
            let path = head.split(' ').nth(1).unwrap().to_string();
            let start = format!("/api/v1/agent/jobs/{}/data/", "a".repeat(32));
            assert_eq!(path.strip_prefix(&start).unwrap().len(), 32);
            names.push(path);
            let head = head.to_lowercase();
            for line in [
                "authorization: bearer hunter2\r\n",
                "upgrade: driftwatch-job/1\r\n",
                "connection: upgrade\r\n",
                "host: pi.agent.driftwatch\r\n",
            ] {
                assert!(head.contains(line), "{line}");
            }
        }
        assert_ne!(names[0], names[1]);
    }

    #[tokio::test]
    async fn anything_else_is_no_stream() {
        let (target, _requests) =
            server("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n").await;
        assert!(error(&target).await.contains("503"));
        let (target, _requests) = server(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        )
        .await;
        assert!(error(&target).await.contains("another protocol"));
    }

    #[tokio::test]
    async fn the_token_goes_to_the_right_server_only() {
        let (mut target, mut requests) = server(YES).await;
        target.server_name = "nas.agent.driftwatch".into();
        assert!(error(&target).await.contains("TLS"));
        target.server_name = NAME.into();
        // Another private CA, and the public ones.
        target.ca = Some(pki::Ca::generate().unwrap().0);
        assert!(error(&target).await.contains("TLS"));
        target.ca = None;
        assert!(error(&target).await.contains("TLS"));
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_way_that_does_not_work_is_found_before_the_pull() {
        let (mut target, mut requests) = server(YES).await;
        assert_eq!(dial(&target).check().await, Ok(()));
        target.server_name = "nas.agent.driftwatch".into();
        let failure = dial(&target).check().await.unwrap_err();
        assert_eq!(failure.reason, Reason::LanUnreachable);
        assert!(failure.message.contains("TLS"), "{failure}");
        assert!(requests.try_recv().is_err(), "it only connects");
    }

    #[test]
    fn targets_that_cannot_work_are_refused() {
        let target = |change: fn(&mut Target)| {
            let mut target = Target {
                address: "192.0.2.1:443".parse().unwrap(),
                server_name: "logs.example.lan".into(),
                ca: None,
                token: Secret("hunter2".into()),
            };
            change(&mut target);
            Dial::new(JobId::try_from("a".repeat(32)).unwrap(), &target).map(drop)
        };
        assert!(target(|_| {}).is_ok());
        assert!(target(|t| t.server_name = "a b".into()).is_err());
        assert!(target(|t| t.ca = Some("-----BEGIN".into())).is_err());
        let refused = target(|t| t.token = Secret("hunter2\r\nX: y".into())).unwrap_err();
        assert!(!refused.message.contains("hunter2"));
    }
}
