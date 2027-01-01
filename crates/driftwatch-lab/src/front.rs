//! Cuts the streams of jobs, which it finds by their `Upgrade` header. It is between nginx and the real Driftwatch.
//!
//! `listen=<address> to=<host:port>`. `cut=<ms>` breaks streams at random times, on average this often: all of them at once,
//! or with `one=1` each with a chance of one in four. Control streams are cut too, but not with `data=1`, and only data
//! streams are counted.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

use crate::Args;
use crate::wire::{Stream, read_head, splice};

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    let _ = getrandom::fill(&mut b);
    b
}

pub async fn run(args: &Args) -> Result<()> {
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
    let listener = TcpListener::bind(args.need("listen")?).await?;
    let to: Arc<str> = args.need("to")?.into();
    let only_data = args.get("data").is_some();
    loop {
        let (tcp, _) = listener.accept().await?;
        tcp.set_nodelay(true)?;
        let (to, cut, cuts) = (Arc::clone(&to), cut.subscribe(), Arc::clone(&cuts));
        tokio::spawn(async move { pass(tcp, &to, cut, &cuts, only_data).await });
    }
}

async fn pass(
    mut io: TcpStream,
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
