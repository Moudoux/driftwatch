//! The folders of a job that are on a disk. Every path is opened beneath its folder and compared with the file it stood
//! for, and every access is made by this process, so the operating system decides.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use bytes::Bytes;
use driftwatch_nfs::nfs3_types::nfs3::{
    ACCESS3_DELETE, ACCESS3_EXECUTE, ACCESS3_EXTEND, ACCESS3_LOOKUP, ACCESS3_MODIFY, ACCESS3_READ,
    createverf3, fattr3, filename3, ftype3, nfsstat3, nfstime3, sattr3, set_atime, set_gid3,
    set_mode3, set_mtime, set_size3, set_uid3, specdata3,
};
use driftwatch_nfs::vfs::{DirEntryPlus, Space};
use rustix::fs::{
    Access, AtFlags, CWD, FileType, Gid, Mode, OFlags, RawDir, ResolveFlags, SeekFrom, Statx,
    StatxFlags, Timespec, Timestamps, UTIME_NOW, UTIME_OMIT,
};
use rustix::io::Errno;
use tracing::{debug, warn};

use super::Limits;
use super::common::{Common, Res, SILLY, check_name};
use super::open::OpenFiles;
use super::table::{Handle, Identity, Table, random};

/// `nobody`, for files that aren't the submitter's.
const NOBODY: u32 = 65_534;

/// With more changed files than this, whole file systems are synced instead of each file.
const SYNC_EACH: usize = 256;

const INSIDE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_SYMLINKS);

/// One folder of the job.
pub(super) struct Folder {
    root: OwnedFd,
    identity: Identity,
    read_only: bool,
    /// Tells the worker's kernel that two mounts aren't the same file system.
    fsid: u64,
}

impl Folder {
    pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let root = rustix::fs::open(path, flags, Mode::empty())?;
        rustix::fs::openat2(&root, ".", flags, Mode::empty(), INSIDE).map_err(|err| {
            if err == Errno::NOSYS {
                io::Error::new(io::ErrorKind::Unsupported, "needs Linux 5.6 (openat2)")
            } else {
                err.into()
            }
        })?;
        let identity = identity(&stat(&root)?);
        Ok(Self {
            root,
            identity,
            read_only,
            fsid: random(),
        })
    }
}

/// A file that a handle leads to, found and compared. The descriptor is for its path only.
struct Found {
    fd: OwnedFd,
    stat: Statx,
    folder: u16,
}

impl Found {
    /// A path that opens exactly this file.
    fn path(&self) -> String {
        format!("/proc/self/fd/{}", self.fd.as_raw_fd())
    }

    fn kind(&self) -> FileType {
        FileType::from_raw_mode(self.stat.stx_mode.into())
    }

    fn mode(&self) -> Mode {
        Mode::from_raw_mode(u32::from(self.stat.stx_mode) & 0o7777)
    }
}

/// Proof that `Disks::disk` is held, for reading or writing.
trait Held {}
impl Held for RwLockReadGuard<'_, ()> {}
impl Held for RwLockWriteGuard<'_, ()> {}

/// All folders of a job that are on a disk. Locks are taken in the order of the fields.
pub(super) struct Disks {
    folders: Vec<Folder>,
    roots: Vec<Handle>,
    common: Arc<Common>,
    /// Held for writing while the table and the folders disagree (a rename), or while a file's mode isn't its own. Not
    /// held while data is read or written.
    disk: RwLock<()>,
    table: Mutex<Table>,
    open: Mutex<OpenFiles>,
    /// `.nfs…` files that the job's kernel made, by their folder.
    silly: Mutex<HashMap<Handle, HashMap<Vec<u8>, Identity>>>,
    /// Of files made with `O_EXCL`, until their first SETATTR.
    verifiers: Mutex<HashMap<Handle, createverf3>>,
    /// A descriptor on each file system with changes, from before the first change: `syncfs` reports errors since then.
    changed_systems: Mutex<HashMap<u64, Arc<OwnedFd>>>,
    /// A changed file had to leave the table, so syncing what is in it isn't enough.
    forgot_changes: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic elsewhere must not stop the job's other calls.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn stat(fd: impl AsFd) -> rustix::io::Result<Statx> {
    stat_at(fd, b"", AtFlags::EMPTY_PATH)
}

