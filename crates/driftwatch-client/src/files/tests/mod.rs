//! An NFS client over in-memory streams against real folders. It can do what the kernel does after a broken connection:
//! send the same call again, with the same id, on another stream.

mod client;
mod folders;
mod inside;
mod memory;
mod modes;
mod repeats;
mod sources;
mod users;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use driftwatch_nfs::nfs3_types::nfs3::nfs_fh3;

use self::client::Nfs;
use super::table::random;
use super::{FileServer, Files, Limits, Memory, OpenFiles, Worker};

const SHIFT: u32 = 200_000;
const EXPORT: &str = "/b7c1";

/// A folder on the disk that the build is on, so normally not a tmpfs, which never uses an inode number twice.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let exe = std::env::current_exe().unwrap();
        let path = exe.with_file_name("tmp").join(format!("{:016x}", random()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `in` is the job's folder. `out` is next to it, and the job must never get there.
struct Job {
    temp: TempDir,
    server: FileServer,
    nfs: Nfs,
    root: nfs_fh3,
}

impl Job {
    async fn new() -> Self {
        Self::with(Limits::default(), |dir| vec![Files::dir(dir)]).await
    }

    async fn within(limits: Limits) -> Self {
        Self::with(limits, |dir| vec![Files::dir(dir)]).await
    }

    async fn with(limits: Limits, files: impl FnOnce(PathBuf) -> Vec<Files>) -> Self {
        Self::start(limits, files, false).await
    }

    /// As the image's own user.
    async fn of_the_image() -> Self {
        Self::start(Limits::default(), |dir| vec![Files::dir(dir)], true).await
    }

    async fn start(
        limits: Limits,
        files: impl FnOnce(PathBuf) -> Vec<Files>,
        image_user: bool,
    ) -> Self {
        let temp = TempDir::new();
        for dir in ["in", "out"] {
            std::fs::create_dir(temp.0.join(dir)).unwrap();
        }
        std::fs::write(temp.0.join("out/secret"), "secret").unwrap();
        let files = OpenFiles::open(&files(temp.0.join("in"))).unwrap();
        let worker = Worker {
            id_shift: SHIFT,
            export_path: EXPORT.into(),
            image_user,
        };
        let server = files.serve_within(&worker, limits).unwrap();
        let mut nfs = Nfs::connect(&server);
        if image_user {
            // As Docker mounts it. Any other user would be the image's from now on.
            nfs.uid = Some(0);
        }
        let root = nfs.mount(&format!("{EXPORT}/0")).await.unwrap();
        Self {
            temp,
            server,
            nfs,
            root,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.0.join("in").join(name)
    }

    fn outside(&self) -> PathBuf {
        self.temp.0.join("out")
    }

    fn gate(&self) -> &Gate {
        &self.server.mounts.common.gate
    }
}

/// A test that fails while it holds a call would otherwise never end.
impl Drop for Job {
    fn drop(&mut self) {
        self.gate().open();
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn my_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn my_gid() -> u32 {
    rustix::process::getegid().as_raw()
}

/// Root may open anything, so a test of what the operating system refuses would say nothing.
fn is_root() -> bool {
    my_uid() == 0
}

/// Holds one call before it does anything, like a busy disk.
#[derive(Default)]
pub(super) struct Gate {
    state: Mutex<GateState>,
    opened: Condvar,
}

#[derive(Default)]
struct GateState {
    hold_next: Option<&'static str>,
    held: bool,
    passed: HashMap<String, u32>,
}

impl Gate {
    pub fn pass(&self, call: &str) {
        let mut state = self.state.lock().unwrap();
        *state.passed.entry(call.to_owned()).or_default() += 1;
        if state.hold_next == Some(call) {
            state.hold_next = None;
            state.held = true;
            drop(self.opened.wait_while(state, |state| state.held).unwrap());
        }
    }

    fn hold_next(&self, call: &'static str) {
        self.state.lock().unwrap().hold_next = Some(call);
    }

    async fn is_held(&self) {
        while !self.state.lock().unwrap().held {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn open(&self) {
        let mut state = self.state.lock().unwrap();
        (state.held, state.hold_next) = (false, None);
        drop(state);
        self.opened.notify_all();
    }

    /// How many times a call ran.
    fn passed(&self, call: &str) -> u32 {
        let state = self.state.lock().unwrap();
        state.passed.get(call).copied().unwrap_or(0)
    }
}
