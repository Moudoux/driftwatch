//! Runs a container on another machine, through Driftwatch, with this program's own files. See docs/JOBS.md.
//!
//! ```no_run
//! # use std::time::Duration;
//! # use driftwatch_client::{Client, Files};
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let client = Client::from_env()?;
//! let mut job = client
//!     .job("ghcr.io/example/worker:1")
//!     .on("desktop")
//!     .args(["process", "/in", "/out"])
//!     .mount("/in", Files::dir("/data/in").read_only())
//!     .mount("/out", Files::dir("/data/out"))
//!     .timeout(Duration::from_secs(3600))
//!     .submit()
//!     .await?;
//! while let Some(event) = job.next().await {
//!     println!("{event:?}");
//! }
//! let exit = job.wait().await?;
//! assert!(exit.success());
//! # Ok(())
//! # }
//! ```
//!
//! The job works on the files live, so they are served from here until it ends. It survives broken connections and updates
//! of Driftwatch, but not the end of this process. It needs a tokio runtime with its drivers for time and I/O.

#[cfg(not(target_os = "linux"))]
compile_error!("driftwatch-client needs Linux: it stays inside a folder with openat2");

mod connect;
mod files;
mod job;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub use driftwatch_proto::key::KeyInfo;
pub use driftwatch_proto::{LogStream, Network, Reason, State};
pub use files::Files;
pub use job::{Event, Job};

use driftwatch_proto::{Mount, Secret, Submit, User, VERSION};

use connect::Server;
use files::OpenFiles;

/// What may change with any version, until an app has used it: files that are only in memory, or encrypted on the disk.
pub mod unstable {
    pub use crate::files::memory::{Entry, Kind, Memory, Reader, Writer};
}

/// The file server without a control stream, for tests that bring their own streams. Not part of the library's interface.
#[doc(hidden)]
pub mod serve {
    pub use crate::files::{FileServer, OpenFiles, Worker};
}

/// Why a job couldn't be submitted, or why nobody knows how it ended. None of them quotes a key or a variable.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// It isn't a job key, or is from a newer version.
    BadKey,
    /// There is none in the environment, or it can't be read.
    NoKey(String),
    /// The key was revoked, or never existed.
    KeyRefused,
    /// A folder can't be opened.
    Files(String),
    /// Driftwatch didn't take the job.
    Refused { reason: Reason, message: String },
    /// Driftwatch can't be reached, or couldn't be for too long.
    Connection(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadKey => write!(f, "{}", driftwatch_proto::key::BadKey),
            Self::NoKey(why) => write!(f, "no job key: {why}"),
            Self::KeyRefused => f.write_str("Driftwatch doesn't accept this job key (any more)"),
            Self::Files(why) => write!(f, "a folder of the job can't be opened: {why}"),
            Self::Refused { reason, message } => {
                write!(f, "Driftwatch refused the job ({reason:?}): {message}")
            }
            Self::Connection(why) => write!(f, "no connection to Driftwatch: {why}"),
        }
    }
}

impl std::error::Error for Error {}

/// How a job ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exit {
    /// [`State::Done`] if the container ended by itself and every write it made is on this machine's disk, or in its
    /// [`Memory`](unstable::Memory).
    pub state: State,
    /// The container's own exit code.
    pub code: Option<i64>,
    /// Why it isn't `Done`, for programs. `message` says it for people.
    pub reason: Option<Reason>,
    pub message: Option<String>,
    /// The last lines of the log may be missing. Never set for a job that was cancelled: its log ends where it was stopped.
    pub log_incomplete: bool,
}

impl Exit {
    /// It ended by itself with 0, and all of its writes are there.
    pub fn success(&self) -> bool {
        self.state == State::Done && self.code == Some(0)
    }
}

/// Driftwatch, as a job key names it.
#[derive(Clone)]
pub struct Client(Arc<Server>);

impl Client {
    pub fn new(key: &str) -> Result<Self, Error> {
        Ok(Self(Arc::new(Server::new(key)?)))
    }

    /// The key from `DRIFTWATCH_JOB_KEY`, or from the file that `DRIFTWATCH_JOB_KEY_FILE` names.
    pub fn from_env() -> Result<Self, Error> {
        let var = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let key = match (var("DRIFTWATCH_JOB_KEY"), var("DRIFTWATCH_JOB_KEY_FILE")) {
            (Some(_), Some(_)) => {
                let both = "set DRIFTWATCH_JOB_KEY or DRIFTWATCH_JOB_KEY_FILE, not both";
                return Err(Error::NoKey(both.into()));
            }
            (Some(key), None) => key,
            (None, Some(path)) => std::fs::read_to_string(&path)
                .map_err(|e| Error::NoKey(format!("read {path}: {e}")))?,
            (None, None) => {
                let none = "DRIFTWATCH_JOB_KEY and DRIFTWATCH_JOB_KEY_FILE aren't set";
                return Err(Error::NoKey(none.into()));
            }
        };
        Self::new(&key)
    }

