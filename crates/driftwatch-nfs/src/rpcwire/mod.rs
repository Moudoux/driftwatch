use std::sync::Arc;

use call::{DecodedCall, RpcCall, RpcCallOutcome};
use messages::RpcRecordReader;
use nfs3_types::nfs3 as nfs;
use nfs3_types::rpc::{accept_stat_data, auth_flavor, auth_stat, auth_unix};
use nfs3_types::xdr_codec::{Decoder, Error, Pack, Unpack};
use tokio::io::AsyncRead;
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, mpsc, watch};
use tracing::{debug, trace};

use crate::answers::{Next, Running, Waiting};
use crate::context::RPCContext;
use crate::vfs::NfsFileSystem;
use crate::{mount_handlers, nfs_handlers};

pub(crate) mod call;
pub(crate) mod messages;

/// A call that was received: who sent it is checked, and whether it is a repeat is known.
enum Received {
    Answered(RpcCallOutcome),
    Repeated(Waiting),
    New {
        message: RpcCall,
        args: Decoder,
        running: Option<Running>,
    },
}

fn receive<T>(context: &RPCContext<T>, mut args: Decoder) -> anyhow::Result<Received>
where
    T: NfsFileSystem,
{
    let message = match RpcCall::unpack(&mut args)? {
        DecodedCall::Call(message) => message,
        DecodedCall::Rejected(reply) => return Ok(Received::Answered(reply)),
    };
    let xid = message.xid();
    let call = message.body();

    let auth = if call.cred.flavor == auth_flavor::AUTH_UNIX {
        match unpack_exact::<auth_unix>(Decoder::copying(call.cred.body.clone().into_bytes())) {
            Ok(auth) => Some(auth),
            Err(err) => {
                debug!("Invalid AUTH_SYS credential for XID {xid}: {err}");
                return message
                    .into_auth_error(auth_stat::AUTH_BADCRED)
                    .map(Received::Answered);
            }
        }
    } else {
        None
    };
    if !context.vfs.authorize(auth.as_ref()) {
        debug!("refusing a call from uid {:?}", auth.map(|auth| auth.uid));
        return message
            .into_auth_error(auth_stat::AUTH_TOOWEAK)
            .map(Received::Answered);
    }

    let next = if call.prog == nfs::PROGRAM {
        let args = args.clone().into_remaining();
        context.answers.begin(xid, call.proc, &args)
    } else {
        Next::Run(None)
    };
    Ok(match next {
        Next::Run(running) => Received::New {
            message,
            args,
            running,
        },
        Next::Wait(waiting) => {
            debug!("call {xid} is repeated while it runs");
            Received::Repeated(waiting)
        }
        Next::Answer(answer) => {
            debug!("call {xid} is repeated");
            Received::Answered(RpcCallOutcome::Stored(answer))
        }
    })
}

async fn run<T>(
    context: RPCContext<T>,
    message: RpcCall,
    args: Decoder,
) -> anyhow::Result<RpcCallOutcome>
where
    T: NfsFileSystem,
{
    match message.body().prog {
        nfs3_types::mount::PROGRAM => mount_handlers::handle_mount(context, message, args).await,
        nfs::PROGRAM => nfs_handlers::handle_nfs(context, message, args).await,
        prog => {
            trace!("no program {prog}");
            message.into_error_reply(accept_stat_data::PROG_UNAVAIL)
        }
    }
}

/// Handles the RPC message and returns a result. The handler is an async function
pub(crate) async fn handle<I, O, T>(
    context: RPCContext<T>,
    message: RpcCall,
    args: Decoder,
    handler: impl AsyncFnOnce(RPCContext<T>, u32, I) -> O,
) -> anyhow::Result<RpcCallOutcome>
where
    I: Unpack,
    O: Pack + Send + 'static,
    T: NfsFileSystem,
{
    let args = match unpack_exact::<I>(args) {
        Ok(args) => args,
        Err(err) => {
            debug!("Failed to unpack message: {err}");
            return message.into_error_reply(accept_stat_data::GARBAGE_ARGS);
        }
    };

    let result = handler(context, message.xid(), args).await;
    message.into_success_reply(&result)
}

