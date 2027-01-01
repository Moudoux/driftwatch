//! Requests that become raw byte streams, written by hand: this stands in for both Driftwatch and its library.

use anyhow::{Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub type Stream = Box<dyn Io>;

/// The submitter's request to the relay. Without TLS: the agent's side has it.
pub async fn upgrade(server: &str, path: &str) -> Result<TcpStream> {
    let mut tcp = TcpStream::connect(server).await?;
    tcp.set_nodelay(true)?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: lab\r\nConnection: Upgrade\r\nUpgrade: driftwatch-job/1\r\n\r\n"
    );
    tcp.write_all(request.as_bytes()).await?;
    let head = read_head(&mut tcp).await?;
    if !head.starts_with("HTTP/1.1 101") {
        bail!("refused: {}", head.lines().next().unwrap_or_default());
    }
    Ok(tcp)
}

/// Reads up to the empty line, byte by byte, so that nothing after it is lost.
pub async fn read_head(io: &mut (impl AsyncRead + Unpin)) -> Result<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            bail!("head too long");
        }
        head.push(io.read_u8().await?);
    }
    Ok(String::from_utf8(head)?)
}

/// Copies both ways until either side closes. Not half-closed: nginx can't do that.
pub async fn splice(a: Stream, b: Stream) {
    const BUFFER: usize = 256 << 10;
    async fn one(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin) {
        let mut buf = vec![0; BUFFER];
        while let Ok(n @ 1..) = from.read(&mut buf).await {
            if to.write_all(&buf[..n]).await.is_err() || to.flush().await.is_err() {
                break;
            }
        }
    }
    let ((ar, aw), (br, bw)) = (tokio::io::split(a), tokio::io::split(b));
    tokio::select! { () = one(ar, bw) => {}, () = one(br, aw) => {} }
}