fn stat_at(dir: impl AsFd, name: &[u8], flags: AtFlags) -> rustix::io::Result<Statx> {
    let wanted = StatxFlags::BASIC_STATS | StatxFlags::BTIME;
    rustix::fs::statx(
        dir,
        name,
        flags | AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
        wanted,
    )
}

fn identity(stat: &Statx) -> Identity {
    let born = if stat.stx_mask & StatxFlags::BTIME.bits() == 0 {
        0
    } else {
        let time = &stat.stx_btime;
        time.tv_sec
            .wrapping_mul(1_000_000_000)
            .wrapping_add(time.tv_nsec.into())
    };
    Identity {
        dev: u64::from(stat.stx_dev_major) << 32 | u64::from(stat.stx_dev_minor),
        ino: stat.stx_ino,
        born,
    }
}

fn status(err: Errno) -> nfsstat3 {
    match err {
        Errno::PERM | Errno::OPNOTSUPP => nfsstat3::NFS3ERR_PERM,
        Errno::NOENT => nfsstat3::NFS3ERR_NOENT,
        Errno::ACCESS => nfsstat3::NFS3ERR_ACCES,
        Errno::EXIST => nfsstat3::NFS3ERR_EXIST,
        Errno::XDEV => nfsstat3::NFS3ERR_XDEV,
        Errno::NOTDIR | Errno::LOOP => nfsstat3::NFS3ERR_NOTDIR,
        Errno::ISDIR => nfsstat3::NFS3ERR_ISDIR,
        Errno::INVAL => nfsstat3::NFS3ERR_INVAL,
        Errno::FBIG => nfsstat3::NFS3ERR_FBIG,
        Errno::NOSPC => nfsstat3::NFS3ERR_NOSPC,
        Errno::ROFS => nfsstat3::NFS3ERR_ROFS,
        Errno::MLINK => nfsstat3::NFS3ERR_MLINK,
        Errno::NAMETOOLONG => nfsstat3::NFS3ERR_NAMETOOLONG,
        Errno::NOTEMPTY => nfsstat3::NFS3ERR_NOTEMPTY,
        Errno::DQUOT => nfsstat3::NFS3ERR_DQUOT,
        Errno::STALE => nfsstat3::NFS3ERR_STALE,
        _ => nfsstat3::NFS3ERR_IO,
    }
}

/// The reverse, for the submitter.
fn to_io(status: nfsstat3) -> io::Error {
    io::Error::other(status.to_string())
}

impl Disks {
    pub fn new(folders: Vec<Folder>, common: Arc<Common>, limits: Limits) -> Self {
        let mut table = Table::new(limits.handles);
        let roots = (0..)
            .zip(&folders)
            .map(|(n, folder)| table.insert_root(n, folder.identity))
            .collect();
        Self {
            folders,
            roots,
            common,
            disk: RwLock::default(),
            table: Mutex::new(table),
            open: Mutex::new(OpenFiles::new(limits.open_files)),
            silly: Mutex::default(),
            verifiers: Mutex::default(),
            changed_systems: Mutex::default(),
            forgot_changes: AtomicBool::new(false),
        }
    }

    pub fn root(&self, n: usize) -> Handle {
        self.roots[n]
    }

    #[cfg(test)]
    pub fn open_files(&self) -> usize {
        lock(&self.open).len()
    }

    fn read_disk(&self) -> RwLockReadGuard<'_, ()> {
        self.disk.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_disk(&self) -> RwLockWriteGuard<'_, ()> {
        self.disk.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn folder(&self, n: u16) -> &Folder {
        &self.folders[usize::from(n)]
    }

