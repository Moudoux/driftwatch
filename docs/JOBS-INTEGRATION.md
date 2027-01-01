# Offloading work from a Rust app to another machine

For whoever adds Driftwatch jobs to another app, people and coding agents alike. It is all you need for that; you don't have to know Driftwatch's own code.

A **job** is a container that runs on another, stronger machine and works on **your app's files, live**. Your app uses the crate `driftwatch-client`: it submits the job, serves the files from
its own process while the job runs, and gets the output and the exit code.

```text
your app (driftwatch-client) ──► Driftwatch ──► worker: runs the image
      ▲  reads and writes of the job's mounts, as they happen  │
      └────────────────────────────────────────────────────────┘
```

Four consequences shape every integration:

1. **Your process has to live as long as the job.** It is the file server. If it ends or restarts, the job is lost, and there is no way to attach to it again.
2. **What runs is an image, not a function.** The code for the work has to be in a container image that the worker can pull.
3. **Nothing is copied before or after.** Results are in your folder (or memory) when the job is `Done`, and half-written ones are there before that.
4. **The worker may be off, busy or gone.** A job can wait for an hour. Decide what the app does then.

## Before you write code

**Is it worth it?** It suits work that computes a lot for each byte: video, images, OCR, machine learning, compression, large imports, heavy reports. Files go over the LAN, at 40 to 60 MB/s through a small
ARM board, and each open of a file is a round trip. It doesn't suit requests that somebody waits for (a container has to start first, and the machine may be off), work of a few seconds, many small files, or a live
database.

**Ask the user** what you can't find in the app's repository:

