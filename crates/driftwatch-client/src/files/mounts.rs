//! The mounts of a job as one NFS file system: each call goes to the folder on a disk or in memory that its handle belongs to.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use driftwatch_nfs::nfs3_types::nfs3::{
    ACCESS3_DELETE, ACCESS3_EXECUTE, ACCESS3_EXTEND, ACCESS3_LOOKUP, ACCESS3_MODIFY, ACCESS3_READ,
    createverf3, fattr3, filename3, ftype3, nfspath3, nfsstat3, sattr3, set_gid3, set_mode3,
    set_size3, set_uid3, specdata3, stable_how,
};
use driftwatch_nfs::nfs3_types::rpc::auth_unix;
use driftwatch_nfs::vfs::adapters::ReadDirPlusToReadDir;
use driftwatch_nfs::vfs::{
    DirEntryPlus, FileHandle, FileHandleBytes, NextResult, NfsFileSystem, NfsReadFileSystem,
    ReadDirIterator, ReadDirPlusIterator, Space,
};

use super::common::{Common, Res, SILLY, check_name};
use super::folder::{self, Disks};
use super::memory::{Content, Data, ENTRY, Memory, Node, Tree};
use super::source::{Readers, Source};
use super::table::{self, random};
use super::{Limits, Opened, Worker};

/// The bits of a mode for one user.
const READ: u32 = 4;
const WRITE: u32 = 2;
const EXECUTE: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Handle {
    Disk(table::Handle),
    Memory(InMemory),
}

/// Something in a folder in memory: which mount of the job it was reached through, its number there, and its secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct InMemory {
    mount: u16,
    id: u64,
    secret: u64,
}

/// The two kinds have different lengths.
const IN_MEMORY: usize = 18;

impl FileHandle for Handle {
    fn len(&self) -> usize {
        match self {
            Self::Disk(handle) => handle.len(),
            Self::Memory(_) => IN_MEMORY,
        }
    }

    fn as_bytes(&self) -> FileHandleBytes<'_> {
        let handle = match self {
            Self::Disk(handle) => return handle.as_bytes(),
            Self::Memory(handle) => handle,
        };
        let mut bytes = [0; IN_MEMORY];
        bytes[..2].copy_from_slice(&handle.mount.to_le_bytes());
        bytes[2..10].copy_from_slice(&handle.id.to_le_bytes());
        bytes[10..].copy_from_slice(&handle.secret.to_le_bytes());
        FileHandleBytes::from_bytes(&bytes).expect("18 bytes fit in a handle")
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != IN_MEMORY {
            return table::Handle::from_bytes(bytes).map(Self::Disk);
        }
        Some(Self::Memory(InMemory {
            mount: u16::from_le_bytes(bytes[..2].try_into().ok()?),
            id: u64::from_le_bytes(bytes[2..10].try_into().ok()?),
            secret: u64::from_le_bytes(bytes[10..].try_into().ok()?),
        }))
    }
}

/// A folder in memory as one mount of this job. The same one can be there twice, or in another job.
struct Mounted {
    memory: Memory,
    read_only: bool,
    fsid: u64,
}

pub(super) struct Mounts {
    pub common: Arc<Common>,
    pub disks: Disks,
    memories: Vec<Mounted>,
    roots: Vec<Handle>,
    readers: Readers,
    /// `.nfs…` files in memory that the job's kernel made.
    silly: Mutex<HashSet<(u16, u64)>>,
}

impl Mounts {
    pub fn new(files: Vec<Opened>, worker: &Worker, limits: Limits) -> io::Result<Self> {
        let common = Arc::new(Common::new(worker)?);
        let (mut folders, mut memories, mut order) = (Vec::new(), Vec::new(), Vec::new());
        for files in files {
            match files {
                Opened::Disk(folder) => {
                    order.push((true, folders.len()));
                    folders.push(folder);
                }
                Opened::Memory { memory, read_only } => {
                    order.push((false, memories.len()));
                    memories.push(Mounted {
                        memory,
                        read_only,
                        fsid: random(),
                    });
                }
            }
        }
        let disks = Disks::new(folders, Arc::clone(&common), limits);
        let roots = order.into_iter().map(|(is_disk, n)| {
            if is_disk {
                return Handle::Disk(disks.root(n));
            }
            let secret = memories[n].memory.read_tree().nodes[&Tree::ROOT].secret;
            Handle::Memory(InMemory {
                mount: u16::try_from(n).expect("a job has at most 32 mounts"),
                id: Tree::ROOT,
                secret,
            })
        });
        Ok(Self {
            roots: roots.collect(),
            common,
            disks,
            memories,
            readers: Readers::new(limits.read_function),
            silly: Mutex::default(),
        })
    }

