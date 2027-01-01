//! The reverse proxy in front of the real Driftwatch: it takes TLS off, and can cut the streams of jobs, which it finds by
//! their `Upgrade` header.
//!
//! `tls=<listen> to=<host:port> cert= key=`. `cut=<ms>` breaks streams at random times, on average this often: all of them
//! at once, or with `one=1` each with a chance of one in four. Control streams are cut too, but not with `data=1`, and only
//! data streams are counted.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_rustls::TlsAcceptor;

use crate::Args;
use crate::wire::{Stream, read_head, splice};

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    let _ = getrandom::fill(&mut b);
    b
}

pub async fn run(args: &Args) -> Result<()> {
    let chain = CertificateDer::pem_file_iter(args.need("cert")?)?.collect::<Result<_, _>>()?;
    let key = PrivateKeyDer::from_pem_file(args.need("key")?)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let cut = broadcast::channel(1).0;
    let cuts = Arc::new(AtomicU64::new(0));
    if let Some(ms) = args.get("cut").map(str::parse::<u64>).transpose()? {
        let (cut, one, cuts) = (cut.clone(), args.get("one").is_some(), Arc::clone(&cuts));
        tokio::spawn(async move {
            loop {
                let part = u64::from(u16::from_ne_bytes(random()));
                tokio::time::sleep(Duration::from_millis(ms / 2 + part * ms / 65536)).await;
                let _ = cut.send(one);
                // For `docker logs`: the last line counts.
                println!("{} streams were cut", cuts.load(Ordering::Relaxed));
            }
        });
    }
    let listener = TcpListener::bind(args.need("tls")?).await?;
    let to: Arc<str> = args.need("to")?.into();
    let only_data = args.get("data").is_some();
    loop {
        let (tcp, _) = listener.accept().await?;
        tcp.set_nodelay(true)?;
        let (acceptor, to, cut, cuts) = (
            acceptor.clone(),
            Arc::clone(&to),
            cut.subscribe(),
            Arc::clone(&cuts),
        );
        tokio::spawn(
            async move { pass(acceptor.accept(tcp).await?, &to, cut, &cuts, only_data).await },
        );
    }
}

async fn pass(
    mut io: impl crate::wire::Io + 'static,
    to: &str,
    mut cut: broadcast::Receiver<bool>,
    cuts: &AtomicU64,
    only_data: bool,
) -> Result<()> {
    let head = read_head(&mut io).await?;
    let mut server = TcpStream::connect(to).await?;
    server.set_nodelay(true)?;
    server.write_all(head.as_bytes()).await?;
    let (client, server): (Stream, Stream) = (Box::new(io), Box::new(server));
    let is_data = head.lines().next().is_some_and(|l| l.contains("/data/"));
    let is_stream = head.to_lowercase().contains("\r\nupgrade: driftwatch-job/");
    if !is_stream || (only_data && !is_data) {
        splice(client, server).await;
        return Ok(());
    }
    let hit = async {
        loop {
            match cut.recv().await {
                // All of them, or this one in one case of four.
                Ok(one) if !one || random::<1>()[0] < 64 => break,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                // Nothing cuts.
                Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            }
        }
        cuts.fetch_add(u64::from(is_data), Ordering::Relaxed);
    };
    tokio::select! { () = splice(client, server) => {}, () = hit => {} }
    Ok(())
}