    /// Asks Driftwatch what the key is good for. It tries once.
    pub async fn key(&self) -> Result<KeyInfo, Error> {
        self.0.key().await
    }

    /// A job from this image, with its tag or digest. It runs as this process's user, unless it is told to
    /// [use the image's](JobBuilder::image_user).
    pub fn job(&self, image: impl Into<String>) -> JobBuilder {
        JobBuilder {
            server: Arc::clone(&self.0),
            submit: Submit {
                version: VERSION,
                machine: String::new(),
                image: image.into(),
                args: vec![],
                env_names: vec![],
                workdir: None,
                user: User::Ids {
                    uid: rustix::process::geteuid().as_raw(),
                    gid: rustix::process::getegid().as_raw(),
                },
                mounts: vec![],
                scratch: vec![],
                network: Network::default(),
                cpus: None,
                memory_mb: None,
                start_within: None,
                timeout: None,
            },
            env: BTreeMap::new(),
            files: vec![],
            answers: None,
        }
    }
}

#[must_use = "it does nothing until it is submitted"]
pub struct JobBuilder {
    server: Arc<Server>,
    submit: Submit,
    env: BTreeMap<String, Secret>,
    files: Vec<Files>,
    answers: Option<usize>,
}

impl JobBuilder {
    /// The machine's id in Driftwatch. Required.
    pub fn on(mut self, machine: impl Into<String>) -> Self {
        self.submit.machine = machine.into();
        self
    }

    /// The image's own command without them. Driftwatch stores them until the job runs, so secrets belong in
    /// [`env`](Self::env).
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.submit.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Driftwatch stores only its name.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), Secret(value.into()));
        self
    }

    /// Runs as the user that the image names, or as root if it names none, instead of this process's uid and gid. It can use
    /// the same files as otherwise: they look like its own, and new ones belong to this process's user.
    ///
    /// Jobs have no capabilities, so an image that starts as root and then switches to another user doesn't work with this. Many
    /// don't switch if they aren't started as root.
    pub fn image_user(mut self) -> Self {
        self.submit.user = User::Image;
        self
    }

    pub fn workdir(mut self, path: impl Into<String>) -> Self {
        self.submit.workdir = Some(path.into());
        self
    }

    /// Files of this machine at `target` in the container. No mount can be inside another one.
    pub fn mount(mut self, target: impl Into<String>, files: Files) -> Self {
        self.submit.mounts.push(Mount {
            target: target.into(),
            read_only: files.is_read_only(),
        });
        self.files.push(files);
        self
    }

    /// An empty folder on the worker's own disk, deleted with the job: for builds and temporary files.
    pub fn scratch(mut self, target: impl Into<String>) -> Self {
        self.submit.scratch.push(target.into());
        self
    }

    /// The internet, but no private address, if this isn't called.
    pub fn network(mut self, network: Network) -> Self {
        self.submit.network = network;
        self
    }

    pub fn cpus(mut self, cpus: f64) -> Self {
        self.submit.cpus = Some(cpus);
        self
    }

    pub fn memory_mb(mut self, memory_mb: u64) -> Self {
        self.submit.memory_mb = Some(memory_mb);
        self
    }

    /// How long it may wait for its start: an hour if this isn't called.
    pub fn start_within(mut self, time: Duration) -> Self {
        self.submit.start_within = Some(time.as_secs().max(1));
        self
    }

    /// How long it may run: 24 hours if this isn't called.
    pub fn timeout(mut self, time: Duration) -> Self {
        self.submit.timeout = Some(time.as_secs().max(1));
        self
    }

    /// For tests: see [`OpenFiles::serve_keeping`](serve::OpenFiles::serve_keeping).
    #[doc(hidden)]
    pub fn keep_answers(mut self, answers: usize) -> Self {
        self.answers = Some(answers);
        self
    }

    /// Opens the folders and hands the job over. It is accepted then, and may have to wait for its start.
    pub async fn submit(mut self) -> Result<Job, Error> {
        let files = OpenFiles::open(&self.files).map_err(|e| Error::Files(e.to_string()))?;
        self.submit.env_names = self.env.keys().cloned().collect();
        job::submit(self.server, self.submit, self.env, files, self.answers).await
    }
}