    /// Only folders on a disk have something to sync.
    pub fn sync(&self) -> io::Result<()> {
        self.disks.sync()
    }

    pub fn clean_up(&self) {
        self.disks.clean_up();
        let silly = std::mem::take(&mut *self.silly());
        for (mount, id) in silly {
            self.mounted(mount).memory.write_tree().remove_silly(id);
        }
    }

    fn silly(&self) -> std::sync::MutexGuard<'_, HashSet<(u16, u64)>> {
        self.silly.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn mounted(&self, mount: u16) -> &Mounted {
        &self.memories[usize::from(mount)]
    }

    /// The function behind a file, if it has one.
    fn source(&self, handle: Handle) -> Option<Arc<Source>> {
        let Handle::Memory(at) = handle else {
            return None;
        };
        match &at
            .node(&self.memory(at).ok()?.memory.read_tree())
            .ok()?
            .content
        {
            Content::Source(source) => Some(Arc::clone(source)),
            _ => None,
        }
    }

    /// A handle comes from outside, so its mount may not exist.
    fn memory(&self, at: InMemory) -> Res<&Mounted> {
        let mounted = self.memories.get(usize::from(at.mount));
        mounted.ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn attributes(&self, mounted: &Mounted, id: u64, node: &Node) -> fattr3 {
        let (uid, gid) = self.common.job();
        fattr3 {
            type_: node.kind(),
            mode: node.mode,
            nlink: node.links(),
            uid,
            gid,
            size: node.size(),
            used: node.used(),
            rdev: specdata3::default(),
            fsid: mounted.fsid,
            fileid: id,
            atime: node.accessed,
            mtime: node.modified,
            ctime: node.changed,
        }
    }

    fn checked_new_owner(&self, new: &sattr3) -> Res<()> {
        let job = self.common.job();
        // As on a disk: to anyone else, the submitter couldn't either.
        if matches!(new.uid, set_uid3::Some(uid) if uid != job.0)
            || matches!(new.gid, set_gid3::Some(gid) if gid != job.1)
        {
            return Err(nfsstat3::NFS3ERR_PERM);
        }
        Ok(())
    }

    /// Adds something to a folder that the job may write to, with its first attributes. It isn't left there without them.
    fn make(
        &self,
        dir: InMemory,
        name: &[u8],
        content: Content,
        mode: u32,
        new: &sattr3,
    ) -> Res<(Handle, fattr3)> {
        self.checked_new_owner(new)?;
        let mounted = self.memory(dir)?;
        let mut tree = mounted.memory.write_tree();
        dir.may(&tree, WRITE | EXECUTE)?;
        let id = tree.add(dir.id, name, content)?;
        let new = sattr3 {
            mode: match new.mode {
                set_mode3::None => set_mode3::Some(mode),
                mode => mode,
            },
            ..new.clone()
        };
        if let Err(err) = tree.set_attributes(id, &new) {
            let is_folder = tree.get(id)?.kind() == ftype3::NF3DIR;
            tree.remove(dir.id, name, is_folder)?;
            return Err(err);
        }
        let node = tree.get(id)?;
        let handle = Handle::Memory(dir.to(id, node));
        Ok((handle, self.attributes(mounted, id, node)))
    }

    fn create_in_memory(
        &self,
        dir: InMemory,
        name: &[u8],
        new: &sattr3,
        guarded: bool,
    ) -> Res<(Handle, fattr3)> {
        loop {
            let file = Content::File(Data::default());
            match self.make(dir, name, file, 0o600, new) {
                Err(nfsstat3::NFS3ERR_EXIST) if !guarded => {}
                made => return made,
            }
            // It is there already, and only its size changes.
            let mounted = self.memory(dir)?;
            let mut tree = mounted.memory.write_tree();
            let id = match tree.look_up(dir.id, name) {
                // Not any more.
                Err(nfsstat3::NFS3ERR_NOENT) => continue,
                id => id?,
            };
            if tree.get(id)?.kind() != ftype3::NF3REG {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
            if !matches!(new.size, set_size3::None) {
                let size = new.size;
                let only = sattr3 {
                    size,
                    ..sattr3::default()
                };
                tree.set_attributes(id, &only)?;
            }
            let node = tree.get(id)?;
            let handle = Handle::Memory(dir.to(id, node));
            return Ok((handle, self.attributes(mounted, id, node)));
        }
    }

    fn create_once_in_memory(
        &self,
        dir: InMemory,
        name: &[u8],
        verifier: createverf3,
    ) -> Res<Handle> {
        let mut tree = self.memory(dir)?.memory.write_tree();
        dir.may(&tree, WRITE | EXECUTE)?;
        let id = match tree.add(dir.id, name, Content::File(Data::default())) {
            Ok(id) => {
                let node = tree.nodes.get_mut(&id).expect("just added");
                (node.mode, node.verifier) = (0o600, Some(verifier));
                id
            }
            Err(nfsstat3::NFS3ERR_EXIST) => tree.look_up(dir.id, name)?,
            Err(err) => return Err(err),
        };
        let node = tree.get(id)?;
        if node.verifier != Some(verifier) {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        Ok(Handle::Memory(dir.to(id, node)))
    }

    fn remove(&self, dir: Handle, name: &[u8], is_rmdir: bool) -> Res<()> {
        let dir = match dir {
            Handle::Disk(dir) => return self.disks.remove(dir, name, is_rmdir),
            Handle::Memory(dir) => dir,
        };
        let mut tree = self.memory(dir)?.memory.write_tree();
        dir.may(&tree, WRITE | EXECUTE)?;
        tree.remove(dir.id, name, is_rmdir)
    }

    fn rename_in_memory(&self, from: (InMemory, &[u8]), to: (InMemory, &[u8])) -> Res<()> {
        let mut tree = self.memory(from.0)?.memory.write_tree();
        from.0.may(&tree, WRITE | EXECUTE)?;
        to.0.may(&tree, WRITE | EXECUTE)?;
        let id = tree.rename((from.0.id, from.1), (to.0.id, to.1))?;
        drop(tree);
        let mut silly = self.silly();
        if !to.1.starts_with(SILLY) {
            silly.remove(&(to.0.mount, id));
        } else if !from.1.starts_with(SILLY) {
            silly.insert((to.0.mount, id));
        }
        Ok(())
    }

    fn list(&self, dir: Handle, cookie: u64, with_handles: bool) -> Res<Listing<'_>> {
        match dir {
            Handle::Disk(dir) => self
                .disks
                .list(dir, cookie, with_handles)
                .map(Listing::Disk),
            Handle::Memory(dir) => {
                dir.may(&self.memory(dir)?.memory.read_tree(), READ)?;
                Ok(Listing::Memory(InMemoryListing {
                    mounts: self,
                    dir,
                    last: cookie,
                    entries: VecDeque::new(),
                }))
            }
        }
    }
}

impl InMemory {
    /// What this stands for, if it is still there.
    fn node(self, tree: &Tree) -> Res<&Node> {
        let node = tree.get(self.id)?;
        if node.secret == self.secret {
            Ok(node)
        } else {
            Err(nfsstat3::NFS3ERR_STALE)
        }
    }

    /// Something else in the same mount.
    fn to(self, id: u64, node: &Node) -> Self {
        Self {
            id,
            secret: node.secret,
            ..self
        }
    }

    /// What the operating system decides for a folder on a disk.
    fn may(self, tree: &Tree, bits: u32) -> Res<()> {
        let node = self.node(tree)?;
        if node.kind() != ftype3::NF3DIR {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        if node.allows(bits) {
            Ok(())
        } else {
            Err(nfsstat3::NFS3ERR_ACCES)
        }
    }
}

pub(super) enum Listing<'a> {
    Disk(folder::Listing<'a>),
    Memory(InMemoryListing<'a>),
}

/// `.` is at 1, `..` at 2, and everything else at its number.
pub(super) struct InMemoryListing<'a> {
    mounts: &'a Mounts,
    dir: InMemory,
    last: u64,
    entries: VecDeque<DirEntryPlus<Handle>>,
}

impl InMemoryListing<'_> {
    fn next_entry(&mut self) -> Res<Option<DirEntryPlus<Handle>>> {
        if self.entries.is_empty() {
            self.fill()?;
        }
        Ok(self
            .entries
            .pop_front()
            .inspect(|entry| self.last = entry.cookie))
    }

    /// Takes the next ones, and doesn't hold the folder for all of a long list.
    fn fill(&mut self) -> Res<()> {
        let mounted = self.mounts.memory(self.dir)?;
        let tree = mounted.memory.read_tree();
        let dir = self.dir.node(&tree)?;
        let entry = |name: &[u8], cookie, id, node: &Node| DirEntryPlus {
            fileid: id,
            name: filename3::from(name.to_vec()),
            cookie,
            name_attributes: Some(self.mounts.attributes(mounted, id, node)),
            name_handle: Some(Handle::Memory(self.dir.to(id, node))),
        };
        let mut entries = VecDeque::new();
        if self.last < 1 {
            entries.push_back(entry(b".", 1, self.dir.id, dir));
        }
        if self.last < 2 {
            let id = if self.dir.id == Tree::ROOT {
                Tree::ROOT
            } else {
                dir.parent
            };
            entries.push_back(entry(b"..", 2, id, tree.get(id)?));
        }
        for (id, name) in tree.after(self.dir.id, self.last.max(2))?.take(128) {
            entries.push_back(entry(name, id, id, tree.get(id)?));
        }
        self.entries = entries;
        Ok(())
    }
}

impl ReadDirPlusIterator<Handle> for Listing<'_> {
    async fn next(&mut self) -> NextResult<DirEntryPlus<Handle>> {
        let next = match self {
            Self::Disk(listing) => listing.next_entry().map(|entry| {
                entry.map(|entry| DirEntryPlus {
                    fileid: entry.fileid,
                    name: entry.name,
                    cookie: entry.cookie,
                    name_attributes: entry.name_attributes,
                    name_handle: entry.name_handle.map(Handle::Disk),
                })
            }),
            Self::Memory(listing) => listing.next_entry(),
        };
        match next {
            Ok(Some(entry)) => NextResult::Ok(entry),
            Ok(None) => NextResult::Eof,
            Err(err) => NextResult::Err(err),
        }
    }
}

/// The server runs each call on a thread that may block, so these do. Only reads that wait for a function of the app don't.
impl NfsReadFileSystem for Mounts {
    type Handle = Handle;

