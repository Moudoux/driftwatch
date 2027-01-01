//! Stands in for Driftwatch for the prototype, which `speed.sh` compares with: pairs an agent's data stream with one from
//! the submitter and copies bytes. `tls=` is for the agent and `plain=` for the submitter.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::TlsAcceptor;

use crate::Args;
use crate::wire::{Stream, read_head, splice};

struct Relay {
    submitters: Mutex<HashMap<String, mpsc::Sender<String>>>,
    waiting: Mutex<HashMap<String, oneshot::Sender<Stream>>>,
    next: AtomicU64,
}

const OK: &[u8] =
    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: driftwatch-job/1\r\n\r\n";

pub async fn run(args: &Args) -> Result<()> {
    let relay = Arc::new(Relay {
        submitters: Mutex::default(),
        waiting: Mutex::default(),
        next: AtomicU64::new(1),
    });
    let chain = CertificateDer::pem_file_iter(args.need("cert")?)?.collect::<Result<_, _>>()?;
    let key = PrivateKeyDer::from_pem_file(args.need("key")?)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let tls = TcpListener::bind(args.need("tls")?).await?;
    let plain = TcpListener::bind(args.need("plain")?).await?;
    loop {
        let (tcp, secure) = tokio::select! {
            a = tls.accept() => (a?.0, true),
            a = plain.accept() => (a?.0, false),
        };
        tcp.set_nodelay(true)?;
        let (relay, acceptor) = (Arc::clone(&relay), acceptor.clone());
        tokio::spawn(async move {
            let io: Stream = if secure {
                Box::new(acceptor.accept(tcp).await?)
            } else {
                Box::new(tcp)
            };
            relay.request(io).await
        });
    }
}

async fn say(io: &mut Stream, text: &[u8]) -> Result<()> {
    io.write_all(text).await?;
    Ok(io.flush().await?)
}

impl Relay {
    async fn request(&self, mut io: Stream) -> Result<()> {
        let head = read_head(&mut io).await?;
        let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        match parts[..] {
            ["attach", job] => self.attach(io, job).await,
            ["data", conn] => {
                let waiting = self.waiting.lock().unwrap().remove(conn);
                if let Some(tx) = waiting {
                    say(&mut io, OK).await?;
                    let _ = tx.send(io);
                }
                Ok(())
            }
            ["agent", job] => {
                let conn = self.next.fetch_add(1, Ordering::Relaxed);
                self.agent(io, job, conn.to_string()).await
            }
            _ => {
                say(
                    &mut io,
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                )
                .await
            }
        }
    }

    /// The submitter's control stream: one line for each data stream it should open.
    async fn attach(&self, mut io: Stream, job: &str) -> Result<()> {
        let (tx, mut rx) = mpsc::channel(64);
        let old = self
            .submitters
            .lock()
            .unwrap()
            .insert(job.into(), tx.clone());
        drop(old);
        say(&mut io, OK).await?;
        let mut buf = [0; 64];
        loop {
            tokio::select! {
                n = io.read(&mut buf) => if !matches!(n, Ok(1..)) { break },
                conn = rx.recv() => {
                    let Some(conn) = conn else { break };
                    if say(&mut io, format!("{conn}\n").as_bytes()).await.is_err() { break }
                }
            }
        }
        let mut submitters = self.submitters.lock().unwrap();
        if submitters.get(job).is_some_and(|t| t.same_channel(&tx)) {
            submitters.remove(job);
        }
        Ok(())
    }

    async fn agent(&self, mut io: Stream, job: &str, conn: String) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap().insert(conn.clone(), tx);
        let submitter = self.submitters.lock().unwrap().get(job).cloned();
        let other = async {
            submitter?.send(conn.clone()).await.ok()?;
            rx.await.ok()
        };
        let Ok(Some(other)) = tokio::time::timeout(Duration::from_secs(10), other).await else {
            self.waiting.lock().unwrap().remove(&conn);
            return say(
                &mut io,
                b"HTTP/1.1 503 No submitter\r\nContent-Length: 0\r\n\r\n",
            )
            .await;
        };
        say(&mut io, OK).await?;
        splice(io, other).await;
        Ok(())
    }
}