    /// Opens what a handle stands for. It is stale if something else is there now.
    fn at(&self, _: &impl Held, handle: Handle) -> Res<Found> {
        let place = lock(&self.table)
            .place(handle)
            .ok_or(nfsstat3::NFS3ERR_STALE)?;
        let path = if place.path.is_empty() {
            b"."
        } else {
            &*place.path
        };
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root = &self.folder(place.folder).root;
        let fd =
            rustix::fs::openat2(root, path, flags, Mode::empty(), INSIDE).map_err(
                |err| match err {
                    Errno::NOENT | Errno::NOTDIR | Errno::LOOP => nfsstat3::NFS3ERR_STALE,
                    err => status(err),
                },
            )?;
        let stat = stat(&fd).map_err(status)?;
        if identity(&stat) != place.identity {
            return Err(nfsstat3::NFS3ERR_STALE);
        }
        Ok(Found {
            fd,
            stat,
            folder: place.folder,
        })
    }

    /// The handle for a name, and room for it in the table.
    fn handle(&self, parent: Handle, name: &[u8], stat: &Statx) -> Res<Handle> {
        let mut table = lock(&self.table);
        let handle = table
            .handle(parent, name, identity(stat))
            .ok_or(nfsstat3::NFS3ERR_STALE)?;
        while let Some(gone) = table.evict(|handle| {
            lock(&self.open).contains(handle) || lock(&self.silly).contains_key(&handle)
        }) {
            lock(&self.open).remove(gone.handle);
            lock(&self.verifiers).remove(&gone.handle);
            if gone.changed {
                self.forgot_changes.store(true, Ordering::Relaxed);
            }
        }
        Ok(handle)
    }

    /// After `name` was removed: nothing uses its handle any more, and its descriptors would keep its data on the disk.
    fn forget(&self, parent: Handle, name: &[u8], identity: Identity) {
        let gone = lock(&self.table).forget(parent, name, identity);
        if let Some(gone) = gone {
            lock(&self.open).remove(gone);
            lock(&self.verifiers).remove(&gone);
        }
    }

    fn attributes(&self, folder: u16, stat: &Statx) -> fattr3 {
        let kind = match FileType::from_raw_mode(stat.stx_mode.into()) {
            FileType::Directory => ftype3::NF3DIR,
            FileType::Symlink => ftype3::NF3LNK,
            FileType::BlockDevice => ftype3::NF3BLK,
            FileType::CharacterDevice => ftype3::NF3CHR,
            FileType::Fifo => ftype3::NF3FIFO,
            FileType::Socket => ftype3::NF3SOCK,
            _ => ftype3::NF3REG,
        };
        let time = |time: &rustix::fs::StatxTimestamp| nfstime3 {
            // NFSv3 has no more bits. Times before 1970 wrap around, as in the kernel's own server.
            seconds: time.tv_sec as u32,
            nseconds: time.tv_nsec,
        };
        let nobody = self.common.id_shift.wrapping_add(NOBODY);
        fattr3 {
            type_: kind,
            mode: u32::from(stat.stx_mode) & 0o7777,
            nlink: stat.stx_nlink,
            uid: if stat.stx_uid == self.common.me.0 {
                self.common.job().0
            } else {
                nobody
            },
            gid: if stat.stx_gid == self.common.me.1 {
                self.common.job().1
            } else {
                nobody
            },
            size: stat.stx_size,
            used: stat.stx_blocks.saturating_mul(512),
            rdev: specdata3 {
                specdata1: stat.stx_rdev_major,
                specdata2: stat.stx_rdev_minor,
            },
            fsid: self.folder(folder).fsid,
            fileid: self.file_id(folder, identity(stat)),
            atime: time(&stat.stx_atime),
            mtime: time(&stat.stx_mtime),
            ctime: time(&stat.stx_ctime),
        }
    }

    /// The inode number. Another file system inside the folder has its own, which could be the same.
    fn file_id(&self, folder: u16, file: Identity) -> u64 {
        if file.dev == self.folder(folder).identity.dev {
            file.ino
        } else {
            file.ino ^ file.dev.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        }
    }

    pub fn get_attributes(&self, handle: Handle) -> Res<fattr3> {
        let found = self.at(&self.read_disk(), handle)?;
        Ok(self.attributes(found.folder, &found.stat))
    }

