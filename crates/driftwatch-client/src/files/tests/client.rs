use std::collections::HashMap;

use bytes::{Buf, Bytes};
use driftwatch_nfs::nfs3_types::mount::{self, MOUNT_PROGRAM, dirpath, mountres3, mountstat3};
use driftwatch_nfs::nfs3_types::nfs3::*;
use driftwatch_nfs::nfs3_types::rpc::{
    RPC_VERSION_2, accept_stat_data, auth_unix, call_body, msg_body, opaque_auth, reply_body,
    rpc_msg,
};
use driftwatch_nfs::nfs3_types::xdr_codec::{Decoder, Encoder, Opaque, Pack, Unpack, Void};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

use super::{FileServer, SHIFT, my_uid};
use crate::files::table::random;

pub type Res<T> = Result<T, nfsstat3>;

/// A call as bytes, which can be sent again.
#[derive(Clone)]
pub struct Call {
    pub xid: u32,
    pub bytes: Bytes,
}

/// What came back, without its id: the answer to a repeat has to be the same.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Success(Bytes),
    Refused(String),
}

impl Answer {
    pub fn read<T: Unpack>(self) -> T {
        let Self::Success(bytes) = self else {
            panic!("the call was refused: {self:?}");
        };
        let mut input = Decoder::copying(bytes);
        let value = T::unpack(&mut input).unwrap();
        assert!(input.is_empty());
        value
    }
}

/// One connection of the worker's kernel.
pub struct Nfs {
    stream: DuplexStream,
    xid: u32,
    /// Who calls. `None` sends no user.
    pub uid: Option<u32>,
}

fn result<T, E>(result: Nfs3Result<T, E>) -> Res<T> {
    match result {
        Nfs3Result::Ok(value) => Ok(value),
        Nfs3Result::Err((status, _)) => Err(status),
    }
}

pub fn entry<'a>(dir: &nfs_fh3, name: &'a str) -> diropargs3<'a> {
    diropargs3 {
        dir: dir.clone(),
        name: filename3(Opaque::borrowed(name.as_bytes())),
    }
}

pub fn mode(mode: u32) -> sattr3 {
    sattr3 {
        mode: set_mode3::Some(mode),
        ..sattr3::default()
    }
}

pub fn size(size: u64) -> sattr3 {
    sattr3 {
        size: set_size3::Some(size),
        ..sattr3::default()
    }
}

impl Nfs {
    pub fn connect(server: &FileServer) -> Self {
        let (stream, other) = tokio::io::duplex(64 << 10);
        let server = server.clone();
        tokio::spawn(async move { server.stream(other).await });
        Self {
            stream,
            xid: random() as u32,
            uid: Some(SHIFT + my_uid()),
        }
    }

    pub fn prepare(&mut self, program: u32, procedure: u32, args: &impl Pack) -> Call {
        self.xid = self.xid.wrapping_add(1);
        let cred = self.uid.map_or_else(opaque_auth::default, |uid| {
            let auth = auth_unix::new(0, b"worker", uid, uid, Vec::new()).unwrap();
            opaque_auth::auth_unix(&auth).unwrap()
        });
        let call = rpc_msg {
            xid: self.xid,
            body: msg_body::CALL(call_body {
                rpcvers: RPC_VERSION_2,
                prog: program,
                vers: 3,
                proc: procedure,
                cred,
                verf: opaque_auth::default(),
            }),
        };
        let mut out = Encoder::new(0);
        call.pack(&mut out).unwrap();
        args.pack(&mut out).unwrap();
        let mut record = out.finish_record().unwrap();
        Call {
            xid: self.xid,
            bytes: record.copy_to_bytes(record.remaining()),
        }
    }

    pub fn nfs(&mut self, procedure: NFS_PROGRAM, args: &impl Pack) -> Call {
        self.prepare(PROGRAM, procedure as u32, args)
    }

    pub async fn send(&mut self, call: &Call) {
        self.stream.write_all(&call.bytes).await.unwrap();
    }

    /// Everything but the last byte, so the server can't run it yet.
    pub async fn send_start(&mut self, call: &Call) {
        let most = &call.bytes[..call.bytes.len() - 1];
        self.stream.write_all(most).await.unwrap();
    }

