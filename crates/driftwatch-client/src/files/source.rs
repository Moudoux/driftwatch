//! Files whose data comes from a function of the app, such as one that decrypts. It may be slow, never return or panic, and none of
//! that may reach the job's other calls, the app's runtime or the end of the app. So it runs on threads of its own, which nobody
//! waits for longer than [`LIMIT`].

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use driftwatch_nfs::nfs3_types::nfs3::nfsstat3;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};
use tracing::{debug, warn};

use super::common::Res;

/// How long one READ may take, before the job gets an I/O error.
pub(super) const LIMIT: Duration = Duration::from_secs(60);
/// Reads of one file at once. The kernel asks for up to 1 MiB each time.
const EACH_FILE: usize = 4;
/// Reads at once of all such files of a job, and so its threads.
const EACH_JOB: usize = 32;
/// A thread without work ends after this.
const IDLE: Duration = Duration::from_secs(10);

pub(super) type ReadAt = dyn Fn(u64, &mut [u8]) -> io::Result<usize> + Send + Sync;

pub(super) struct Source {
    pub size: u64,
    read: Box<ReadAt>,
    places: Places,
}

impl Source {
    pub fn new(size: u64, read: Box<ReadAt>) -> Self {
        Self {
            size,
            read,
            places: Places::new(EACH_FILE),
        }
    }

    /// Fills the buffer, or fails: the job never gets less than it asked for without an error. `given_up` is asked between two calls.
    fn fill(&self, offset: u64, buf: &mut [u8], given_up: impl Fn() -> bool) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            if given_up() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let left = buf.len() - done;
            match (self.read)(offset + done as u64, &mut buf[done..]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) if n > left => return Err(io::ErrorKind::InvalidData.into()),
                Ok(n) => done += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

/// How many may do something at once. Those that take too long keep their place, since they still do it. If all of them do,
/// nobody waits for a place any more.
struct Places {
    all: usize,
    free: Arc<Semaphore>,
    late: Arc<watch::Sender<usize>>,
}

struct Place {
    _permit: OwnedSemaphorePermit,
    late: Arc<watch::Sender<usize>>,
    is_late: bool,
}

impl Places {
    fn new(all: usize) -> Self {
        Self {
            all,
            free: Arc::new(Semaphore::new(all)),
            late: Arc::new(watch::Sender::new(0)),
        }
    }

    /// `None` if only calls that take too long are in the way.
    async fn take(&self) -> Option<Place> {
        let mut late = self.late.subscribe();
        tokio::select! {
            biased;
            permit = Arc::clone(&self.free).acquire_owned() => Some(Place {
                _permit: permit.ok()?,
                late: Arc::clone(&self.late),
                is_late: false,
            }),
            _ = late.wait_for(|late| *late >= self.all) => None,
        }
    }
}

impl Place {
    fn takes_too_long(&mut self) {
        self.is_late = true;
        self.late.send_modify(|late| *late += 1);
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if self.is_late {
            self.late.send_modify(|late| *late -= 1);
        }
    }
}

/// Where the functions of one job run.
pub(super) struct Readers {
    places: Places,
    threads: Arc<Threads>,
    limit: Duration,
}

/// Data on its way to the worker. It keeps its place until it is sent, so that there is never more of it than for all places.
struct Sent {
    data: Vec<u8>,
    _place: Arc<Mutex<Place>>,
}

impl AsRef<[u8]> for Sent {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Readers {
    pub fn new(limit: Duration) -> Self {
        Self {
            places: Places::new(EACH_JOB),
            threads: Arc::default(),
            limit,
        }
    }