    fn mount(&self, path: &[u8]) -> Option<Handle> {
        let n = self.common.mount(path, self.roots.len())?;
        Some(self.roots[n])
    }

    fn authorize(&self, auth: Option<&auth_unix>) -> bool {
        self.common.may_call(auth)
    }

    async fn lookup(&self, dir: &Handle, name: &filename3<'_>) -> Res<Handle> {
        let dir = match *dir {
            Handle::Disk(dir) => return self.disks.lookup(dir, &name.0).map(Handle::Disk),
            Handle::Memory(dir) => dir,
        };
        let tree = self.memory(dir)?.memory.read_tree();
        dir.may(&tree, EXECUTE)?;
        let id = match &*name.0 {
            b"." => dir.id,
            // Of the root, that is the root itself.
            b".." if dir.id == Tree::ROOT => dir.id,
            b".." => tree.get(dir.id)?.parent,
            name => {
                check_name(name)?;
                tree.look_up(dir.id, name)?
            }
        };
        Ok(Handle::Memory(dir.to(id, tree.get(id)?)))
    }

    async fn getattr(&self, handle: &Handle) -> Res<fattr3> {
        match *handle {
            Handle::Disk(handle) => self.disks.get_attributes(handle),
            Handle::Memory(at) => {
                let mounted = self.memory(at)?;
                let tree = mounted.memory.read_tree();
                Ok(self.attributes(mounted, at.id, at.node(&tree)?))
            }
        }
    }