    pub async fn send_end(&mut self, call: &Call) {
        let last = &call.bytes[call.bytes.len() - 1..];
        self.stream.write_all(last).await.unwrap();
    }

    /// The next answer, which has to be for `call`.
    pub async fn answer(&mut self, call: &Call) -> Answer {
        let (xid, answer) = self.any().await;
        assert_eq!(xid, call.xid);
        answer
    }

    /// The next answers by the ids of their calls, in whatever order they come.
    pub async fn answers(&mut self, count: usize) -> HashMap<u32, Answer> {
        let mut answers = HashMap::new();
        for _ in 0..count {
            let (xid, answer) = self.any().await;
            assert!(answers.insert(xid, answer).is_none(), "two answers");
        }
        answers
    }

    async fn any(&mut self) -> (u32, Answer) {
        let marker = self.stream.read_u32().await.unwrap();
        assert!(marker & 1 << 31 != 0, "more than one fragment");
        let mut record = vec![0; (marker & !(1 << 31)) as usize];
        self.stream.read_exact(&mut record).await.unwrap();
        let mut input = Decoder::copying(record);
        let message = rpc_msg::unpack(&mut input).unwrap();
        let answer = match message.body {
            msg_body::REPLY(reply_body::MSG_ACCEPTED(reply)) => match reply.reply_data {
                accept_stat_data::SUCCESS => Answer::Success(input.into_remaining()),
                other => Answer::Refused(format!("{other:?}")),
            },
            msg_body::REPLY(reply_body::MSG_DENIED(why)) => Answer::Refused(format!("{why:?}")),
            msg_body::CALL(_) => panic!("the server calls"),
        };
        (message.xid, answer)
    }

    /// Waits for the first byte of an answer, where none may come.
    pub async fn any_answer(&mut self) -> u8 {
        self.stream.read_u8().await.unwrap()
    }

    pub async fn run(&mut self, call: &Call) -> Answer {
        self.send(call).await;
        self.answer(call).await
    }

    async fn call<T: Unpack>(&mut self, procedure: NFS_PROGRAM, args: &impl Pack) -> T {
        let call = self.nfs(procedure, args);
        self.run(&call).await.read()
    }

    /// Whether the server serves this caller at all.
    pub async fn is_served(&mut self) -> bool {
        let call = self.nfs(NFS_PROGRAM::NFSPROC3_NULL, &Void);
        matches!(self.run(&call).await, Answer::Success(_))
    }

    pub async fn mount(&mut self, path: &str) -> Result<nfs_fh3, mountstat3> {
        let path = dirpath::from_slice(path.as_bytes()).unwrap();
        let call = self.prepare(mount::PROGRAM, MOUNT_PROGRAM::MOUNTPROC3_MNT as u32, &path);
        match self.run(&call).await.read::<mountres3>() {
            mountres3::Ok(root) => Ok(nfs_fh3 {
                data: root.fhandle.0.into_owned(),
            }),
            mountres3::Err(status) => Err(status),
        }
    }

    pub async fn exports(&mut self) -> usize {
        let call = self.prepare(
            mount::PROGRAM,
            MOUNT_PROGRAM::MOUNTPROC3_EXPORT as u32,
            &Void,
        );
        self.run(&call).await.read::<mount::exports>().0.len()
    }

    pub async fn getattr(&mut self, object: &nfs_fh3) -> Res<fattr3> {
        let args = GETATTR3args {
            object: object.clone(),
        };
        let res: GETATTR3res = self.call(NFS_PROGRAM::NFSPROC3_GETATTR, &args).await;
        Ok(result(res)?.obj_attributes)
    }

    pub async fn setattr(&mut self, object: &nfs_fh3, new_attributes: sattr3) -> Res<()> {
        let args = SETATTR3args {
            object: object.clone(),
            new_attributes,
            guard: sattrguard3::None,
        };
        let res: SETATTR3res = self.call(NFS_PROGRAM::NFSPROC3_SETATTR, &args).await;
        result(res).map(drop)
    }

