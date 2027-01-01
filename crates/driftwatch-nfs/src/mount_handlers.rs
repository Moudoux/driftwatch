use nfs3_types::mount::{
    MOUNT_PROGRAM, VERSION, dirpath, exports, fhandle3, mountres3, mountres3_ok, mountstat3,
};
use nfs3_types::rpc::{accept_stat_data, auth_flavor};
use nfs3_types::xdr_codec::{BoundedVec, Decoder, List, Void};
use tracing::debug;

use crate::context::RPCContext;
use crate::rpcwire::call::{RpcCall, RpcCallOutcome};
use crate::rpcwire::handle;
use crate::vfs::NfsFileSystem;

pub(crate) async fn handle_mount<T>(
    context: RPCContext<T>,
    message: RpcCall,
    args: Decoder,
) -> anyhow::Result<RpcCallOutcome>
where
    T: NfsFileSystem,
{
    use MOUNT_PROGRAM::*;

    let call = message.body();

    if call.vers != VERSION {
        debug!("Invalid Mount Version number {} != {VERSION}", call.vers);
        return message.into_error_reply(accept_stat_data::PROG_MISMATCH {
            low: VERSION,
            high: VERSION,
        });
    }

    let Ok(proc) = MOUNT_PROGRAM::try_from(call.proc) else {
        debug!("invalid Mount Program number {}", call.proc);
        return message.into_error_reply(accept_stat_data::PROC_UNAVAIL);
    };

    debug!("{proc}({})", message.xid());
    match proc {
        MOUNTPROC3_NULL => handle(context, message, args, mountproc3_null).await,
        MOUNTPROC3_MNT => handle(context, message, args, mountproc3_mnt).await,
        MOUNTPROC3_UMNT => handle(context, message, args, mountproc3_umnt).await,
        MOUNTPROC3_UMNTALL => handle(context, message, args, mountproc3_umnt_all).await,
        MOUNTPROC3_EXPORT => handle(context, message, args, mountproc3_export).await,
        MOUNTPROC3_DUMP => {
            debug!("Unimplemented message {proc}");
            message.into_error_reply(accept_stat_data::PROC_UNAVAIL)
        }
    }
}

async fn mountproc3_null<T>(_: RPCContext<T>, _: u32, _: Void) -> Void
where
    T: NfsFileSystem,
{
    Void
}

/// The path is a secret of the job, so it isn't logged.
async fn mountproc3_mnt<T>(
    context: RPCContext<T>,
    xid: u32,
    path: dirpath<'_>,
) -> mountres3<'static>
where
    T: NfsFileSystem,
{
    let Some(root) = context.vfs.mount(&path.0) else {
        debug!("{xid} --> no such export");
        return mountres3::Err(mountstat3::MNT3ERR_NOENT);
    };
    mountres3::Ok(mountres3_ok {
        fhandle: fhandle3(context.file_handle_converter.fh_to_nfs(&root).data),
        auth_flavors: BoundedVec::from_array([
            auth_flavor::AUTH_NULL as u32,
            auth_flavor::AUTH_UNIX as u32,
        ]),
    })
}

/// Names no export: whoever may mount one knows its path.
async fn mountproc3_export<T>(_: RPCContext<T>, _: u32, _: Void) -> exports<'static, 'static>
where
    T: NfsFileSystem,
{
    List::default()
}

async fn mountproc3_umnt<T>(_: RPCContext<T>, _: u32, _: dirpath<'_>) -> Void
where
    T: NfsFileSystem,
{
    Void
}

async fn mountproc3_umnt_all<T>(_: RPCContext<T>, _: u32, _: Void) -> Void
where
    T: NfsFileSystem,
{
    Void
}
