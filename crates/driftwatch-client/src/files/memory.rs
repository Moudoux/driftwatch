//! Folders in memory. Nothing in them gets to a disk of this machine, unless the system swaps this process's memory out.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use driftwatch_nfs::nfs3_types::nfs3::{
    createverf3, ftype3, nfsstat3, nfstime3, sattr3, set_atime, set_mode3, set_mtime, set_size3,
};

use super::common::{Res, check_name};
use super::source::Source;
use super::table::random;

/// Data is stored in parts of this size. The last one of a file is only as long as it has to be.
const CHUNK: usize = 64 << 10;
/// What a file's data counts is a multiple of this.
const BLOCK: u64 = 4096;
/// What a file, folder or link counts besides its data: its name, which can have 255 bytes, its attributes, and its place in the
/// maps. `tests/memory.rs` measures that it isn't more.
pub(super) const ENTRY: u64 = 1024;
const ROOT: u64 = 1;
/// Numbers of files are also the positions in a list of them, and a list has two entries of its own before them.
const FIRST: u64 = 16;

/// A folder that is only in memory, for [`Files::memory`](crate::Files::memory). The app can fill it before the job, and take the
/// results out of it afterwards. Copies of this are the same folder.
///
/// - **It has a limit**, which the job sees as a full disk: "No space left on device". Every file counts with its size, rounded up
///   to 4 KiB, holes included, and 1 KiB more, as do folders and links. Files with a read
///   function count 2 KiB. A write is stored whole or not at all. If a program
///   writes more than fits, the job ends as [`failed`](crate::State::Failed), even if the program itself ends with 0.
/// - **The system may still write it to a disk**, as it may with all memory of this process: when it swaps, hibernates or makes a
///   core dump.
/// - Not in the limit: calls that are on their way, each with at most 1 MiB.
///
/// **Unstable**: this may change with any version.
///
/// ```
/// # use std::io::Read;
/// # use driftwatch_client::{Files, unstable::Memory};
/// # fn example(key: u8, encrypted: std::fs::File, size: u64) -> std::io::Result<()> {
/// use std::os::unix::fs::FileExt;
///
/// let input = Memory::new(1 << 20);
/// input.write("settings.json", b"{}")?;
/// input.source("film.mkv", size, move |offset, buf| {
///     let n = encrypted.read_at(buf, offset)?;
///     buf[..n].iter_mut().for_each(|byte| *byte ^= key); // a real cipher in its place
///     Ok(n)
/// })?;
/// let results = Memory::new(64 << 20);
/// let mounts = [Files::memory(&input).read_only(), Files::memory(&results)];
/// // … and after the job:
/// for entry in results.list() {
///     println!("{} has {} bytes", entry.path.display(), entry.size);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Memory {
    tree: Arc<RwLock<Tree>>,
}

/// Something in a [`Memory`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Entry {
    /// From the folder's root.
    pub path: PathBuf,
    pub kind: Kind,
    /// Of a file, in bytes.
    pub size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    File,
    /// A file with a [read function](Memory::source).
    Source,
    Folder,
    /// A symlink. Nothing here follows one.
    Link,
}

impl fmt::Debug for Memory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tree = self.read_tree();
        f.debug_struct("Memory")
            .field("limit", &tree.limit)
            .field("used", &tree.used)
            .finish()
    }
}

/// For the app, as the operating system would say it.
fn to_io(status: nfsstat3) -> io::Error {
    use io::ErrorKind as E;
    let kind = match status {
        nfsstat3::NFS3ERR_NOENT | nfsstat3::NFS3ERR_STALE => E::NotFound,
        nfsstat3::NFS3ERR_EXIST => E::AlreadyExists,
        nfsstat3::NFS3ERR_NOTDIR => E::NotADirectory,
        nfsstat3::NFS3ERR_ISDIR => E::IsADirectory,
        nfsstat3::NFS3ERR_NOSPC => {
            return io::Error::new(E::StorageFull, "the folder in memory is full");
        }
        nfsstat3::NFS3ERR_ACCES => E::PermissionDenied,
        nfsstat3::NFS3ERR_FBIG => E::FileTooLarge,
        _ => E::InvalidInput,
    };
    kind.into()
}

