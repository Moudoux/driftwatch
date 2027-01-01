//! The keeper: a small container next to each job that has the same volumes mounted. It opens them before the job starts,
//! and says at the end whether everything that was written has arrived. Only `docker-jobs` starts it, and reads its output.

use std::fs::File;
use std::io;
use std::os::unix::fs::PermissionsExt;

use anyhow::{Context, Result};
use tokio::signal::unix::{SignalKind, signal};

/// Where the keeper has the job's mounts and scratch folders: `<here>/<n>`.
pub const MOUNTS: &str = "/mounts";
pub const SCRATCH: &str = "/scratch";

/// The line that says that every mount is open.
pub const READY: &str = "ready";

/// How it ends if a write was lost. 0 means that all of them have arrived, so nothing else may end with 0.
const UNCONFIRMED: i32 = 3;
const STOPPED: i32 = 4;

/// Returns the exit code.
pub async fn run(mounts: usize, scratch: usize) -> Result<i32> {
    run_in("", mounts, scratch).await
}

async fn run_in(root: &str, mounts: usize, scratch: usize) -> Result<i32> {
    let mut end = signal(SignalKind::user_defined1())?;
    let mut stop = signal(SignalKind::terminate())?;
    for n in 0..scratch {
        // Docker makes them container root's, and the job may be anyone.
        let path = format!("{root}{SCRATCH}/{n}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o1777))
            .with_context(|| format!("scratch folder {n}"))?;
    }
    // `syncfs` returns the errors since the file it is called on was opened.
    let open = (0..mounts)
        .map(|n| File::open(format!("{root}{MOUNTS}/{n}")).with_context(|| format!("mount {n}")))
        .collect::<Result<Vec<_>>>()?;
    println!("{READY}");
    tokio::select! {
        _ = end.recv() => {}
        // Docker shuts down, or somebody stopped it: nothing is known about the writes.
        _ = stop.recv() => return Ok(STOPPED),
    }
    let sync = move || {
        let mut code = 0;
        for (n, mount) in open.iter().enumerate() {
            if let Err(e) = syncfs(mount) {
                println!("mount {n}: {e}");
                code = UNCONFIRMED;
            }
        }
        code
    };
    Ok(tokio::task::spawn_blocking(sync).await?)
}

/// Waits for all writes to the file system that `file` is on.
#[cfg(target_os = "linux")]
fn syncfs(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: takes a descriptor, which is open as long as `file` is.
    match unsafe { libc::syncfs(file.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(not(target_os = "linux"))]
fn syncfs(_: &File) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test, since signals go to the whole process.
    #[tokio::test]
    async fn only_a_confirmed_end_is_zero() {
        let root = std::env::temp_dir().join(format!("driftwatch-keeper-{}", std::process::id()));
        std::fs::create_dir_all(root.join("mounts/0")).unwrap();
        std::fs::create_dir_all(root.join("scratch/0")).unwrap();
        let at = root.to_str().unwrap().to_string();

        for (sent, expected) in [(libc::SIGUSR1, 0), (libc::SIGTERM, STOPPED)] {
            let at = at.clone();
            // So that the signals have a handler before they are sent.
            let _guard = (
                signal(SignalKind::user_defined1()).unwrap(),
                signal(SignalKind::terminate()).unwrap(),
            );
            let keeper = tokio::spawn(async move { run_in(&at, 1, 1).await });
            while !keeper.is_finished() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                // SAFETY: sends a signal that has a handler to this process.
                unsafe { libc::kill(libc::getpid(), sent) };
            }
            assert_eq!(keeper.await.unwrap().unwrap(), expected);
            // The last signal may still be on its way.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let mode = std::fs::metadata(root.join("scratch/0")).unwrap();
        assert_eq!(mode.permissions().mode() & 0o7777, 0o1777);
        // A mount that can't be opened never gets ready.
        assert!(run_in(&at, 2, 1).await.is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