    /// Opens a file's data. That the handle is still right is checked each time, also for a file that is open already.
    fn data(&self, handle: Handle, write: bool) -> Res<Arc<OwnedFd>> {
        let flags = OFlags::CLOEXEC
            | if write {
                OFlags::WRONLY
            } else {
                OFlags::RDONLY
            };
        let keep = |fd: OwnedFd| {
            let fd = Arc::new(fd);
            lock(&self.open).insert(handle, write, &fd);
            fd
        };
        {
            let disk = self.read_disk();
            let found = self.at(&disk, handle)?;
            if let Some(fd) = lock(&self.open).get(handle, write) {
                return Ok(fd);
            }
            if found.kind() != FileType::RegularFile {
                return Err(nfsstat3::NFS3ERR_INVAL);
            }
            match rustix::fs::open(found.path(), flags, Mode::empty()) {
                Ok(fd) => return Ok(keep(fd)),
                Err(Errno::ACCESS)
                    if found.stat.stx_uid == self.common.me.0
                        && !self.folder(found.folder).read_only => {}
                Err(err) => return Err(status(err)),
            }
        }
        // The file is the submitter's, and only its mode is in the way. The job may have opened it before the mode was
        // changed, or made it with that mode. On a local disk it could go on, and the kernel's own NFS server allows it too. Not in a read-only folder, where not even a mode may change.
        let disk = self.write_disk();
        let found = self.at(&disk, handle)?;
        let (path, mode) = (found.path(), found.mode());
        let usable = mode | Mode::RUSR | Mode::WUSR;
        if usable == mode {
            let fd = rustix::fs::open(&path, flags, Mode::empty()).map_err(status)?;
            return Ok(keep(fd));
        }
        rustix::fs::chmod(&path, usable).map_err(status)?;
        let fd = rustix::fs::open(&path, flags, Mode::empty());
        if let Err(err) = rustix::fs::chmod(&path, mode) {
            warn!("a file's mode is now {usable:?} instead of {mode:?}: {err}");
            return Err(status(err));
        }
        fd.map(keep).map_err(status)
    }

    /// Notes what has to be synced at the end. Called before the change.
    fn will_change(&self, disk: &impl Held, handle: Handle, dev: u64, fd: Option<&Arc<OwnedFd>>) {
        let parent = {
            let mut table = lock(&self.table);
            table.set_changed(handle);
            table.parent(handle)
        };
        if lock(&self.changed_systems).contains_key(&dev) {
            return;
        }
        // Rather a folder than the file: it would keep the file's data on the disk after it was deleted.
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let folder = [Some(handle), parent]
            .into_iter()
            .flatten()
            .filter_map(|handle| self.at(disk, handle).ok())
            .filter(|found| found.kind() == FileType::Directory && identity(&found.stat).dev == dev)
            .find_map(|found| rustix::fs::open(found.path(), flags, Mode::empty()).ok());
        if let Some(fd) = folder.map(Arc::new).or_else(|| fd.cloned()) {
            lock(&self.changed_systems).entry(dev).or_insert(fd);
        }
    }

    fn check_folder_writable(&self, folder: u16) -> Res<()> {
        if self.folder(folder).read_only {
            Err(nfsstat3::NFS3ERR_ROFS)
        } else {
            Ok(())
        }
    }

    /// The folder that a call wants to change.
    fn changing(&self, disk: &impl Held, dir: Handle) -> Res<Found> {
        let found = self.at(disk, dir)?;
        self.check_folder_writable(found.folder)?;
        self.will_change(disk, dir, identity(&found.stat).dev, None);
        Ok(found)
    }