    /// As [`NfsReadFileSystem::read`](driftwatch_nfs::vfs::NfsReadFileSystem::read). Dropping it gives up on the answer, and a
    /// function that runs still runs to its end.
    pub async fn read(&self, source: &Arc<Source>, offset: u64, count: u32) -> Res<(Bytes, bool)> {
        let length = source.size.saturating_sub(offset).min(count.into());
        if length == 0 {
            return Ok((Bytes::new(), true));
        }
        let eof = offset + length >= source.size;
        let places = async {
            // First the file's: those that wait for a slow one must not take the places of the job.
            let file = source.places.take().await?;
            Some((file, self.places.take().await?))
        };
        let Some((file, job)) = places.await else {
            debug!("an app's read function for a job's file is stuck, so the file can't be read");
            return Err(nfsstat3::NFS3ERR_IO);
        };
        // Both the thread and this hold them: whoever is there longer.
        let (file, job) = (Arc::new(Mutex::new(file)), Arc::new(Mutex::new(job)));
        let held = (Arc::clone(&file), Arc::clone(&job));
        let (answer, mut answered) = oneshot::channel();
        let from = Arc::clone(source);
        let started = self.threads.run(Box::new(move || {
            let mut data = vec![0; length as usize];
            let given_up = || answer.is_closed();
            let filled = catch_unwind(AssertUnwindSafe(|| from.fill(offset, &mut data, given_up)));
            let filled = filled.unwrap_or_else(|_| Err(io::Error::other("it panicked")));
            drop(held);
            let _ = answer.send(filled.map(|()| data));
        }));
        if let Err(err) = started {
            warn!("no thread for an app's read function: {err}");
            return Err(nfsstat3::NFS3ERR_IO);
        }
        // A task of its own: also if the stream breaks meanwhile, a function that never returns has to be known as one.
        let limit = self.limit;
        let watched = tokio::spawn(async move {
            let Ok(filled) = tokio::time::timeout(limit, &mut answered).await else {
                for place in [&file, &job] {
                    lock(place).takes_too_long();
                }
                warn!("an app's read function for a job's file took too long");
                return None;
            };
            match filled.ok()? {
                Ok(data) => Some(Bytes::from_owner(Sent { data, _place: job })),
                // Only its kind: the app's own text could have anything in it.
                Err(err) => {
                    debug!(
                        "an app's read function for a job's file failed: {:?}",
                        err.kind()
                    );
                    None
                }
            }
        });
        match watched.await {
            Ok(Some(data)) => Ok((data, eof)),
            _ => Err(nfsstat3::NFS3ERR_IO),
        }
    }
}

type Task = Box<dyn FnOnce() + Send>;

/// Threads outside of the app's runtime: that one waits for its own when it ends. There are as many as tasks at once.
#[derive(Default)]
struct Threads {
    idle: Mutex<Idle>,
}

#[derive(Default)]
struct Idle {
    /// The number of the last thread.
    last: u64,
    threads: Vec<(u64, Sender<Task>)>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Threads {
    fn run(self: &Arc<Self>, task: Task) -> io::Result<()> {
        let (id, idle) = {
            let mut idle = lock(&self.idle);
            idle.last += 1;
            (idle.last, idle.threads.pop())
        };
        let task = match idle {
            // It takes the task, or has just panicked, which no task lets it do.
            Some((_, thread)) => match thread.send(task) {
                Ok(()) => return Ok(()),
                Err(back) => back.0,
            },
            None => task,
        };
        let threads = Arc::clone(self);
        std::thread::Builder::new()
            .name("driftwatch-read".into())
            .spawn(move || threads.work(id, task))
            .map(drop)
    }

    fn work(&self, id: u64, mut task: Task) {
        let (sender, tasks) = channel();
        loop {
            task();
            lock(&self.idle).threads.push((id, sender.clone()));
            task = match tasks.recv_timeout(IDLE) {
                Ok(task) => task,
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    let mut idle = lock(&self.idle);
                    let before = idle.threads.len();
                    idle.threads.retain(|(other, _)| *other != id);
                    if idle.threads.len() < before {
                        return;
                    }
                    drop(idle);
                    // Somebody has just taken it out, and the task is on its way.
                    match tasks.recv() {
                        Ok(task) => task,
                        Err(_) => return,
                    }
                }
            };
        }
    }
}