    pub async fn lookup(&mut self, dir: &nfs_fh3, name: &str) -> Res<nfs_fh3> {
        let args = LOOKUP3args {
            what: entry(dir, name),
        };
        let res: LOOKUP3res = self.call(NFS_PROGRAM::NFSPROC3_LOOKUP, &args).await;
        Ok(result(res)?.object)
    }

    pub async fn access(&mut self, object: &nfs_fh3) -> Res<u32> {
        let args = ACCESS3args {
            object: object.clone(),
            access: 0x3f,
        };
        let res: ACCESS3res = self.call(NFS_PROGRAM::NFSPROC3_ACCESS, &args).await;
        Ok(result(res)?.access)
    }

    pub async fn readlink(&mut self, symlink: &nfs_fh3) -> Res<String> {
        let args = READLINK3args {
            symlink: symlink.clone(),
        };
        let res: READLINK3res = self.call(NFS_PROGRAM::NFSPROC3_READLINK, &args).await;
        Ok(String::from_utf8(result(res)?.data.0.to_vec()).unwrap())
    }

    pub async fn read_at(&mut self, file: &nfs_fh3, offset: u64, count: u32) -> Res<(Bytes, bool)> {
        let args = READ3args {
            file: file.clone(),
            offset,
            count,
        };
        let res: READ3res = self.call(NFS_PROGRAM::NFSPROC3_READ, &args).await;
        let read = result(res)?;
        assert_eq!(read.data.len(), read.count as usize);
        Ok((read.data.into_bytes(), read.eof))
    }

    pub async fn read(&mut self, file: &nfs_fh3) -> Res<String> {
        let (data, eof) = self.read_at(file, 0, 1 << 20).await?;
        assert!(eof);
        Ok(String::from_utf8(data.to_vec()).unwrap())
    }

    pub fn write_call(&mut self, file: &nfs_fh3, offset: u64, data: &[u8]) -> Call {
        let args = WRITE3args {
            file: file.clone(),
            offset,
            count: data.len() as u32,
            stable: stable_how::UNSTABLE,
            data: Opaque::borrowed(data),
        };
        self.nfs(NFS_PROGRAM::NFSPROC3_WRITE, &args)
    }

    pub async fn write(&mut self, file: &nfs_fh3, offset: u64, data: &[u8]) -> Res<()> {
        let call = self.write_call(file, offset, data);
        let res: WRITE3res = self.run(&call).await.read();
        assert!(matches!(&res, Nfs3Result::Err(_)) || data.len() <= 1 << 20);
        result(res).map(drop)
    }

    pub async fn create_how(&mut self, dir: &nfs_fh3, name: &str, how: createhow3) -> Res<nfs_fh3> {
        let args = CREATE3args {
            where_: entry(dir, name),
            how,
        };
        let res: CREATE3res = self.call(NFS_PROGRAM::NFSPROC3_CREATE, &args).await;
        Ok(result(res)?.obj.unwrap())
    }

    pub async fn create(&mut self, dir: &nfs_fh3, name: &str, bits: u32) -> Res<nfs_fh3> {
        let how = createhow3::GUARDED(mode(bits));
        self.create_how(dir, name, how).await
    }

    pub async fn mkdir(&mut self, dir: &nfs_fh3, name: &str) -> Res<nfs_fh3> {
        let args = MKDIR3args {
            where_: entry(dir, name),
            attributes: mode(0o755),
        };
        let res: MKDIR3res = self.call(NFS_PROGRAM::NFSPROC3_MKDIR, &args).await;
        Ok(result(res)?.obj.unwrap())
    }

    pub async fn symlink(&mut self, dir: &nfs_fh3, name: &str, target: &str) -> Res<nfs_fh3> {
        let args = SYMLINK3args {
            where_: entry(dir, name),
            symlink: symlinkdata3 {
                symlink_attributes: sattr3::default(),
                symlink_data: nfspath3(Opaque::borrowed(target.as_bytes())),
            },
        };
        let res: SYMLINK3res = self.call(NFS_PROGRAM::NFSPROC3_SYMLINK, &args).await;
        Ok(result(res)?.obj.unwrap())
    }

    pub async fn remove(&mut self, dir: &nfs_fh3, name: &str) -> Res<()> {
        let args = REMOVE3args {
            object: entry(dir, name),
        };
        let res: REMOVE3res = self.call(NFS_PROGRAM::NFSPROC3_REMOVE, &args).await;
        result(res).map(drop)
    }