    pub fn set_attributes(&self, handle: Handle, new: &sattr3) -> Res<fattr3> {
        lock(&self.verifiers).remove(&handle);
        {
            let disk = self.read_disk();
            let found = self.changing(&disk, handle)?;
            // To anyone else, the submitter couldn't either.
            let is_mine = found.stat.stx_uid == self.common.me.0;
            if matches!(new.uid, set_uid3::Some(uid) if uid != self.common.job().0 || !is_mine)
                || matches!(new.gid, set_gid3::Some(gid) if gid != self.common.job().1)
            {
                return Err(nfsstat3::NFS3ERR_PERM);
            }
            if matches!(new.gid, set_gid3::Some(_)) && found.stat.stx_gid != self.common.me.1 {
                let group = Some(Gid::from_raw(self.common.me.1));
                rustix::fs::chownat(&found.fd, "", None, group, AtFlags::EMPTY_PATH)
                    .map_err(status)?;
            }
        }
        if let set_size3::Some(size) = new.size {
            rustix::fs::ftruncate(self.data(handle, true)?, size).map_err(status)?;
        }
        let disk = self.write_disk();
        let found = self.at(&disk, handle)?;
        if let set_mode3::Some(mode) = new.mode {
            let mode = Mode::from_raw_mode(mode & 0o7777);
            rustix::fs::chmod(found.path(), mode).map_err(status)?;
        }
        let special = |tv_nsec| Timespec { tv_sec: 0, tv_nsec };
        let given = |time: &nfstime3| Timespec {
            tv_sec: time.seconds.into(),
            tv_nsec: time.nseconds.into(),
        };
        let times = Timestamps {
            last_access: match &new.atime {
                set_atime::DONT_CHANGE => special(UTIME_OMIT),
                set_atime::SET_TO_SERVER_TIME => special(UTIME_NOW),
                set_atime::SET_TO_CLIENT_TIME(time) => given(time),
            },
            last_modification: match &new.mtime {
                set_mtime::DONT_CHANGE => special(UTIME_OMIT),
                set_mtime::SET_TO_SERVER_TIME => special(UTIME_NOW),
                set_mtime::SET_TO_CLIENT_TIME(time) => given(time),
            },
        };
        if !matches!(
            (&new.atime, &new.mtime),
            (set_atime::DONT_CHANGE, set_mtime::DONT_CHANGE)
        ) {
            rustix::fs::utimensat(CWD, found.path(), &times, AtFlags::empty()).map_err(status)?;
        }
        let stat = stat(&found.fd).map_err(status)?;
        Ok(self.attributes(found.folder, &stat))
    }

    fn look_up(&self, dir: Handle, name: &[u8]) -> Res<(Handle, Statx)> {
        check_name(name)?;
        let disk = self.read_disk();
        let found = self.at(&disk, dir)?;
        let stat = stat_at(&found.fd, name, AtFlags::empty()).map_err(status)?;
        Ok((self.handle(dir, name, &stat)?, stat))
    }

    /// Makes a new, empty file. `None` if the name is taken.
    fn make(&self, dir: Handle, name: &[u8], verifier: Option<createverf3>) -> Res<Option<Handle>> {
        check_name(name)?;
        let disk = self.read_disk();
        let found = self.changing(&disk, dir)?;
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        // The mode follows, without the submitter's umask: the job's own is in it already.
        let fd = match rustix::fs::openat(&found.fd, name, flags, Mode::RUSR | Mode::WUSR) {
            Err(Errno::EXIST) => return Ok(None),
            fd => Arc::new(fd.map_err(status)?),
        };
        let handle = self.handle(dir, name, &stat(&fd).map_err(status)?)?;
        if let Some(verifier) = verifier {
            lock(&self.verifiers).insert(handle, verifier);
        }
        let mut open = lock(&self.open);
        open.insert(handle, true, &fd);
        open.insert(handle, false, &fd);
        Ok(Some(handle))
    }

    fn remove_name(&self, dir: Handle, name: &[u8], flags: AtFlags) -> Res<()> {
        check_name(name)?;
        let disk = self.read_disk();
        let found = self.changing(&disk, dir)?;
        let stat = stat_at(&found.fd, name, AtFlags::empty()).map_err(status)?;
        rustix::fs::unlinkat(&found.fd, name, flags).map_err(status)?;
        self.forget(dir, name, identity(&stat));
        self.forget_silly(dir, name);
        Ok(())
    }

    fn forget_silly(&self, dir: Handle, name: &[u8]) {
        let mut silly = lock(&self.silly);
        if let Some(names) = silly.get_mut(&dir) {
            names.remove(name);
            if names.is_empty() {
                silly.remove(&dir);
            }
        }
    }