    async fn read(&self, handle: &Handle, offset: u64, count: u32) -> Res<(Bytes, bool)> {
        if let Some(source) = self.source(*handle) {
            return self.readers.read(&source, offset, count).await;
        }
        let at = match *handle {
            Handle::Disk(handle) => return self.disks.read_data(handle, offset, count),
            Handle::Memory(at) => at,
        };
        let tree = self.memory(at)?.memory.read_tree();
        let node = at.node(&tree)?;
        let (size, data) = (node.size(), node.data()?);
        let length = size.saturating_sub(offset).min(count.into());
        let mut buf = vec![0; length as usize];
        data.read(offset, &mut buf);
        Ok((buf.into(), offset.saturating_add(length) >= size))
    }

    fn read_waits(&self, handle: &Handle) -> bool {
        self.source(*handle).is_some()
    }

    async fn readdir(&self, dir: &Handle, cookie: u64) -> Res<impl ReadDirIterator> {
        self.list(*dir, cookie, false)
            .map(ReadDirPlusToReadDir::new)
    }

    async fn readdirplus(
        &self,
        dir: &Handle,
        cookie: u64,
    ) -> Res<impl ReadDirPlusIterator<Handle>> {
        self.list(*dir, cookie, true)
    }

    async fn access(&self, handle: &Handle, wanted: u32) -> Res<u32> {
        let at = match *handle {
            Handle::Disk(handle) => return self.disks.access(handle, wanted),
            Handle::Memory(at) => at,
        };
        let mounted = self.memory(at)?;
        let tree = mounted.memory.read_tree();
        let node = at.node(&tree)?;
        let writable = !mounted.read_only && !matches!(node.content, Content::Source(_));
        let mut granted = 0;
        for (bits, may) in [
            (ACCESS3_READ, node.allows(READ)),
            (ACCESS3_LOOKUP | ACCESS3_EXECUTE, node.allows(EXECUTE)),
            (
                ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_DELETE,
                writable && node.allows(WRITE),
            ),
        ] {
            if may {
                granted |= bits;
            }
        }
        Ok(granted & wanted)
    }

