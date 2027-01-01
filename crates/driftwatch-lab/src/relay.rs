//! Stands in for Driftwatch: pairs an agent's data stream with one from the submitter and copies bytes. It can cut them.
//!
//! `tls=` is for the agent and `plain=` for the submitter. `cut=<ms>` breaks data streams at random times, on average this
//! often: all of them at once, or with `one=1` each with a chance of one in four.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_rustls::TlsAcceptor;

use crate::Args;
use crate::wire::{Stream, read_head, splice};

struct Relay {
    submitters: Mutex<HashMap<String, mpsc::Sender<String>>>,
    waiting: Mutex<HashMap<String, oneshot::Sender<Stream>>>,
    cut: broadcast::Sender<bool>,
    cuts: AtomicU64,
    next: AtomicU64,
}

const OK: &[u8] =
    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: driftwatch-job/1\r\n\r\n";

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    let _ = getrandom::fill(&mut b);
    b
}

pub async fn run(args: &Args) -> Result<()> {
    let relay = Arc::new(Relay {
        submitters: Mutex::default(),
        waiting: Mutex::default(),
        cut: broadcast::channel(1).0,
        cuts: AtomicU64::new(0),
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

    if let Some(ms) = args.get("cut").map(str::parse::<u64>).transpose()? {
        let (relay, one) = (Arc::clone(&relay), args.get("one").is_some());
        tokio::spawn(async move {
            loop {
                let part = u64::from(u16::from_ne_bytes(random()));
                tokio::time::sleep(Duration::from_millis(ms / 2 + part * ms / 65536)).await;
                let _ = relay.cut.send(one);
            }
        });
    }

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
            ["api", "v1", "agent", "jobs", job, "data", conn] => {
                self.agent(io, job, conn.into()).await
            }
            // The prototype's agent, to compare with.
            ["agent", job] => {
                let conn = self.next.fetch_add(1, Ordering::Relaxed);
                self.agent(io, job, conn.to_string()).await
            }
            ["cut"] => {
                let body = format!("{} streams were cut\n", self.cuts.load(Ordering::Relaxed));
                let length = body.len();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n{body}"
                );
                say(&mut io, answer.as_bytes()).await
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
        let mut cut = self.cut.subscribe();
        let Ok(Some(other)) = tokio::time::timeout(Duration::from_secs(10), other).await else {
            self.waiting.lock().unwrap().remove(&conn);
            return say(
                &mut io,
                b"HTTP/1.1 503 No submitter\r\nContent-Length: 0\r\n\r\n",
            )
            .await;
        };
        say(&mut io, OK).await?;
        let hit = async {
            // All of them, or this one in one case of four.
            while let Ok(true) = cut.recv().await {
                if random::<1>()[0] < 64 {
                    break;
                }
            }
            self.cuts.fetch_add(1, Ordering::Relaxed);
        };
        tokio::select! { () = splice(io, other) => {}, () = hit => {} }
        Ok(())
    }
}