impl Memory {
    /// An empty one, for at most so many bytes. They aren't taken before there is something in it.
    pub fn new(limit: u64) -> Self {
        Self {
            tree: Arc::new(RwLock::new(Tree::new(limit))),
        }
    }

    pub(super) fn read_tree(&self) -> RwLockReadGuard<'_, Tree> {
        self.tree.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn write_tree(&self) -> RwLockWriteGuard<'_, Tree> {
        self.tree.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn limit(&self) -> u64 {
        self.read_tree().limit
    }

    /// How much of the limit is taken.
    pub fn used(&self) -> u64 {
        self.read_tree().used
    }

    /// Makes a file with this data, or replaces the one that is there. Folders above it are made too. If there is no room, nothing
    /// has changed but those.
    pub fn write(&self, path: impl AsRef<Path>, data: &[u8]) -> io::Result<()> {
        if data.len() as u64 > self.limit() {
            return Err(to_io(nfsstat3::NFS3ERR_NOSPC));
        }
        // Before the lock: the job's calls wait for that.
        let mut file = Data::default();
        file.write(0, data);
        let mut tree = self.write_tree();
        let (folder, name) = tree.parent(path.as_ref())?;
        tree.put(folder, &name, Content::File(file))
            .map_err(to_io)?;
        Ok(())
    }

    /// Makes an empty folder, if there is none. A program may expect one.
    pub fn folder(&self, path: impl AsRef<Path>) -> io::Result<()> {
        // As if for a file in it.
        let inside = path.as_ref().join("x");
        self.write_tree().parent(&inside).map(drop)
    }

    /// Makes an empty file, or replaces the one that is there, and writes to it bit by bit.
    pub fn writer(&self, path: impl AsRef<Path>) -> io::Result<Writer> {
        let mut tree = self.write_tree();
        let (folder, name) = tree.parent(path.as_ref())?;
        let file = tree.put(folder, &name, Content::File(Data::default()));
        Ok(Writer {
            memory: self.clone(),
            file: file.map_err(to_io)?,
            at: 0,
        })
    }

    /// Makes a file of this size whose data comes from `read` when the job reads it, or replaces the one that is there. The job
    /// can't write to it. In a folder that isn't [`read_only`](crate::Files::read_only) it can still delete or rename it.
    ///
    /// `read` gets a place in the file and a buffer, as `FileExt::read_at`, and returns how many bytes it has put there.
    ///
    /// - It is called again for the rest if that is less. 0 is an error: nobody asks for anything after the end. The job gets an I/O error
    ///   for that, for an error, for a panic (if the app isn't built with `panic = "abort"`), and if it takes longer than 60 seconds. It
    ///   never gets other data instead.
    /// - Each place may be asked for more than once, in any order, and also if no program reads it: the kernel reads ahead.
    ///   So the data has to stay the same while a job uses it.
    /// - It may block. It runs on threads of its own, at most 4 at once for each file and 32 for each job.
    ///   One that still runs when [`Job::wait`](crate::Job::wait) returns runs to its end.
    /// - A job that got an error may still end well, if its program goes on without the data.
    pub fn source(
        &self,
        path: impl AsRef<Path>,
        size: u64,
        read: impl Fn(u64, &mut [u8]) -> io::Result<usize> + Send + Sync + 'static,
    ) -> io::Result<()> {
        if size > i64::MAX as u64 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let mut tree = self.write_tree();
        let (folder, name) = tree.parent(path.as_ref())?;
        let source = Arc::new(Source::new(size, Box::new(read)));
        tree.put(folder, &name, Content::Source(source))
            .map_err(to_io)?;
        Ok(())
    }

