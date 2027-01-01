//! What a real agent has in front of Docker's socket: a proxy that only reads. `listen=<address> socket=<path>`

use anyhow::Result;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, UnixStream};

use crate::Args;
use crate::wire::{read_head, splice};

pub async fn run(args: &Args) -> Result<()> {
    let listener = TcpListener::bind(args.need("listen")?).await?;
    let socket = args.need("socket")?.to_string();
    loop {
        let (mut tcp, _) = listener.accept().await?;
        let socket = socket.clone();
        tokio::spawn(async move {
            let head = read_head(&mut tcp).await?;
            if !head.starts_with("GET ") {
                let no = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
                return Ok(tcp.write_all(no).await?);
            }
            let mut docker = UnixStream::connect(socket).await?;
            docker.write_all(head.as_bytes()).await?;
            splice(Box::new(tcp), Box::new(docker)).await;
            anyhow::Ok(())
        });
    }
}