- The worker's id in Driftwatch. Make it a setting and never put it into the code.
- What happens if no worker is available: wait, do it locally, or fail?
- May the job reach the internet? Most don't need it.
- Which image does the work, and is it private? See [The image](#the-image).
- Is any of the data encrypted or too sensitive for a disk? See [Encrypted data](#encrypted-data-and-files-in-memory).

**The user has to do these**, in Driftwatch's web UI. Ask for them, and never ask for the key itself in a chat:

1. *Settings → Agents → ⋯ → Jobs*: *Accept jobs* is on for the worker, and *Test* works.
2. *Settings → Job keys → New key*: one key for each app, only for the machines it needs. The key goes straight into the app's secret store.
3. For a private image: a registry login, ticked in that key.

## The dependency

```toml
[dependencies]
driftwatch-client = { git = "https://github.com/Moudoux/driftwatch", rev = "<full commit hash>" }
```

- It isn't on crates.io. Pin a commit from `main` (`git ls-remote https://github.com/Moudoux/driftwatch main`). Driftwatch, the worker and the apps are upgraded separately, so the app needn't follow every version.
- **It needs Rust 1.101 or later**, or cargo refuses to build. If the app's toolchain is older, raise it in `rust-toolchain.toml`, the Dockerfile and CI.
- It needs Linux, and a tokio runtime with its time and I/O drivers. A single-threaded runtime works.
- It brings rustls with aws-lc-rs, which compiles C: the build needs a C compiler for the target. It sets its own TLS provider and doesn't touch the process's default one.
- It is tested with glibc only.

## Settings

| Setting | |
|---|---|
| `DRIFTWATCH_JOB_KEY_FILE` | The path of a file with the key. Use this one in containers |
| `DRIFTWATCH_JOB_KEY` | The key itself. Setting both is an error |
| The worker's id, and a switch for offloading | The app's own settings, under names of its own |

`Client::from_env()` reads the first two. `Client::new(&key)` takes a key from elsewhere, such as the app's encrypted settings. The key has Driftwatch's address and CA in it, so there is no URL to configure.

**The key is a secret**: whoever has it can run containers on the worker. Never log it, put it on a command line or send it to a browser.

## A complete example

`src/offload.rs`. It waits at most 10 minutes for the worker, forwards the log, cancels on shutdown, and only puts a result in its place after the job has succeeded.

```rust
use std::future::Future;
use std::path::Path;
use std::time::Duration;
use std::{fmt, fs, io};

use driftwatch_client::{Client, Event, Files, Network, Reason, State};

/// Pinned, so that it changes only with the app.
const IMAGE: &str = "ghcr.io/example/worker:1.4.0";

#[derive(Debug)]
pub enum Failed {
    /// It didn't run, and nothing was changed. Do the work locally, or try again later.
    Unavailable(String),
    /// By the app's own shutdown, or in Driftwatch's web UI.
    Cancelled,
    /// It ran and didn't end well, or nobody knows how it ended.
    Job(String),
    Io(io::Error),
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(why) => write!(f, "no worker: {why}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Job(why) => write!(f, "the job failed: {why}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Failed {}

impl From<io::Error> for Failed {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Runs `convert` on the folder `input` and puts its `report.pdf` at `result`.
///
/// `work` is a folder that doesn't exist yet, on the same file system as `result`. `stop` ends when the job should be cancelled.
pub async fn convert(
    client: &Client,
    machine: &str,
    input: &Path,
    work: &Path,
    result: &Path,
    stop: impl Future<Output = ()>,
) -> Result<(), Failed> {
    // A folder for this attempt alone: a job that fails can leave half of a file behind.
    fs::create_dir(work)?;
    let ended = run(client, machine, input, work, stop).await;
    let ended = ended.and_then(|()| Ok(fs::rename(work.join("report.pdf"), result)?));
    if let Err(e) = fs::remove_dir_all(work) {
        eprintln!("{} is left over: {e}", work.display());
    }
    ended
}

async fn run(
    client: &Client,
    machine: &str,
    input: &Path,
    work: &Path,
    stop: impl Future<Output = ()>,
) -> Result<(), Failed> {
    let submitted = client
        .job(IMAGE)
        .on(machine)
        .args(["convert", "/in", "/out/report.pdf"])
        .env("QUALITY", "high")
        .mount("/in", Files::dir(input).read_only())
        .mount("/out", Files::dir(work))
        .scratch("/tmp")
        .network(Network::None)
        .start_within(Duration::from_secs(10 * 60))
        .timeout(Duration::from_secs(2 * 60 * 60))
        .submit()
        .await;
    let mut job = match submitted {
        Ok(job) => job,
        // Nothing has run in any of these cases.
        Err(e) => return Err(Failed::Unavailable(e.to_string())),
    };

    let mut stop = std::pin::pin!(stop);
    let mut stopping = false;
    loop {
        let event = tokio::select! {
            event = job.next() => event,
            () = &mut stop, if !stopping => {
                job.cancel();
                stopping = true;
                continue; // until it is really gone
            }
        };
        match event {
            Some(Event::State { state, detail }) => {
                eprintln!("job {}: {state:?} {}", job.id(), detail.unwrap_or_default());
            }
            Some(Event::Log { text, .. }) => eprintln!("job {}: {text}", job.id()),
            Some(_) => {} // such as log lines that were skipped
            None => break,
        }
    }

    let exit = match job.wait().await {
        Ok(exit) => exit,
        Err(e) => return Err(Failed::Job(e.to_string())),
    };
    if exit.success() {
        return Ok(());
    }
    let why = match (&exit.message, exit.code) {
        (Some(message), _) => message.clone(),
        (None, Some(code)) => format!("exit code {code}"),
        (None, None) => format!("{:?}", exit.state),
    };
    Err(match exit.reason {
        _ if exit.state == State::Cancelled => Failed::Cancelled,
        // It never started.
        Some(Reason::StartTimeout | Reason::MachineDidNotStart) => Failed::Unavailable(why),
        _ => Failed::Job(why),
    })
}
```

Name each work folder after the attempt, such as with a random number, and delete old ones when the app starts: after a crash, one is left.

Replace `eprintln!` with the app's own logging, and the blocking calls of `std::fs` with what the app uses if the folders are large.

## The life of a job

`submit()` returns once Driftwatch has **accepted** the job, which doesn't mean that it runs. If Driftwatch can't be reached, it gives up after 30 seconds.

`Queued` → (`StartingMachine`) → `Preparing` → `Running` → `Finishing` → `Done`, `Failed`, `Cancelled` or `Lost`

- **`job.next()`** gives states and log lines, then `None`. You needn't read them: at most 10,000 are kept, and older log lines are dropped. `detail` is for people, such as why the job waits.
- **`job.wait()`** returns when the job is over and nothing can write to your files any more. You can call it without `next()`.
- **`exit.success()`** is what to check: the container ended with 0 *and* every write has arrived. `State::Done` alone can have any exit code.
- **Dropping `Job` cancels it**, so keep it in the task that waits for it. With a dropped HTTP request, a job that it holds is gone too. Start jobs from a background task.
- **`job.cancel()`** only asks. Call `wait()` afterwards, and give the app time for that at its shutdown: usually a few seconds.

### When the app restarts

A job can't be resumed by a new process. It is `Lost` after 2 minutes, and its container is removed. So:

- Store the work to do in the app's own database, not in memory. At startup, treat everything that was running as not done.
- Submit it again only if running it twice does no harm. With a new folder for each attempt and a rename at the end, as in the example, it doesn't.
- The old job may go on for up to 2 minutes, and a new one waits behind it, since a machine runs one job at a time. Cancel jobs at shutdown, and that doesn't happen.

Short breaks are no problem. If Driftwatch or the worker's agent restarts, the library connects again by itself, and the job goes on.

## Errors

`submit()` fails with `driftwatch_client::Error`, before anything has run:

| Error | What to do |
|---|---|
| `NoKey`, `BadKey` | Offloading isn't set up. Say so at startup, and turn the feature off |
| `KeyRefused` | The key was revoked. Trying again doesn't help |
| `Files` | A folder to mount doesn't exist or can't be opened |
| `Refused` with `NotAllowed` | The key has expired, isn't for this machine or image, asks for more than its limits, or has too many jobs (20 wait or run at most, by default). `message` says which |
| `Refused` with `MachineNotAccepting` | Jobs are turned off for this machine |
| `Refused` with `BadRequest` | A mistake in the job, such as a mount inside another one |
| `Connection` | Try again later, or do it locally |

`wait()` gives an `Exit`, whose `reason` says why it isn't `Done`:

| Reason | Meaning | Try again? |
|---|---|---|
| `StartTimeout`, `MachineDidNotStart` | It never ran | Yes, later |
| `ImageNotFound`, `ImageArchitecture` | The image can't be pulled, or isn't for the worker's CPU | No, fix the image or the login |
| `NotAllowed`, `MachineNotAccepting` | The key lost its registry login while the job waited, or the worker is too old for one | No |
| `LanUnreachable`, `MountFailed` | The worker can't get to the files | No, run *Test* in the web UI |
| `ContainerFailed` | Docker couldn't start it | No, often a wrong command |
| `Timeout` | It ran longer than `timeout` | Only with more time |
| `WritesUnconfirmed` | Results may be incomplete, as with a full disk. Also if the program ended with 0 | After looking at the disk |
| `MachineLost`, `SubmitterAway`, `Internal` | It was interrupted | Yes, if the work can run twice |
| `KeyRevoked` | | No |

If `wait()` itself returns an error, Driftwatch was away for over 10 minutes and **nobody knows how the job ended**. Treat its results as incomplete.

Both enums have `Unknown` for values from a newer Driftwatch. Keep a `_` arm.

## Files

- **`Files::dir(path)`** mounts a folder, never a single file. It has to exist. Give each job the smallest folder that it needs, and use `.read_only()` for input.
- **The job has your process's uid and gid**, and its access is checked as your process's. New files belong to the app. The job can't leave the folder, also not through a symlink.
- **At most 32 mounts**, and none inside another one. The same goes for scratch folders.
- **`scratch(path)`** is an empty folder on the worker's own disk, deleted with the job. Put temporary files, caches and builds there: they are slow in a mount.
- **Don't change files while a job uses them.** The job sees changes up to 5 seconds late, and locks don't reach across.
- **Never mount a live SQLite database** or another database's folder. Export what the job needs, for example with `VACUUM INTO`, and import its results in the app.
- No hard links, FIFOs, extended attributes or inotify in a mount. `mmap` works.
- Results belong in files. The log is text, its lines end after 16 KiB, and **the end of it is kept in Driftwatch for 30 days**, where everybody who can sign in may read it. So the job must not print personal data or secrets.

### Encrypted data, and files in memory

For an app that keeps its data encrypted, or whose results may not touch a disk. This part is in `driftwatch_client::unstable`: it can change with any version until an app uses it, so tell the user if you use it.

```rust
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;

use driftwatch_client::unstable::{Kind, Memory};
use driftwatch_client::{Client, Files, Network};

/// Something that the app has stored encrypted, and can decrypt from any place on.
pub trait Blob: Send + Sync {
    /// Of the plain data.
    fn size(&self) -> u64;
    /// Puts plain data from `offset` on into `buf`, and returns how much. At least one byte.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

type Anything = Box<dyn std::error::Error + Send + Sync>;

/// `store` encrypts a result, and keeps it.
pub async fn scan(
    client: &Client,
    machine: &str,
    blob: Arc<dyn Blob>,
    mut store: impl FnMut(PathBuf, &mut dyn Read) -> io::Result<()>,
) -> Result<(), Anything> {
    let input = Memory::new(1 << 20);
    input.write("settings.json", br#"{"language": "en"}"#)?;
    let size = blob.size();
    input.source("document.pdf", size, move |offset, buf| {
        blob.read_at(offset, buf)
    })?;

    // More than this is "No space left on device" for the job.
    let results = Memory::new(64 << 20);
    let mut job = client
        .job("ghcr.io/example/ocr:2.1.0")
        .on(machine)
        .args(["/in/document.pdf", "/out"])
        .mount("/in", Files::memory(&input).read_only())
        .mount("/out", Files::memory(&results))
        .network(Network::None)
        .submit()
        .await?;
    let exit = job.wait().await?;
    if !exit.success() {
        return Err(format!("the job ended as {exit:?}").into());
    }
    for entry in results.list() {
        if entry.kind == Kind::File {
            store(entry.path.clone(), &mut results.reader(&entry.path)?)?;
        }
    }
    Ok(())
}
```

- **The read function** is called from several threads, in any order, more than once for the same place, and also for data that no program asked for. It may block. The data must stay the same while the job runs.
- If it fails, returns 0 or takes longer than 60 seconds, the job gets an I/O error, never wrong data. A program that ignores such an error can still end with 0.
- **Use a format that can be decrypted in blocks**, such as AES-GCM for each 64 KiB. The function has to check a whole block before it gives out a part of it.
- **The limit of a `Memory` is real memory of the app.** Count it into the container's memory limit, for each job that runs at the same time.
- An app that runs for long and uses this often should call glibc's `malloc_trim(0)` after each job. Otherwise freed memory can stay with the process.
- **Who can still see the data**: Driftwatch, the reverse proxy in front of it and the worker have it unencrypted in memory while the job runs, and the system may swap. What the job writes to a scratch folder or into its own container is
  on the worker's disk until the job is gone. Tell the user that.

## The image

- **For the worker's CPU.** An app on an ARM board with a worker on amd64 needs an image for amd64, so build for both.
- **The app's own image can be the job's image**, with a subcommand for the work. Then there is one build, and both sides always have the same version. Check that it doesn't start the app's server or need its settings in that mode.
- **`args` replace the image's `CMD`, and its `ENTRYPOINT` stays.**
- **It runs as the app's uid**, which the image usually doesn't know: there is no home folder or user name. Set `HOME` to a scratch folder if a program wants one. `.image_user()` uses the image's own user instead.
- **No capabilities, and no way to gain any.** An image that starts as root and then switches to another user doesn't work with `.image_user()`, and `apt-get` or `chown` at the start fail. Do all of that when the image is built.
- **Network**: the internet by default, and never a private address. The job can't reach the app, its database or the LAN. Everything it needs comes through mounts and variables. Use `Network::None` unless it needs more.
- **Secrets go in `.env(…)`**, never in `.args(…)`: Driftwatch stores arguments until the job starts, and only the names of variables.
- CPUs, memory and time: all CPUs, 80% of the worker's memory and 24 hours if you ask for nothing. Always set `timeout`. Asking for more than the key may have is refused.
- Pin a version or a digest. A tag that moves changes the app's results without a release.

## Deploying the app

- **Network**: the app connects out to Driftwatch's LAN address on its HTTPS port. Nothing connects to the app, so no port has to be opened. A container in a network without a way out needs one to that address.
- **The key** comes as a file, such as a Docker secret, that only the app's user can read.
- **Nothing else**: no Docker socket, no capabilities, no mount rights and no writable root. The app needs access to the folders that it mounts, and that is all.
- **Not on the worker itself.** An app that submits to the machine it runs on can get stuck together with its job.
- **Shutdown**: handle SIGTERM by cancelling and waiting. Docker kills a container after 10 seconds, so raise `stop_grace_period` to about 30 seconds.

## Testing

- **Without Driftwatch**: put the offloading behind one function or trait of the app, such as `convert` above, and give the tests one that runs locally. That is also the fallback if there is no worker. Don't test the library itself.
- **The image alone**, as the job would run it:

  ```sh
  docker run --rm --cap-drop ALL --security-opt no-new-privileges --network none --user "$(id -u):$(id -g)" \
    -v ./in:/in:ro -v ./out:/out --tmpfs /tmp:mode=1777 ghcr.io/example/worker:1.4.0 convert /in /out/report.pdf
  ```

- **The job without the app**: `dw` from Driftwatch's [releases](https://github.com/Moudoux/driftwatch/releases) does the same as the library. The user runs `dw login` once, since it asks for the key. Ask before you run
  a job: it uses their machine and may turn it on.

  ```sh
  dw run --on <machine> --network none -v ./in:/in:ro -v ./out:/out --scratch /tmp ghcr.io/example/worker:1.4.0 convert /in /out/report.pdf
  ```

- **The key and the way to Driftwatch**: `client.key().await` says what the key is called, its machines, and when it expires. It is good for a check at startup, and starts nothing.

Try these before you call it done: the worker is off or doesn't accept jobs; the job fails; the app is stopped while a job runs, and started again; the result is right, and nothing is left in the work folder.

## Checklist

- [ ] The app works as before without a key
- [ ] The worker's id, the switch and the key come from settings, and the key is never logged
- [ ] Jobs run in a background task, and the work to do is stored so that it survives a restart
- [ ] `exit.success()` is checked, and results move to their place only after it
- [ ] `start_within` and `timeout` are set, and something sensible happens when no worker is there
- [ ] Shutdown cancels the job and waits for it
- [ ] Input is mounted read-only, and no live database is mounted
- [ ] The network is `None`, or there is a reason why not
- [ ] The job prints nothing personal or secret
- [ ] The app's README says how to set it up, with what the user has to do in Driftwatch

More: [the README's guide to jobs](../README.md#jobs) for setting up a worker, and [JOBS.md](JOBS.md) for how all of this works inside.