    async fn space(&self, handle: &Handle) -> Res<Space> {
        let at = match *handle {
            Handle::Disk(handle) => return self.disks.space(handle),
            Handle::Memory(at) => at,
        };
        let tree = self.memory(at)?.memory.read_tree();
        at.node(&tree)?;
        let free = tree.limit - tree.used;
        Ok(Space {
            total_bytes: tree.limit,
            free_bytes: free,
            available_bytes: free,
            total_files: tree.limit / ENTRY,
            free_files: free / ENTRY,
            available_files: free / ENTRY,
        })
    }

    async fn readlink(&self, handle: &Handle) -> Res<nfspath3<'_>> {
        let target = match *handle {
            Handle::Disk(handle) => self.disks.readlink(handle)?,
            Handle::Memory(at) => match &at.node(&self.memory(at)?.memory.read_tree())?.content {
                Content::Link(target) => target.to_vec(),
                _ => return Err(nfsstat3::NFS3ERR_INVAL),
            },
        };
        Ok(nfspath3::from(target))
    }
}

impl NfsFileSystem for Mounts {
    fn check_writable(&self, handle: &Handle) -> Res<()> {
        match *handle {
            Handle::Disk(handle) => self.disks.check_writable(handle),
            Handle::Memory(at) if self.memory(at)?.read_only => Err(nfsstat3::NFS3ERR_ROFS),
            Handle::Memory(_) => Ok(()),
        }
    }

    async fn setattr(&self, handle: &Handle, new: sattr3) -> Res<fattr3> {
        self.common.reached("setattr");
        let at = match *handle {
            Handle::Disk(handle) => return self.disks.set_attributes(handle, &new),
            Handle::Memory(at) => at,
        };
        self.checked_new_owner(&new)?;
        let mounted = self.memory(at)?;
        let mut tree = mounted.memory.write_tree();
        at.node(&tree)?;
        tree.set_attributes(at.id, &new)?;
        Ok(self.attributes(mounted, at.id, tree.get(at.id)?))
    }

