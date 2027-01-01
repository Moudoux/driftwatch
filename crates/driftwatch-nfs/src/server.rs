use std::num::NonZeroUsize;
use std::sync::Arc;

use derive_where::derive_where;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tracing::debug;

use crate::answers::Answers;
use crate::context::RPCContext;
use crate::rpcwire::call::RpcCallOutcome;
use crate::rpcwire::messages::RpcRecordReader;
use crate::rpcwire::read_and_dispatch_loop;
use crate::vfs::handle::FileHandleConverter;
use crate::vfs::{MAX_IO, NfsFileSystem};

/// Running calls and answers that wait to be written, for each stream.
const REPLY_QUEUE_CAPACITY: usize = 16;

/// A full WRITE with its headers, whose handle and credential are at most 64 and 400 bytes.
const MAX_RECORD: usize = MAX_IO as usize + 4096;

/// A file system, served over any number of byte streams.
#[derive_where(Clone)]
pub struct Server<T: NfsFileSystem + 'static>(RPCContext<T>);

impl<T: NfsFileSystem + 'static> Server<T> {
    /// Keeps the last `kept_answers` answers of calls that change something, across all streams:
    /// [`KEPT_ANSWERS`](crate::KEPT_ANSWERS). With 0, a repeated call simply runs again. That gives false errors and lets
    /// old data replace new, and is only for tests that have to show it.
    pub fn new(vfs: Arc<T>, kept_answers: usize) -> Self {
        Self(RPCContext {
            vfs,
            answers: Arc::new(Answers::new(kept_answers)),
            file_handle_converter: FileHandleConverter::new(),
            running: Arc::new(watch::Sender::new(0)),
        })
    }

    /// Waits until no call runs any more. Only useful once every stream has ended, since they bring new ones.
    pub async fn finish(&self) {
        let mut running = self.0.running.subscribe();
        // The sender is right here.
        let _ = running.wait_for(|n| *n == 0).await;
    }

    /// Serves one stream until it ends. A call that was received runs to its end, also if the stream breaks or this
    /// future is dropped.
    pub async fn serve<IO>(&self, stream: IO) -> anyhow::Result<()>
    where
        IO: AsyncRead + AsyncWrite,
    {
        let (reader, mut writer) = tokio::io::split(stream);
        let reader = std::pin::pin!(reader);
        let reader = RpcRecordReader::new(reader, NonZeroUsize::new(MAX_RECORD));
        let (replies, mut pending_replies) = mpsc::channel(REPLY_QUEUE_CAPACITY);

        // Race whole loops: a reply cannot cancel a partial read, but a framing
        // error can cancel a blocked write and close the connection.
        tokio::select! {
            result = read_and_dispatch_loop(reader, self.0.clone(), replies) => result,
            result = async {
                while let Some(reply) = pending_replies.recv().await {
                    match reply? {
                        // Vectored, so a shared READ payload is not copied.
                        RpcCallOutcome::Reply(mut reply) => writer.write_all_buf(&mut reply).await?,
                        RpcCallOutcome::Stored(mut reply) => writer.write_all_buf(&mut reply).await?,
                    }
                    writer.flush().await?;
                }
                Ok(())
            } => result,
        }
        .inspect_err(|e| debug!("stream closed: {e}"))
    }
}