    pub async fn rmdir(&mut self, dir: &nfs_fh3, name: &str) -> Res<()> {
        let args = RMDIR3args {
            object: entry(dir, name),
        };
        let res: RMDIR3res = self.call(NFS_PROGRAM::NFSPROC3_RMDIR, &args).await;
        result(res).map(drop)
    }

    pub async fn rename(&mut self, from: (&nfs_fh3, &str), to: (&nfs_fh3, &str)) -> Res<()> {
        let args = RENAME3args {
            from: entry(from.0, from.1),
            to: entry(to.0, to.1),
        };
        let res: RENAME3res = self.call(NFS_PROGRAM::NFSPROC3_RENAME, &args).await;
        result(res).map(drop)
    }

    pub async fn link(&mut self, file: &nfs_fh3, dir: &nfs_fh3, name: &str) -> Res<()> {
        let args = LINK3args {
            file: file.clone(),
            link: entry(dir, name),
        };
        let res: LINK3res = self.call(NFS_PROGRAM::NFSPROC3_LINK, &args).await;
        result(res).map(drop)
    }

    pub async fn mkfifo(&mut self, dir: &nfs_fh3, name: &str) -> Res<()> {
        let args = MKNOD3args {
            where_: entry(dir, name),
            what: mknoddata3::NF3FIFO(mode(0o644)),
        };
        let res: MKNOD3res = self.call(NFS_PROGRAM::NFSPROC3_MKNOD, &args).await;
        result(res).map(drop)
    }

    pub async fn fsinfo(&mut self, fsroot: &nfs_fh3) -> Res<FSINFO3resok> {
        let args = FSINFO3args {
            fsroot: fsroot.clone(),
        };
        let res: FSINFO3res = self.call(NFS_PROGRAM::NFSPROC3_FSINFO, &args).await;
        result(res)
    }

    pub async fn fsstat(&mut self, fsroot: &nfs_fh3) -> Res<FSSTAT3resok> {
        let args = FSSTAT3args {
            fsroot: fsroot.clone(),
        };
        let res: FSSTAT3res = self.call(NFS_PROGRAM::NFSPROC3_FSSTAT, &args).await;
        result(res)
    }

    /// Lists a folder with handles, in parts of `count` bytes.
    pub async fn list(&mut self, dir: &nfs_fh3, count: u32) -> Res<Vec<entryplus3<'static>>> {
        let mut entries: Vec<entryplus3> = Vec::new();
        let mut args = READDIRPLUS3args {
            dir: dir.clone(),
            cookie: 0,
            cookieverf: cookieverf3::default(),
            dircount: count,
            maxcount: count,
        };
        loop {
            let res: READDIRPLUS3res = self.call(NFS_PROGRAM::NFSPROC3_READDIRPLUS, &args).await;
            let part = result(res)?;
            entries.extend(part.reply.entries.into_inner());
            if part.reply.eof {
                return Ok(entries);
            }
            args.cookie = entries.last().unwrap().cookie;
            args.cookieverf = part.cookieverf;
        }
    }

    /// Lists names only.
    pub async fn names(&mut self, dir: &nfs_fh3, count: u32) -> Res<Vec<String>> {
        let mut names = Vec::new();
        let mut args = READDIR3args {
            dir: dir.clone(),
            cookie: 0,
            cookieverf: cookieverf3::default(),
            count,
        };
        loop {
            let res: READDIR3res = self.call(NFS_PROGRAM::NFSPROC3_READDIR, &args).await;
            let part = result(res)?;
            for entry in part.reply.entries.into_inner() {
                args.cookie = entry.cookie;
                names.push(String::from_utf8(entry.name.0.to_vec()).unwrap());
            }
            if part.reply.eof {
                return Ok(names);
            }
            args.cookieverf = part.cookieverf;
        }
    }
}

pub fn handle(bytes: &[u8]) -> nfs_fh3 {
    use driftwatch_nfs::nfs3_types::xdr_codec::BoundedOpaque;
    nfs_fh3 {
        data: BoundedOpaque::from_slice(bytes).unwrap().into_owned(),
    }
}