/// Decodes a value that must span the rest of `input`.
///
/// Consumes `input`, so only decoded values that share its buffer keep it in
/// memory afterwards.
pub(crate) fn unpack_exact<T: Unpack>(mut input: Decoder) -> Result<T, Error> {
    let value = T::unpack(&mut input)?;
    if !input.is_empty() {
        return Err(Error::TrailingBytes(input.remaining()));
    }
    Ok(value)
}

/// A call that runs, for [`Server::finish`](crate::server::Server::finish).
struct Counted(Arc<watch::Sender<usize>>);

impl Counted {
    fn new(running: &Arc<watch::Sender<usize>>) -> Self {
        running.send_modify(|n| *n += 1);
        Self(Arc::clone(running))
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// Reads of one stream that wait, see [`read_waits`](crate::vfs::NfsReadFileSystem::read_waits). Each is only a few hundred bytes,
/// and the kernel has to have some end to it.
const MAX_WAITING: usize = 4096;

/// Reads RPC records and dispatches each complete call in its own task.
pub(crate) async fn read_and_dispatch_loop<R, T>(
    mut record_reader: RpcRecordReader<R>,
    context: RPCContext<T>,
    replies: mpsc::Sender<anyhow::Result<RpcCallOutcome>>,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    T: NfsFileSystem + 'static,
{
    let waiting = Arc::new(Semaphore::new(MAX_WAITING));
    // Read before reserving so the next framing error can still be
    // surfaced even when all reply slots are in use.
    while let Some(message) = record_reader.read_record().await? {
        // Reserve before spawning so a client can't accumulate unbounded
        // handler tasks: running calls and queued replies share the same slots.
        let permit = replies.clone().reserve_owned().await?;
        // Calls are looked up in the order they came, before any of them runs.
        let (message, args, running) = match receive(&context, message) {
            Ok(Received::Answered(reply)) => {
                permit.send(Ok(reply));
                continue;
            }
            Ok(Received::Repeated(waiting)) => {
                tokio::spawn(async move {
                    permit.send(waiting.answer().await.map(RpcCallOutcome::Stored));
                });
                continue;
            }
            Ok(Received::New {
                message,
                args,
                running,
            }) => (message, args, running),
            Err(err) => {
                permit.send(Err(err));
                continue;
            }
        };
        let context = context.clone();
        if nfs_handlers::is_waiting_read(&context, &message, &args) {
            // It changes nothing, so it needs no thread that runs it to its end, and nobody has to wait for it.
            drop(permit);
            let place = Arc::clone(&waiting).acquire_owned().await?;
            let replies = replies.clone();
            tokio::spawn(async move {
                let _place = place;
                tokio::select! {
                    reply = run(context, message, args) => {
                        let _ = replies.send(reply).await;
                    }
                    // Nobody is there for the answer.
                    () = replies.closed() => {}
                }
            });
            continue;
        }
        let runtime = Handle::current();
        // On the blocking pool, where a call also runs to its end if the stream or the runtime goes away.
        let counted = Counted::new(&context.running);
        let call = tokio::task::spawn_blocking(move || {
            let _counted = counted;
            let reply = runtime.block_on(run(context, message, args))?;
            Ok(match (running, reply) {
                (Some(running), RpcCallOutcome::Reply(reply)) => {
                    RpcCallOutcome::Stored(running.finish(reply))
                }
                (_, reply) => reply,
            })
        });
        tokio::spawn(async move {
            // A call that panicked ends the connection, and the kernel repeats it on the next.
            permit.send(call.await.unwrap_or_else(|err| Err(err.into())));
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use nfs3_types::rpc::auth_unix;
    use nfs3_types::xdr_codec::{Decoder, Error};

    use super::unpack_exact;

    #[test]
    fn unpack_exact_rejects_trailing_bytes() {
        let mut bytes = nfs3_types::rpc::opaque_auth::auth_unix(&auth_unix::default())
            .unwrap()
            .body
            .as_ref()
            .to_vec();
        bytes.extend_from_slice(&[0; 4]);

        let result = unpack_exact::<auth_unix>(Decoder::copying(bytes));
        assert!(matches!(result, Err(Error::TrailingBytes(4))));
    }
}