    fn rename_name(&self, from: (Handle, &[u8]), to: (Handle, &[u8])) -> Res<()> {
        check_name(from.1)?;
        check_name(to.1)?;
        // No other call may see the new name on the disk and the old one in the table, or it would find its file stale.
        let disk = self.write_disk();
        let (from_dir, to_dir) = (self.changing(&disk, from.0)?, self.changing(&disk, to.0)?);
        if from_dir.folder != to_dir.folder {
            return Err(nfsstat3::NFS3ERR_XDEV);
        }
        let file = stat_at(&from_dir.fd, from.1, AtFlags::empty()).map_err(status)?;
        let file = identity(&file);
        let replaced = stat_at(&to_dir.fd, to.1, AtFlags::empty())
            .ok()
            .map(|stat| identity(&stat));
        rustix::fs::renameat(&from_dir.fd, from.1, &to_dir.fd, to.1).map_err(status)?;
        if replaced == Some(file) {
            // Two names of one file: nothing happens, and both stay.
            return Ok(());
        }
        if let Some(replaced) = replaced {
            self.forget(to.0, to.1, replaced);
        }
        lock(&self.table).rename(from, to, file);
        self.forget_silly(from.0, from.1);
        if to.1.starts_with(SILLY) && !from.1.starts_with(SILLY) {
            let mut silly = lock(&self.silly);
            silly.entry(to.0).or_default().insert(to.1.to_vec(), file);
        }
        Ok(())
    }

    pub fn read_data(&self, handle: Handle, offset: u64, count: u32) -> Res<(Bytes, bool)> {
        let fd = self.data(handle, false)?;
        let mut data = vec![0; count as usize];
        let mut length = 0;
        while length < data.len() {
            match rustix::io::pread(&fd, &mut data[length..], offset + length as u64) {
                Ok(0) => break,
                Ok(n) => length += n,
                Err(Errno::INTR) => {}
                Err(err) => return Err(status(err)),
            }
        }
        data.truncate(length);
        let size = stat(&fd).map_err(status)?.stx_size;
        Ok((data.into(), offset + length as u64 >= size))
    }

    pub fn write_data(&self, handle: Handle, offset: u64, data: &[u8]) -> Res<fattr3> {
        let folder = lock(&self.table)
            .folder(handle)
            .ok_or(nfsstat3::NFS3ERR_STALE)?;
        self.check_folder_writable(folder)?;
        let fd = self.data(handle, true)?;
        let dev = identity(&stat(&fd).map_err(status)?).dev;
        self.will_change(&self.read_disk(), handle, dev, Some(&fd));
        self.common.reached("write");
        let mut length = 0;
        while length < data.len() {
            match rustix::io::pwrite(&fd, &data[length..], offset + length as u64) {
                Ok(0) => return Err(nfsstat3::NFS3ERR_IO),
                Ok(n) => length += n,
                Err(Errno::INTR) => {}
                Err(err) => return Err(status(err)),
            }
        }
        let _disk = self.read_disk();
        Ok(self.attributes(folder, &stat(&fd).map_err(status)?))
    }

    pub fn sync(&self) -> io::Result<()> {
        let changed = lock(&self.table).take_changed();
        let forgot = self.forgot_changes.swap(false, Ordering::Relaxed);
        let systems = std::mem::take(&mut *lock(&self.changed_systems));
        if forgot || changed.len() > SYNC_EACH {
            for fd in systems.values() {
                rustix::fs::syncfs(fd)?;
            }
            return Ok(());
        }
        for handle in changed {
            match self.sync_one(handle) {
                // Deleted since, by the job or by the submitter.
                Ok(()) | Err(nfsstat3::NFS3ERR_STALE) => {}
                Err(err) => return Err(to_io(err)),
            }
        }
        Ok(())
    }

    fn sync_one(&self, handle: Handle) -> Res<()> {
        let found = self.at(&self.read_disk(), handle)?;
        let fd = match found.kind() {
            FileType::RegularFile => self.data(handle, false)?,
            FileType::Directory => {
                let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
                match rustix::fs::open(found.path(), flags, Mode::empty()) {
                    Ok(fd) => Arc::new(fd),
                    // One that the submitter can't read. What is in it is synced by itself.
                    Err(Errno::ACCESS) => return Ok(()),
                    Err(err) => return Err(status(err)),
                }
            }
            _ => return Ok(()),
        };
        rustix::fs::fsync(fd).map_err(status)
    }

