//! The agent's NFS ports. The worker's kernel repeats a call forever, so each of them always answers: with the job's
//! files, with an error, or by holding the connection until it is known which of the two is right.

use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, Interest};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::{JobId, PortRange};

/// For each direction of a stream. NFS reads and writes have up to 1 MiB.
const BUFFER: usize = 256 << 10;

/// Between two attempts to get a stream to the submitter.
const RETRY: Duration = Duration::from_secs(1);

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

/// A byte stream to the submitter's file server.
pub type Stream = Box<dyn Io>;

/// Where a job's streams come from. The ports don't know.
pub trait Streams: Send + Sync {
    /// One new stream. Ready only once the submitter is at its other end.
    fn open(&self) -> Pin<Box<dyn Future<Output = Result<Stream>> + Send + '_>>;
}

/// A job that has a port.
pub struct Live {
    job: JobId,
    streams: RwLock<Arc<dyn Streams>>,
    answered: AtomicU64,
}

impl Live {
    pub fn new(job: JobId, streams: Arc<dyn Streams>) -> Arc<Self> {
        Arc::new(Self {
            job,
            streams: RwLock::new(streams),
            answered: AtomicU64::new(0),
        })
    }

    /// Where new streams come from. Those that are open stay.
    pub fn use_streams(&self, streams: Arc<dyn Streams>) {
        *self.streams.write().unwrap() = streams;
    }