    /// Everything in it, each folder before what is in it. Nothing is missing once [`Job::wait`](crate::Job::wait) has returned.
    pub fn list(&self) -> Vec<Entry> {
        let tree = self.read_tree();
        let mut entries = Vec::new();
        let mut folders = vec![(ROOT, PathBuf::new())];
        while let Some((folder, path)) = folders.pop() {
            for (name, id) in tree.children(folder) {
                let node = &tree.nodes[&id];
                let path = path.join(OsStr::from_bytes(name));
                let kind = match &node.content {
                    Content::File(_) => Kind::File,
                    Content::Source(_) => Kind::Source,
                    Content::Link(_) => Kind::Link,
                    Content::Folder(_) => {
                        folders.push((id, path.clone()));
                        Kind::Folder
                    }
                };
                let size = match kind {
                    Kind::File | Kind::Source => node.size(),
                    _ => 0,
                };
                entries.push(Entry { path, kind, size });
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        entries
    }

    /// A copy of a file's data.
    pub fn read(&self, path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        let tree = self.read_tree();
        let file = tree.file(path.as_ref())?;
        let data = tree.nodes[&file].data().map_err(to_io)?;
        let mut all = vec![0; data.size as usize];
        data.read(0, &mut all);
        Ok(all)
    }

    /// Reads a file bit by bit, without a copy of all of it.
    pub fn reader(&self, path: impl AsRef<Path>) -> io::Result<Reader> {
        let tree = self.read_tree();
        let file = tree.file(path.as_ref())?;
        tree.nodes[&file].data().map_err(to_io)?;
        Ok(Reader {
            memory: self.clone(),
            file,
            at: 0,
        })
    }

    /// Removes a file, a link, or a folder with everything in it. That is how to make room.
    pub fn remove(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let mut tree = self.write_tree();
        let id = tree.find(path.as_ref())?;
        if id == ROOT {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        tree.take_out(id);
        Ok(())
    }

    /// Empties it.
    pub fn clear(&self) {
        let mut tree = self.write_tree();
        let all: Vec<u64> = tree.children(ROOT).map(|(_, id)| id).collect();
        for id in all {
            tree.take_out(id);
        }
    }
}

/// From [`Memory::writer`]. An error for a full folder leaves what was written before.
#[derive(Debug)]
pub struct Writer {
    memory: Memory,
    file: u64,
    at: u64,
}

impl Write for Writer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut tree = self.memory.write_tree();
        tree.write(self.file, self.at, data).map_err(to_io)?;
        self.at += data.len() as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// From [`Memory::reader`].
#[derive(Debug)]
pub struct Reader {
    memory: Memory,
    file: u64,
    at: u64,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let tree = self.memory.read_tree();
        let node = tree.nodes.get(&self.file).ok_or(io::ErrorKind::NotFound)?;
        let n = node.data().map_err(to_io)?.read(self.at, buf);
        self.at += n as u64;
        Ok(n)
    }
}

impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let tree = self.memory.read_tree();
        let node = tree.nodes.get(&self.file).ok_or(io::ErrorKind::NotFound)?;
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => node.size().checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

/// A file's data. What isn't stored is zeros: a hole, or what a file got when it was made longer.
#[derive(Default)]
pub(super) struct Data {
    size: u64,
    /// Each has at most `CHUNK` bytes, and nothing of the file's old end.
    chunks: Vec<Vec<u8>>,
}

impl Data {
    /// Copies what is there, and returns how much that is.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> usize {
        let length = self.size.saturating_sub(offset).min(buf.len() as u64) as usize;
        let mut done = 0;
        while done < length {
            let at = offset + done as u64;
            let (n, start) = ((at / CHUNK as u64) as usize, (at % CHUNK as u64) as usize);
            let part = &mut buf[done..length.min(done + CHUNK - start)];
            let stored = self.chunks.get(n).and_then(|chunk| chunk.get(start..));
            let stored = stored.unwrap_or_default();
            let stored = &stored[..stored.len().min(part.len())];
            let (data, zeros) = part.split_at_mut(stored.len());
            data.copy_from_slice(stored);
            zeros.fill(0);
            done += part.len();
        }
        length
    }

    /// The end has to fit in 64 bits and in the limit.
    fn write(&mut self, offset: u64, data: &[u8]) {
        let mut done = 0;
        while done < data.len() {
            let at = offset + done as u64;
            let (n, start) = ((at / CHUNK as u64) as usize, (at % CHUNK as u64) as usize);
            let part = &data[done..data.len().min(done + CHUNK - start)];
            let end = start + part.len();
            if self.chunks.len() <= n {
                self.chunks.resize_with(n + 1, Vec::new);
            }
            let chunk = &mut self.chunks[n];
            if chunk.len() < end {
                // Not twice as much as before, as a vector does by itself: it would be more than what counts.
                let room = end.next_multiple_of(BLOCK as usize);
                chunk.reserve_exact(room.saturating_sub(chunk.len()));
                chunk.resize(end, 0);
            }
            chunk[start..end].copy_from_slice(part);
            done += part.len();
        }
        self.size = self.size.max(offset + data.len() as u64);
    }

    fn resize(&mut self, size: u64) {
        if size < self.size {
            self.chunks.truncate(size.div_ceil(CHUNK as u64) as usize);
            self.chunks.shrink_to_fit();
            let rest = (size % CHUNK as u64) as usize;
            if rest > 0
                && self.chunks.len() as u64 == size.div_ceil(CHUNK as u64)
                && let Some(last) = self.chunks.last_mut()
            {
                last.truncate(rest);
                last.shrink_to(rest.next_multiple_of(BLOCK as usize));
            }
        }
        self.size = size;
    }
}

#[derive(Default)]
pub(super) struct Folder {
    names: HashMap<Arc<[u8]>, u64>,
    /// In the order of a listing. A number is never used again, so a position stays valid while the folder changes.
    entries: BTreeMap<u64, Arc<[u8]>>,
    folders: u32,
}

pub(super) enum Content {
    Folder(Folder),
    File(Data),
    Source(Arc<Source>),
    Link(Box<[u8]>),
}

pub(super) struct Node {
    /// In its handles, so that nobody can guess one.
    pub secret: u64,
    pub parent: u64,
    name: Arc<[u8]>,
    pub mode: u32,
    pub accessed: nfstime3,
    pub modified: nfstime3,
    pub changed: nfstime3,
    /// Of a file made with `O_EXCL`, until its first SETATTR.
    pub verifier: Option<createverf3>,
    pub content: Content,
}

fn now() -> nfstime3 {
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    let time = time.unwrap_or_default();
    nfstime3 {
        seconds: time.as_secs() as u32,
        nseconds: time.subsec_nanos(),
    }
}

fn blocks(size: u64) -> u64 {
    size.div_ceil(BLOCK).saturating_mul(BLOCK)
}

impl Content {
    /// What it counts besides its entry.
    fn cost(&self) -> u64 {
        match self {
            Self::File(data) => blocks(data.size),
            Self::Link(target) => blocks(target.len() as u64),
            // More than others for what it needs to run its function.
            Self::Source(_) => ENTRY,
            Self::Folder(_) => 0,
        }
    }
}

impl Node {
    pub fn size(&self) -> u64 {
        match &self.content {
            Content::Folder(_) => BLOCK,
            Content::File(data) => data.size,
            Content::Source(source) => source.size,
            Content::Link(target) => target.len() as u64,
        }
    }