    async fn write(
        &self,
        handle: &Handle,
        offset: u64,
        data: Bytes,
        _: stable_how,
    ) -> Res<(fattr3, stable_how)> {
        let attributes = match *handle {
            Handle::Disk(handle) => self.disks.write_data(handle, offset, &data)?,
            Handle::Memory(at) => {
                self.common.reached("write");
                let mounted = self.memory(at)?;
                let mut tree = mounted.memory.write_tree();
                at.node(&tree)?;
                tree.write(at.id, offset, &data)?;
                self.attributes(mounted, at.id, tree.get(at.id)?)
            }
        };
        // As safe as a local write. It goes to the disk at the end of the job, and this spares a COMMIT for each file.
        Ok((attributes, stable_how::FILE_SYNC))
    }

    async fn create(
        &self,
        dir: &Handle,
        name: &filename3<'_>,
        new: sattr3,
        guarded: bool,
    ) -> Res<(Handle, fattr3)> {
        self.common.reached("create");
        match *dir {
            Handle::Disk(dir) => {
                let (handle, attributes) = self.disks.create(dir, &name.0, &new, guarded)?;
                Ok((Handle::Disk(handle), attributes))
            }
            Handle::Memory(dir) => self.create_in_memory(dir, &name.0, &new, guarded),
        }
    }

    async fn create_exclusive(
        &self,
        dir: &Handle,
        name: &filename3<'_>,
        verifier: createverf3,
    ) -> Res<Handle> {
        self.common.reached("create");
        match *dir {
            Handle::Disk(dir) => {
                let handle = self.disks.create_exclusive(dir, &name.0, verifier)?;
                Ok(Handle::Disk(handle))
            }
            Handle::Memory(dir) => self.create_once_in_memory(dir, &name.0, verifier),
        }
    }

    async fn mkdir(
        &self,
        dir: &Handle,
        name: &filename3<'_>,
        new: sattr3,
    ) -> Res<(Handle, fattr3)> {
        self.common.reached("mkdir");
        match *dir {
            Handle::Disk(dir) => {
                let (handle, attributes) = self.disks.mkdir(dir, &name.0, &new)?;
                Ok((Handle::Disk(handle), attributes))
            }
            Handle::Memory(dir) => {
                let folder = Content::Folder(super::memory::Folder::default());
                self.make(dir, &name.0, folder, 0o700, &new)
            }
        }
    }

    async fn remove(&self, dir: &Handle, name: &filename3<'_>) -> Res<()> {
        self.common.reached("remove");
        self.remove(*dir, &name.0, false)
    }

    async fn rmdir(&self, dir: &Handle, name: &filename3<'_>) -> Res<()> {
        self.common.reached("rmdir");
        self.remove(*dir, &name.0, true)
    }

    async fn rename<'a>(
        &self,
        from: &Handle,
        from_name: &filename3<'a>,
        to: &Handle,
        to_name: &filename3<'a>,
    ) -> Res<()> {
        self.common.reached("rename");
        match (*from, *to) {
            (Handle::Disk(from), Handle::Disk(to)) => {
                self.disks.rename((from, &from_name.0), (to, &to_name.0))
            }
            (Handle::Memory(from), Handle::Memory(to)) if from.mount == to.mount => {
                self.rename_in_memory((from, &from_name.0), (to, &to_name.0))
            }
            _ => Err(nfsstat3::NFS3ERR_XDEV),
        }
    }

    async fn symlink<'a>(
        &self,
        dir: &Handle,
        name: &filename3<'a>,
        target: &nfspath3<'a>,
        _: &sattr3,
    ) -> Res<(Handle, fattr3)> {
        self.common.reached("symlink");
        match *dir {
            Handle::Disk(dir) => {
                let (handle, attributes) = self.disks.symlink(dir, &name.0, &target.0)?;
                Ok((Handle::Disk(handle), attributes))
            }
            Handle::Memory(dir) => {
                let link = Content::Link((*target.0).into());
                self.make(dir, &name.0, link, 0o777, &sattr3::default())
            }
        }
    }

    /// Nothing to do: the writes were answered as written.
    async fn commit(&self, handle: &Handle, _: u64, _: u32) -> Res<()> {
        self.getattr(handle).await.map(drop)
    }
}