    pub fn clean_up(&self) {
        let silly = std::mem::take(&mut *lock(&self.silly));
        let disk = self.read_disk();
        for (dir, names) in silly {
            let Ok(found) = self.at(&disk, dir) else {
                continue;
            };
            for (name, file) in names {
                let there = stat_at(&found.fd, &name, AtFlags::empty());
                if there.is_ok_and(|stat| identity(&stat) == file) {
                    match rustix::fs::unlinkat(&found.fd, &*name, AtFlags::empty()) {
                        Ok(()) => self.forget(dir, &name, file),
                        Err(err) => debug!("a .nfs file stays: {err}"),
                    }
                }
            }
        }
    }

    pub fn list(&self, dir: Handle, cookie: u64, with_handles: bool) -> Res<Listing<'_>> {
        let found = self.at(&self.read_disk(), dir)?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let fd = rustix::fs::open(found.path(), flags, Mode::empty()).map_err(status)?;
        if cookie != 0 {
            rustix::fs::seek(&fd, SeekFrom::Start(cookie)).map_err(status)?;
        }
        Ok(Listing {
            tree: self,
            dir,
            folder: found.folder,
            own_id: self.file_id(found.folder, identity(&found.stat)),
            is_root: self.roots.contains(&dir),
            with_handles,
            fd,
            entries: VecDeque::new(),
        })
    }
}

/// A folder that is being listed. Cookies are the file system's own positions, so they stay valid while it changes.
pub(super) struct Listing<'a> {
    tree: &'a Disks,
    dir: Handle,
    folder: u16,
    own_id: u64,
    is_root: bool,
    with_handles: bool,
    fd: OwnedFd,
    /// Name, the cookie after it, inode number.
    entries: VecDeque<(Vec<u8>, u64, u64)>,
}

impl Listing<'_> {
    fn fill(&mut self) -> Res<()> {
        let mut buffer = [MaybeUninit::uninit(); 8 << 10];
        let mut dir = RawDir::new(&self.fd, &mut buffer);
        while let Some(entry) = dir.next() {
            let entry = entry.map_err(status)?;
            self.entries.push_back((
                entry.file_name().to_bytes().to_vec(),
                entry.next_entry_cookie(),
                entry.ino(),
            ));
            if dir.is_buffer_empty() {
                break;
            }
        }
        Ok(())
    }

    pub fn next_entry(&mut self) -> Res<Option<DirEntryPlus<Handle>>> {
        loop {
            if self.entries.is_empty() {
                self.fill()?;
            }
            let Some((name, cookie, ino)) = self.entries.pop_front() else {
                return Ok(None);
            };
            let mut entry = DirEntryPlus {
                fileid: ino,
                name: filename3::from(name.clone()),
                cookie,
                name_attributes: None,
                name_handle: None,
            };
            if name == b"." || name == b".." && self.is_root {
                entry.fileid = self.own_id;
            } else if self.with_handles && name != b".." {
                let _disk = self.tree.read_disk();
                let Ok(stat) = stat_at(&self.fd, &name, AtFlags::empty()) else {
                    continue; // deleted meanwhile
                };
                let attributes = self.tree.attributes(self.folder, &stat);
                entry.fileid = attributes.fileid;
                entry.name_attributes = Some(attributes);
                entry.name_handle = Some(self.tree.handle(self.dir, &name, &stat)?);
            }
            return Ok(Some(entry));
        }
    }
}

/// The calls, each on a thread that may block.
impl Disks {
    pub fn lookup(&self, dir: Handle, name: &[u8]) -> Res<Handle> {
        match name {
            b"." => Ok(dir),
            // Of a folder's root, that is the root itself.
            b".." => lock(&self.table).parent(dir).ok_or(nfsstat3::NFS3ERR_STALE),
            name => Ok(self.look_up(dir, name)?.0),
        }
    }

    pub fn access(&self, handle: Handle, wanted: u32) -> Res<u32> {
        // The mode counts here, so not while it is changed for a moment.
        let disk = self.read_disk();
        let found = self.at(&disk, handle)?;
        let (path, read_only) = (found.path(), self.folder(found.folder).read_only);
        let mut granted = 0;
        for (bits, access) in [
            (ACCESS3_READ, Access::READ_OK),
            (ACCESS3_LOOKUP | ACCESS3_EXECUTE, Access::EXEC_OK),
            (
                ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_DELETE,
                Access::WRITE_OK,
            ),
        ] {
            if wanted & bits != 0
                && !(read_only && access == Access::WRITE_OK)
                && rustix::fs::accessat(CWD, &path, access, AtFlags::EACCESS).is_ok()
            {
                granted |= bits;
            }
        }
        Ok(granted & wanted)
    }