    /// What it takes on this machine.
    pub fn used(&self) -> u64 {
        self.content.cost()
    }

    pub fn kind(&self) -> ftype3 {
        match self.content {
            Content::Folder(_) => ftype3::NF3DIR,
            Content::File(_) | Content::Source(_) => ftype3::NF3REG,
            Content::Link(_) => ftype3::NF3LNK,
        }
    }

    pub fn links(&self) -> u32 {
        match &self.content {
            Content::Folder(folder) => folder.folders.saturating_add(2),
            _ => 1,
        }
    }

    /// Data that is here, and not in a function of the app.
    pub fn data(&self) -> Res<&Data> {
        match &self.content {
            Content::File(data) => Ok(data),
            Content::Source(_) => Err(nfsstat3::NFS3ERR_INVAL),
            Content::Folder(_) => Err(nfsstat3::NFS3ERR_ISDIR),
            Content::Link(_) => Err(nfsstat3::NFS3ERR_INVAL),
        }
    }

    /// Whether the mode has all of these bits for the owner, who is the only one that there is.
    pub fn allows(&self, bits: u32) -> bool {
        self.mode >> 6 & bits == bits
    }

    fn touch(&mut self) {
        self.modified = now();
        self.changed = self.modified;
    }
}

pub(super) struct Tree {
    pub limit: u64,
    pub used: u64,
    pub nodes: HashMap<u64, Node>,
    next: u64,
}

impl Tree {
    fn new(limit: u64) -> Self {
        let mut tree = Self {
            limit,
            used: 0,
            nodes: HashMap::new(),
            next: FIRST,
        };
        let root = Self::node(ROOT, [].into(), Content::Folder(Folder::default()));
        tree.nodes.insert(ROOT, root);
        tree
    }

