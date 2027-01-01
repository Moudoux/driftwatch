//! The submitter's side of a job's mounts: an NFS server for the folders of one job, in the submitter's own process.

mod common;
mod folder;
pub(crate) mod memory;
mod mounts;
mod open;
mod source;
mod table;
#[cfg(test)]
mod tests;

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use driftwatch_nfs::{KEPT_ANSWERS, Server};
use tokio::io::{AsyncRead, AsyncWrite};

use folder::Folder;
use memory::Memory;
use mounts::Mounts;

/// At most this many handles. Then the least used ones go, and the worker's kernel looks them up again.
const MAX_HANDLES: usize = 1_000_000;

/// Files kept open. 1,024 descriptors is a common limit for a whole process.
const MAX_OPEN_FILES: usize = 256;

/// Files that a job works on, live.
#[derive(Clone, Debug)]
pub struct Files {
    from: From,
    read_only: bool,
}

#[derive(Clone, Debug)]
enum From {
    Folder(PathBuf),
    Memory(Memory),
}

impl Files {
    /// A folder with everything below it. The job reads and changes it with this process's rights, and can't leave it.
    ///
    /// The mode of files that belong to this process's user doesn't stop the job from using a file it has open, as on a
    /// local disk, unless the folder is [`read_only`](Self::read_only). What it may open goes by the mode.
    pub fn dir(path: impl Into<PathBuf>) -> Self {
        Self {
            from: From::Folder(path.into()),
            read_only: false,
        }
    }

    /// A folder that is only in memory, with files that the app made or that come from a function of it. See
    /// [`Memory`](crate::unstable::Memory), which isn't stable yet.
    pub fn memory(memory: &Memory) -> Self {
        Self {
            from: From::Memory(memory.clone()),
            read_only: false,
        }
    }

    /// The job can't change anything in it.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only
    }
}

/// The folders of a job, opened when it is submitted. What happens to their paths after that doesn't matter.
pub struct OpenFiles(Vec<Opened>);

enum Opened {
    Disk(Folder),
    Memory { memory: Memory, read_only: bool },
}

/// What the library learns about the worker when the job starts, from the first `open`.
#[derive(Clone)]
pub struct Worker {
    /// What its Docker adds to the ids in containers.
    pub id_shift: u32,
    /// Folder `n` is exported at `<export_path>/<n>`. A secret of the job.
    pub export_path: String,
    /// The job runs as the image's own user, which nobody knows before its first call. Otherwise it has this process's ids.
    pub image_user: bool,
}

#[derive(Clone, Copy)]
struct Limits {
    handles: usize,
    open_files: usize,
    answers: usize,
    /// How long a read function of the app may take.
    read_function: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            handles: MAX_HANDLES,
            open_files: MAX_OPEN_FILES,
            answers: KEPT_ANSWERS,
            read_function: source::LIMIT,
        }
    }
}

impl OpenFiles {
    pub fn open(files: &[Files]) -> io::Result<Self> {
        files
            .iter()
            .map(|files| {
                let read_only = files.read_only;
                let path = match &files.from {
                    From::Folder(path) => path,
                    From::Memory(memory) => {
                        let memory = memory.clone();
                        return Ok(Opened::Memory { memory, read_only });
                    }
                };
                Folder::open(path, read_only)
                    .map(Opened::Disk)
                    .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))
            })
            .collect::<io::Result<_>>()
            .map(Self)
    }

    /// The server for these folders. All streams of a job need the same one: it knows the handles and the answers.
    pub fn serve(self, worker: &Worker) -> io::Result<FileServer> {
        self.serve_within(worker, Limits::default())
    }

    /// With another number of stored answers. With 0, a repeated call runs again: tests have to show what that breaks.
    pub fn serve_keeping(self, worker: &Worker, answers: usize) -> io::Result<FileServer> {
        let limits = Limits {
            answers,
            ..Limits::default()
        };
        self.serve_within(worker, limits)
    }

    fn serve_within(self, worker: &Worker, limits: Limits) -> io::Result<FileServer> {
        let mounts = Arc::new(Mounts::new(self.0, worker, limits)?);
        Ok(FileServer {
            server: Server::new(Arc::clone(&mounts), limits.answers),
            mounts,
        })
    }
}

/// Serves a job's folders over any number of streams.
#[derive(Clone)]
pub struct FileServer {
    mounts: Arc<Mounts>,
    server: Server<Mounts>,
}

impl FileServer {
    /// Serves one stream until it ends. Calls that were received run to their end, whatever happens to the stream.
    pub async fn stream(&self, stream: impl AsyncRead + AsyncWrite) -> anyhow::Result<()> {
        self.server.serve(stream).await
    }

    /// Writes what the job changed to disk, once all its writes have arrived. Not for each COMMIT: a local `close` doesn't
    /// do so either.
    pub async fn sync(&self) -> io::Result<()> {
        let mounts = Arc::clone(&self.mounts);
        tokio::task::spawn_blocking(move || mounts.sync()).await?
    }

    /// Waits for the calls that still run, once every stream has ended. After that, nothing is written any more. Not for read
    /// functions of the app: they change nothing, and may never return.
    pub async fn finish(&self) {
        self.server.finish().await;
    }

    /// Removes the `.nfs…` files that the job's own kernel made and left behind, once no more calls can come.
    pub async fn clean_up(&self) -> io::Result<()> {
        let mounts = Arc::clone(&self.mounts);
        tokio::task::spawn_blocking(move || mounts.clean_up()).await?;
        Ok(())
    }
}