    pub fn space(&self, handle: Handle) -> Res<Space> {
        let found = self.at(&self.read_disk(), handle)?;
        let stat = rustix::fs::fstatvfs(&found.fd).map_err(status)?;
        Ok(Space {
            total_bytes: stat.f_blocks.saturating_mul(stat.f_frsize),
            free_bytes: stat.f_bfree.saturating_mul(stat.f_frsize),
            available_bytes: stat.f_bavail.saturating_mul(stat.f_frsize),
            total_files: stat.f_files,
            free_files: stat.f_ffree,
            available_files: stat.f_favail,
        })
    }

    pub fn readlink(&self, handle: Handle) -> Res<Vec<u8>> {
        let found = self.at(&self.read_disk(), handle)?;
        if found.kind() != FileType::Symlink {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let target = rustix::fs::readlinkat(&found.fd, "", Vec::new()).map_err(status)?;
        Ok(target.into_bytes())
    }

    pub fn check_writable(&self, handle: Handle) -> Res<()> {
        let folder = lock(&self.table).folder(handle);
        self.check_folder_writable(folder.ok_or(nfsstat3::NFS3ERR_STALE)?)
    }

    pub fn create(
        &self,
        dir: Handle,
        name: &[u8],
        new: &sattr3,
        guarded: bool,
    ) -> Res<(Handle, fattr3)> {
        if let Some(handle) = self.make(dir, name, None)? {
            return Ok((handle, self.set_attributes(handle, new)?));
        }
        let (handle, stat) = self.look_up(dir, name)?;
        if guarded || FileType::from_raw_mode(stat.stx_mode.into()) != FileType::RegularFile {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        let attributes = match &new.size {
            set_size3::None => self.get_attributes(handle)?,
            size => self.set_attributes(
                handle,
                &sattr3 {
                    size: *size,
                    ..sattr3::default()
                },
            )?,
        };
        Ok((handle, attributes))
    }

    pub fn create_exclusive(&self, dir: Handle, name: &[u8], verifier: createverf3) -> Res<Handle> {
        if let Some(handle) = self.make(dir, name, Some(verifier))? {
            return Ok(handle);
        }
        let (handle, _) = self.look_up(dir, name)?;
        if lock(&self.verifiers).get(&handle) == Some(&verifier) {
            Ok(handle)
        } else {
            Err(nfsstat3::NFS3ERR_EXIST)
        }
    }

    pub fn mkdir(&self, dir: Handle, name: &[u8], new: &sattr3) -> Res<(Handle, fattr3)> {
        check_name(name)?;
        {
            let disk = self.read_disk();
            let found = self.changing(&disk, dir)?;
            rustix::fs::mkdirat(&found.fd, name, Mode::RWXU).map_err(status)?;
        }
        let (handle, _) = self.look_up(dir, name)?;
        Ok((handle, self.set_attributes(handle, new)?))
    }

    pub fn remove(&self, dir: Handle, name: &[u8], is_rmdir: bool) -> Res<()> {
        let flags = if is_rmdir {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        self.remove_name(dir, name, flags)
    }

    pub fn rename(&self, from: (Handle, &[u8]), to: (Handle, &[u8])) -> Res<()> {
        self.rename_name(from, to)
    }

    pub fn symlink(&self, dir: Handle, name: &[u8], target: &[u8]) -> Res<(Handle, fattr3)> {
        check_name(name)?;
        let disk = self.read_disk();
        let found = self.changing(&disk, dir)?;
        rustix::fs::symlinkat(target, &found.fd, name).map_err(status)?;
        let stat = stat_at(&found.fd, name, AtFlags::empty()).map_err(status)?;
        let handle = self.handle(dir, name, &stat)?;
        Ok((handle, self.attributes(found.folder, &stat)))
    }
}