    pub const ROOT: u64 = ROOT;

    fn node(parent: u64, name: Arc<[u8]>, content: Content) -> Node {
        let now = now();
        Node {
            secret: random(),
            parent,
            name,
            mode: match content {
                Content::Folder(_) => 0o755,
                Content::File(_) => 0o644,
                Content::Source(_) => 0o444,
                Content::Link(_) => 0o777,
            },
            accessed: now,
            modified: now,
            changed: now,
            verifier: None,
            content,
        }
    }

    pub fn get(&self, id: u64) -> Res<&Node> {
        self.nodes.get(&id).ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn get_mut(&mut self, id: u64) -> Res<&mut Node> {
        self.nodes.get_mut(&id).ok_or(nfsstat3::NFS3ERR_STALE)
    }

    pub fn folder(&self, id: u64) -> Res<&Folder> {
        match &self.get(id)?.content {
            Content::Folder(folder) => Ok(folder),
            _ => Err(nfsstat3::NFS3ERR_NOTDIR),
        }
    }

    fn folder_mut(&mut self, id: u64) -> Res<&mut Folder> {
        match &mut self.get_mut(id)?.content {
            Content::Folder(folder) => Ok(folder),
            _ => Err(nfsstat3::NFS3ERR_NOTDIR),
        }
    }

    fn children(&self, id: u64) -> impl Iterator<Item = (&[u8], u64)> {
        let folder = self.folder(id).ok();
        let entries = folder.into_iter().flat_map(|folder| &folder.entries);
        entries.map(|(id, name)| (&**name, *id))
    }

    /// The entries after this one.
    pub fn after(&self, folder: u64, last: u64) -> Res<impl Iterator<Item = (u64, &Arc<[u8]>)>> {
        let entries = &self.folder(folder)?.entries;
        let from = last.saturating_add(1);
        Ok(entries.range(from..).map(|(id, name)| (*id, name)))
    }

    pub fn look_up(&self, folder: u64, name: &[u8]) -> Res<u64> {
        let found = self.folder(folder)?.names.get(name);
        found.copied().ok_or(nfsstat3::NFS3ERR_NOENT)
    }

    /// Makes sure that so much more is within the limit, and counts it.
    fn charge(&mut self, more: u64) -> Res<()> {
        let used = self.used.checked_add(more);
        self.used = used
            .filter(|used| *used <= self.limit)
            .ok_or(nfsstat3::NFS3ERR_NOSPC)?;
        Ok(())
    }

    /// Adds something under a name that is free.
    pub fn add(&mut self, folder: u64, name: &[u8], content: Content) -> Res<u64> {
        check_name(name)?;
        if self.folder(folder)?.names.contains_key(name) {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        self.charge(ENTRY.saturating_add(content.cost()))?;
        let name: Arc<[u8]> = name.into();
        let id = self.next;
        self.next += 1;
        let node = Self::node(folder, Arc::clone(&name), content);
        self.nodes.insert(id, node);
        self.attach(folder, name, id)?;
        Ok(id)
    }

    fn attach(&mut self, folder: u64, name: Arc<[u8]>, id: u64) -> Res<()> {
        let is_folder = self.get(id)?.kind() == ftype3::NF3DIR;
        let into = self.folder_mut(folder)?;
        into.names.insert(Arc::clone(&name), id);
        into.entries.insert(id, name);
        into.folders += u32::from(is_folder);
        self.get_mut(folder)?.touch();
        Ok(())
    }

    fn detach(&mut self, id: u64) -> Res<()> {
        let node = self.get(id)?;
        let (parent, name) = (node.parent, Arc::clone(&node.name));
        let is_folder = node.kind() == ftype3::NF3DIR;
        let from = self.folder_mut(parent)?;
        from.names.remove(&name);
        from.entries.remove(&id);
        from.folders -= u32::from(is_folder);
        self.get_mut(parent)?.touch();
        Ok(())
    }

    /// Removes it with everything that is in it.
    fn take_out(&mut self, id: u64) {
        if self.detach(id).is_err() {
            return;
        }
        let mut gone = vec![id];
        while let Some(id) = gone.pop() {
            let Some(node) = self.nodes.remove(&id) else {
                continue;
            };
            self.used -= ENTRY + node.content.cost();
            if let Content::Folder(folder) = node.content {
                gone.extend(folder.entries.into_keys());
            }
        }
    }

    pub fn remove(&mut self, folder: u64, name: &[u8], is_rmdir: bool) -> Res<()> {
        check_name(name)?;
        let id = self.look_up(folder, name)?;
        match &self.get(id)?.content {
            Content::Folder(_) if !is_rmdir => return Err(nfsstat3::NFS3ERR_ISDIR),
            Content::Folder(inside) if !inside.names.is_empty() => {
                return Err(nfsstat3::NFS3ERR_NOTEMPTY);
            }
            Content::Folder(_) => {}
            _ if is_rmdir => return Err(nfsstat3::NFS3ERR_NOTDIR),
            _ => {}
        }
        self.take_out(id);
        Ok(())
    }

    /// Returns what was renamed. Its name counts nothing by itself, so this works in a full folder too: the kernel renames a
    /// file that is deleted while it is open.
    pub fn rename(&mut self, from: (u64, &[u8]), to: (u64, &[u8])) -> Res<u64> {
        check_name(from.1)?;
        check_name(to.1)?;
        let id = self.look_up(from.0, from.1)?;
        let is_folder = self.get(id)?.kind() == ftype3::NF3DIR;
        // A folder can't get into itself.
        let mut above = to.0;
        while is_folder && above != ROOT {
            if above == id {
                return Err(nfsstat3::NFS3ERR_INVAL);
            }
            above = self.get(above)?.parent;
        }
        match self.look_up(to.0, to.1) {
            Ok(there) if there == id => return Ok(id),
            Ok(there) => {
                let there = self.get(there)?.kind() == ftype3::NF3DIR;
                match (is_folder, there) {
                    (false, true) => return Err(nfsstat3::NFS3ERR_ISDIR),
                    (true, false) => return Err(nfsstat3::NFS3ERR_NOTDIR),
                    _ => self.remove(to.0, to.1, there)?,
                }
            }
            Err(nfsstat3::NFS3ERR_NOENT) => {}
            Err(err) => return Err(err),
        }
        self.detach(id)?;
        let name: Arc<[u8]> = to.1.into();
        let node = self.get_mut(id)?;
        node.parent = to.0;
        node.name = Arc::clone(&name);
        node.changed = now();
        self.attach(to.0, name, id)?;
        Ok(id)
    }

    pub fn write(&mut self, id: u64, offset: u64, data: &[u8]) -> Res<()> {
        let end = offset.checked_add(data.len() as u64);
        let end = end.filter(|end| *end <= i64::MAX as u64);
        let end = end.ok_or(nfsstat3::NFS3ERR_FBIG)?;
        if data.is_empty() {
            return self.writable(id).map(drop);
        }
        let size = self.writable(id)?.size;
        self.charge(blocks(end).saturating_sub(blocks(size)))?;
        self.writable(id)?.write(offset, data);
        self.get_mut(id)?.touch();
        Ok(())
    }

    fn resize(&mut self, id: u64, size: u64) -> Res<()> {
        let before = self.writable(id)?.size;
        if size > i64::MAX as u64 {
            return Err(nfsstat3::NFS3ERR_FBIG);
        }
        self.charge(blocks(size).saturating_sub(blocks(before)))?;
        self.used -= blocks(before).saturating_sub(blocks(size));
        self.writable(id)?.resize(size);
        self.get_mut(id)?.touch();
        Ok(())
    }

    fn writable(&mut self, id: u64) -> Res<&mut Data> {
        match &mut self.get_mut(id)?.content {
            Content::File(data) => Ok(data),
            // Its data is the app's.
            Content::Source(_) => Err(nfsstat3::NFS3ERR_ACCES),
            Content::Folder(_) | Content::Link(_) => Err(nfsstat3::NFS3ERR_INVAL),
        }
    }

    /// Without the owner, who never changes.
    pub fn set_attributes(&mut self, id: u64, new: &sattr3) -> Res<()> {
        self.get_mut(id)?.verifier = None;
        if let set_size3::Some(size) = new.size {
            self.resize(id, size)?;
        }
        let node = self.get_mut(id)?;
        let now = now();
        if let set_mode3::Some(mode) = new.mode {
            node.mode = mode & 0o7777;
        }
        match new.atime {
            set_atime::DONT_CHANGE => {}
            set_atime::SET_TO_SERVER_TIME => node.accessed = now,
            set_atime::SET_TO_CLIENT_TIME(time) => node.accessed = time,
        }
        match new.mtime {
            set_mtime::DONT_CHANGE => {}
            set_mtime::SET_TO_SERVER_TIME => node.modified = now,
            set_mtime::SET_TO_CLIENT_TIME(time) => node.modified = time,
        }
        node.changed = now;
        Ok(())
    }

    /// Removes one of the kernel's `.nfs…` files, if it still is one.
    pub fn remove_silly(&mut self, id: u64) {
        let is_one = |node: &Node| node.name.starts_with(super::common::SILLY);
        if self.nodes.get(&id).is_some_and(is_one) {
            self.take_out(id);
        }
    }

    // ---- for the app, by path ----

    fn names(path: &Path) -> io::Result<Vec<&[u8]>> {
        let names = path.components().filter(|part| *part != Component::CurDir);
        let names = names.map(|part| match part {
            Component::Normal(name) => Ok(name.as_bytes()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a path in a folder in memory has to be relative, without `..`",
            )),
        });
        names.collect()
    }

    fn find(&self, path: &Path) -> io::Result<u64> {
        let names = Self::names(path)?;
        let found = names
            .into_iter()
            .try_fold(ROOT, |folder, name| self.look_up(folder, name));
        found.map_err(to_io)
    }

    fn file(&self, path: &Path) -> io::Result<u64> {
        self.find(path)
    }

    /// The folder for a path, which is made if it isn't there, and the last name.
    fn parent(&mut self, path: &Path) -> io::Result<(u64, Vec<u8>)> {
        let mut names = Self::names(path)?;
        let last = names.pop().ok_or(io::ErrorKind::InvalidInput)?;
        let mut folder = ROOT;
        for name in names {
            folder = match self.look_up(folder, name) {
                Err(nfsstat3::NFS3ERR_NOENT) => {
                    self.add(folder, name, Content::Folder(Folder::default()))
                }
                found => found,
            }
            .map_err(to_io)?;
        }
        self.folder(folder).map_err(to_io)?;
        Ok((folder, last.to_vec()))
    }

    /// Adds a file, in the place of one that is there.
    fn put(&mut self, folder: u64, name: &[u8], content: Content) -> Res<u64> {
        let old = match self.look_up(folder, name) {
            Err(nfsstat3::NFS3ERR_NOENT) => return self.add(folder, name, content),
            old => old?,
        };
        let node = self.get(old)?;
        if matches!(node.content, Content::Folder(_)) {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }
        let freed = node.content.cost();
        if self.used - freed + content.cost() > self.limit {
            return Err(nfsstat3::NFS3ERR_NOSPC);
        }
        self.take_out(old);
        self.add(folder, name, content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the folder should count, added up from what is in it.
    fn counted(tree: &Tree) -> u64 {
        let all = tree.nodes.iter().filter(|(id, _)| **id != ROOT);
        all.map(|(_, node)| ENTRY + node.content.cost()).sum()
    }

    /// Random writes, cuts and holes, compared with a plain vector.
    #[test]
    fn data_is_what_was_written() {
        let mut state = 7_u64;
        let mut random = move |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % below
        };
        let most = 5 * CHUNK as u64;
        for _ in 0..50 {
            let memory = Memory::new(u64::MAX);
            memory.write("file", b"").unwrap();
            let mut tree = memory.write_tree();
            let id = tree.look_up(ROOT, b"file").unwrap();
            let mut right = Vec::new();
            for step in 1..=60_u8 {
                let at = random(most);
                if random(4) == 0 {
                    tree.resize(id, at).unwrap();
                    right.resize(at as usize, 0);
                } else {
                    let data = vec![step; random(2 * CHUNK as u64) as usize];
                    let end = at as usize + data.len();
                    tree.write(id, at, &data).unwrap();
                    if !data.is_empty() {
                        right.resize(right.len().max(end), 0);
                        right[at as usize..end].copy_from_slice(&data);
                    }
                }
                let data = tree.nodes[&id].data().unwrap();
                let from = random(most + 10);
                let mut part = vec![99; random(most) as usize];
                let n = data.read(from, &mut part);
                let expected = right.get(from as usize..).unwrap_or_default();
                assert!(part[..n] == expected[..expected.len().min(part.len())]);
                assert_eq!(tree.used, counted(&tree));
                let data = tree.nodes[&id].data().unwrap();
                let stored: usize = data.chunks.iter().map(Vec::capacity).sum();
                assert!(
                    stored as u64 <= blocks(data.size),
                    "{stored} for {}",
                    data.size
                );
            }
        }
    }

    #[test]
    fn the_app_uses_it_by_path() {
        let memory = Memory::new(1 << 20);
        memory.write("a/b/file", b"data").unwrap();
        memory.write("a/b/file", b"new").unwrap();
        memory.source("a/source", 5, |_, _| Ok(0)).unwrap();
        let mut writer = memory.writer("./slow").unwrap();
        for part in ["one ", "two"] {
            writer.write_all(part.as_bytes()).unwrap();
        }
        let list = memory.list();
        let list: Vec<_> = list
            .iter()
            .map(|entry| (entry.path.to_str().unwrap(), entry.kind, entry.size))
            .collect();
        let expected = [
            ("a", Kind::Folder, 0),
            ("a/b", Kind::Folder, 0),
            ("a/b/file", Kind::File, 3),
            ("a/source", Kind::Source, 5),
            ("slow", Kind::File, 7),
        ];
        assert_eq!(list, expected);
        assert_eq!(memory.read("a/b/file").unwrap(), b"new");
        let mut reader = memory.reader("slow").unwrap();
        let mut text = String::new();
        reader.seek(SeekFrom::End(-3)).unwrap();
        reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "two");
        assert_eq!(memory.used(), counted(&memory.read_tree()));
        assert_eq!(memory.used(), 6 * ENTRY + 2 * BLOCK);

        let kind = |result: io::Result<()>| result.unwrap_err().kind();
        use io::ErrorKind as E;
        for path in ["/abs", "../up", "a/../b", "", "."] {
            assert_eq!(kind(memory.write(path, b"")), E::InvalidInput, "{path}");
        }
        assert_eq!(kind(memory.write("a", b"")), E::IsADirectory);
        assert_eq!(kind(memory.write("slow/x", b"")), E::NotADirectory);
        assert_eq!(kind(memory.read("nothing").map(drop)), E::NotFound);
        assert_eq!(kind(memory.read("a/source").map(drop)), E::InvalidInput);
        let long = "x".repeat(256);
        assert_eq!(kind(memory.write(&long, b"")), E::InvalidInput);

        memory.remove("slow").unwrap();
        assert_eq!(kind(reader.read(&mut [0]).map(drop)), E::NotFound);
        memory.remove("a").unwrap();
        assert_eq!((memory.used(), memory.list().len()), (0, 0));
        memory.write("x/y", b"z").unwrap();
        for _ in 0..2 {
            memory.folder("x/new").unwrap();
        }
        assert_eq!(memory.list()[1].kind, Kind::Folder);
        memory.clear();
        assert_eq!((memory.used(), memory.read_tree().nodes.len()), (0, 1));
    }

    #[test]
    fn a_full_folder_keeps_what_it_has() {
        let memory = Memory::new(2 * ENTRY + 2 * BLOCK);
        memory.write("file", &[1; 5000]).unwrap();
        let full = |result: io::Result<()>| {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::StorageFull);
        };
        full(memory.write("file", &[2; 9000]));
        full(memory.write("other", b"x"));
        full(memory.write("huge", &[0; 20_000]));
        assert_eq!(memory.read("file").unwrap(), [1; 5000]);
        // In the place of the old one there is room.
        memory.write("file", &[3; 8192]).unwrap();
        memory.write("empty", b"").unwrap();
        full(memory.write("third", b""));
        assert_eq!(memory.used(), memory.limit());
        let mut writer = memory.writer("file").unwrap();
        writer.write_all(&[4; 8192]).unwrap();
        full(writer.write_all(b"x"));
        assert_eq!(memory.read("file").unwrap(), [4; 8192]);
        // What the app sees of it has no names.
        assert_eq!(
            format!("{memory:?}"),
            "Memory { limit: 10240, used: 10240 }"
        );
    }
}