    /// Bytes that the submitter has sent to the kernel. While writes are on their way, this grows with each answer.
    pub fn answered(&self) -> u64 {
        self.answered.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
enum Port {
    /// The agent has just started and doesn't know yet.
    Hold,
    Live(Arc<Live>),
    Dead,
}

/// All ports of the agent. They start on hold.
pub struct Ports {
    range: PortRange,
    ports: Vec<watch::Sender<Port>>,
}

impl Ports {
    pub fn new(range: PortRange) -> Self {
        Self {
            range,
            ports: range.iter().map(|_| watch::channel(Port::Hold).0).collect(),
        }
    }

    /// Listens on every port, or on none if one of them can't be had.
    pub async fn listen(&self, address: Ipv4Addr) -> Result<()> {
        let mut listeners = Vec::with_capacity(self.ports.len());
        for port in self.range.iter() {
            let listener = TcpListener::bind((address, port))
                .await
                .with_context(|| format!("listen on {address}:{port}"))?;
            listeners.push(listener);
        }
        self.accept_on(listeners);
        Ok(())
    }

    pub(super) fn accept_on(&self, listeners: Vec<TcpListener>) {
        for (listener, port) in listeners.into_iter().zip(&self.ports) {
            tokio::spawn(accept(listener, port.subscribe()));
        }
    }

    fn get(&self, port: u16) -> Option<&watch::Sender<Port>> {
        let n = port.checked_sub(self.range.first)?;
        self.ports.get(usize::from(n))
    }

    /// Gives a port to a job. `false` if another job has it.
    pub fn live(&self, port: u16, live: &Arc<Live>) -> bool {
        self.get(port).is_some_and(|p| {
            p.send_if_modified(|now| {
                let free = !matches!(now, Port::Live(_));
                if free {
                    *now = Port::Live(Arc::clone(live));
                }
                free
            })
        })
    }

    /// From now on, the kernel gets an error for everything it still wants from this job.
    pub fn dead(&self, port: u16, job: &JobId) {
        if let Some(p) = self.get(port) {
            p.send_if_modified(|now| {
                let its = matches!(now, Port::Live(live) if live.job == *job);
                if its {
                    *now = Port::Dead;
                }
                its
            });
        }
    }

    /// The control server has said which jobs exist: nobody will claim the ports that are still on hold.
    pub fn release(&self) {
        for p in &self.ports {
            p.send_if_modified(|now| {
                let held = matches!(now, Port::Hold);
                if held {
                    *now = Port::Dead;
                }
                held
            });
        }
    }
}

async fn accept(listener: TcpListener, state: watch::Receiver<Port>) {
    loop {
        match listener.accept().await {
            Ok((tcp, _)) => {
                tokio::spawn(connection(tcp, state.clone()));
            }
            Err(e) => {
                tracing::warn!("accept on an NFS port failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

/// One connection from the kernel. It isn't read until there is somewhere to send its calls: they wait in the kernel's
/// own buffers.
async fn connection(mut tcp: TcpStream, mut state: watch::Receiver<Port>) {
    let _ = tcp.set_nodelay(true);
    loop {
        let now = state.borrow_and_update().clone();
        match now {
            Port::Hold => tokio::select! {
                changed = state.changed() => if changed.is_err() { return },
                () = closed(&tcp) => return,
            },
            Port::Dead => {
                // Until the kernel has had enough, or the port belongs to a new job.
                tokio::select! {
                    _ = answer_with_errors(&mut tcp) => {}
                    _ = state.changed() => {}
                }
                return;
            }
            Port::Live(live) => {
                let streams = Arc::clone(&live.streams.read().unwrap());
                let stream = tokio::select! {
                    stream = streams.open() => stream,
                    _ = state.changed() => continue,
                    () = closed(&tcp) => return,
                };
                match stream {
                    Ok(stream) => {
                        tokio::select! {
                            () = splice(tcp, stream, &live.answered) => {}
                            _ = state.changed() => {}
                        }
                        // Closes the kernel's connection, once. It connects again and repeats its calls.
                        return;
                    }
                    Err(e) => {
                        tracing::debug!("no stream for job {}: {e:#}", live.job);
                        tokio::select! {
                            () = tokio::time::sleep(RETRY) => {}
                            _ = state.changed() => {}
                            () = closed(&tcp) => return,
                        }
                    }
                }
            }
        }
    }
}

/// Resolves when the kernel has given up the connection, without reading from it.
async fn closed(tcp: &TcpStream) {
    loop {
        match tcp.ready(Interest::READABLE).await {
            Ok(ready) if !ready.is_read_closed() => {}
            _ => return,
        }
        // Calls that wait to be read keep it ready.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// One direction of a stream, until either end of it closes.
pub async fn copy(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    count: Option<&AtomicU64>,
) {
    let mut buf = vec![0; BUFFER];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        if to.write_all(&buf[..n]).await.is_err() || to.flush().await.is_err() {
            return;
        }
        if let Some(count) = count {
            count.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
}

/// Copies both ways until either side closes. There is no half-closed state: a reverse proxy in between has none.
async fn splice(tcp: TcpStream, stream: Stream, answered: &AtomicU64) {
    let (from_kernel, to_kernel) = tcp.into_split();
    let (from_submitter, to_submitter) = tokio::io::split(stream);
    tokio::select! {
        () = copy(from_kernel, to_submitter, None) => {}
        () = copy(from_submitter, to_kernel, Some(answered)) => {}
    }
}

/// Answers each call with SYSTEM_ERR, which the kernel turns into an I/O error. That only takes the call's id.
async fn answer_with_errors(tcp: &mut TcpStream) -> std::io::Result<()> {
    let (reader, mut writer) = tcp.split();
    let mut reader = BufReader::new(reader);
    loop {
        let mut id = None;
        // A call is one or more fragments, each with its length. The highest bit marks the last one.
        loop {
            let marker = reader.read_u32().await?;
            let mut len = u64::from(marker & 0x7fff_ffff);
            if id.is_none() && len >= 4 {
                id = Some(reader.read_u32().await?);
                len -= 4;
            }
            tokio::io::copy(&mut (&mut reader).take(len), &mut tokio::io::sink()).await?;
            if marker >> 31 == 1 {
                break;
            }
        }
        let Some(id) = id else { continue };
        // Length, id, REPLY, MSG_ACCEPTED, no verifier (flavour and length), SYSTEM_ERR (RFC 5531).
        let mut reply = Vec::with_capacity(28);
        for word in [0x8000_0018, id, 1, 0, 0, 0, 5] {
            reply.extend_from_slice(&u32::to_be_bytes(word));
        }
        writer.write_all(&reply).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    use tokio::io::DuplexStream;
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    const SHORT: Duration = Duration::from_millis(200);
    const LONG: Duration = Duration::from_secs(10);

    /// Hands out streams whose other end the test has. While `away`, there is none.
    struct Fake {
        ends: mpsc::UnboundedSender<DuplexStream>,
        away: watch::Receiver<bool>,
    }

    impl Streams for Fake {
        fn open(&self) -> Pin<Box<dyn Future<Output = Result<Stream>> + Send + '_>> {
            Box::pin(async {
                if *self.away.borrow() {
                    bail!("the submitter is away");
                }
                let (ours, theirs) = tokio::io::duplex(1 << 16);
                self.ends.send(theirs)?;
                Ok(Box::new(ours) as Stream)
            })
        }
    }

    struct Job {
        live: Arc<Live>,
        ends: mpsc::UnboundedReceiver<DuplexStream>,
        away: watch::Sender<bool>,
    }

    fn id(c: char) -> JobId {
        JobId::try_from(c.to_string().repeat(32)).unwrap()
    }

    fn job(c: char) -> Job {
        let (tx, ends) = mpsc::unbounded_channel();
        let (away, is_away) = watch::channel(false);
        let streams = Arc::new(Fake {
            ends: tx,
            away: is_away,
        });
        Job {
            live: Live::new(id(c), streams),
            ends,
            away,
        }
    }

    /// The ports of a range that isn't really bound, with the addresses they have instead.
    async fn ports(count: u16) -> (Ports, Vec<std::net::SocketAddr>) {
        let ports = Ports::new(PortRange { first: 100, count });
        let mut listeners = vec![];
        for _ in 0..count {
            listeners.push(TcpListener::bind("127.0.0.1:0").await.unwrap());
        }
        let addresses = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
        ports.accept_on(listeners);
        (ports, addresses)
    }

    /// A call in two fragments.
    fn call(id: u32) -> Vec<u8> {
        let mut call = vec![0, 0, 0, 8];
        call.extend(id.to_be_bytes());
        call.extend([1, 2, 3, 4, 0x80, 0, 0, 3, 5, 6, 7]);
        call
    }

    async fn error(tcp: &mut TcpStream) -> [u8; 28] {
        let mut reply = [0; 28];
        timeout(LONG, tcp.read_exact(&mut reply))
            .await
            .expect("no answer")
            .unwrap();
        reply
    }

    async fn is_silent(tcp: &mut TcpStream) -> bool {
        timeout(SHORT, tcp.read_u8()).await.is_err()
    }

    #[tokio::test]
    async fn a_dead_port_answers_each_call_with_an_error() {
        let (ports, at) = ports(1).await;
        ports.release();
        let mut tcp = TcpStream::connect(at[0]).await.unwrap();
        for id in [7u32, 0xffff_fff0] {
            tcp.write_all(&call(id)).await.unwrap();
            let mut expected = vec![0x80, 0, 0, 24];
            expected.extend(id.to_be_bytes());
            expected.extend([0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5]);
            assert_eq!(error(&mut tcp).await.as_slice(), expected);
        }
    }

    #[tokio::test]
    async fn after_a_start_connections_are_held_until_the_jobs_are_known() {
        let (ports, at) = ports(2).await;
        let mut first = TcpStream::connect(at[0]).await.unwrap();
        let mut second = TcpStream::connect(at[1]).await.unwrap();
        first.write_all(&call(1)).await.unwrap();
        second.write_all(&call(2)).await.unwrap();
        assert!(is_silent(&mut first).await && is_silent(&mut second).await);

        let mut job = job('a');
        assert!(ports.live(100, &job.live));
        ports.release();
        // The job's port passes on what was sent before. The other one is dead.
        let mut end = timeout(LONG, job.ends.recv()).await.unwrap().unwrap();
        let mut got = vec![0; call(1).len()];
        end.read_exact(&mut got).await.unwrap();
        assert_eq!(got, call(1));
        end.write_all(b"answer").await.unwrap();
        let mut answer = [0; 6];
        first.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"answer");
        assert_eq!(job.live.answered(), 6);
        assert_eq!(error(&mut second).await[4..8], 2u32.to_be_bytes());
    }

    #[tokio::test]
    async fn a_broken_stream_closes_the_connection_once() {
        let (ports, at) = ports(1).await;
        let mut job = job('a');
        assert!(ports.live(100, &job.live));
        let mut tcp = TcpStream::connect(at[0]).await.unwrap();
        drop(timeout(LONG, job.ends.recv()).await.unwrap());
        assert!(timeout(LONG, tcp.read_u8()).await.unwrap().is_err());

        // The submitter stays away: the next connection is held, and gets the next stream there is.
        job.away.send_replace(true);
        let mut tcp = TcpStream::connect(at[0]).await.unwrap();
        tcp.write_all(&call(3)).await.unwrap();
        assert!(is_silent(&mut tcp).await);
        job.away.send_replace(false);
        let mut end = timeout(LONG, job.ends.recv()).await.unwrap().unwrap();
        let mut got = vec![0; call(3).len()];
        end.read_exact(&mut got).await.unwrap();
        assert_eq!(got, call(3));
    }

    #[tokio::test]
    async fn a_port_that_goes_dead_lets_go_of_its_connections() {
        let (ports, at) = ports(1).await;
        let mut first = job('a');
        assert!(ports.live(100, &first.live));
        let mut open = TcpStream::connect(at[0]).await.unwrap();
        let _end = timeout(LONG, first.ends.recv()).await.unwrap().unwrap();
        first.away.send_replace(true);
        let mut waiting = TcpStream::connect(at[0]).await.unwrap();
        waiting.write_all(&call(4)).await.unwrap();
        assert!(is_silent(&mut waiting).await);

        // Only its own job can end it, and nobody else gets it before that.
        let second = job('b');
        assert!(!ports.live(100, &second.live));
        ports.dead(100, &id('b'));
        assert!(is_silent(&mut waiting).await);

        ports.dead(100, &id('a'));
        assert!(timeout(LONG, open.read_u8()).await.unwrap().is_err());
        assert_eq!(error(&mut waiting).await[4..8], 4u32.to_be_bytes());
        assert!(ports.live(100, &second.live));
        // What is left of the old job's connections isn't passed on to the new one.
        assert!(timeout(LONG, waiting.read_u8()).await.unwrap().is_err());
    }

    #[tokio::test]
    async fn connections_that_the_kernel_gave_up_are_dropped() {
        let (ports, at) = ports(1).await;
        let job = job('a');
        job.away.send_replace(true);
        assert!(ports.live(100, &job.live));
        let mut tcp = TcpStream::connect(at[0]).await.unwrap();
        tcp.write_all(&call(5)).await.unwrap();
        tcp.shutdown().await.unwrap();
        // The agent closes its side too, although it never read the call.
        assert!(timeout(LONG, tcp.read_u8()).await.unwrap().is_err());
    }
}
