//! The Test button of a machine: a small job whose submitter is Driftwatch itself. It shows how fast the machine gets to files over
//! the LAN, and if it can't, which part doesn't work.
//!
//! - It is a row in `jobs` that is marked as a test. So everything that goes by those rows holds for it too: no job starts beside it,
//!   the machine isn't turned off, the agent is told of it, and what is left of it is removed after a restart of either side.
//!   Lists leave it out, and the row goes as soon as the machine has nothing of it any more.
//! - It never waits: it is refused, or begins at once (`Link::test` in `run.rs`), or fails. So it never turns a machine on.
//! - Its files are in memory, since Driftwatch's own container is read-only. They are served from here, so its data takes one way
//!   less than an app's: that one has its own connection to Driftwatch.
//! - Its container is the agent's own image (`jobs/tester.rs`), and prints what it measured.
//! - The result is kept in memory only, one for each machine.

use std::fs::{DirBuilder, File};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use driftwatch_client::Files;
use driftwatch_client::serve::{FileServer, OpenFiles, Worker};
use driftwatch_proto::{Mount, Network, Reason, State as JobState, User, VERSION};
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::logs::JobLog;
use super::{Live, Outcome, Spec, add, decide, random_id, run};
use crate::control::App;
use crate::control::api::ApiError;
use crate::control::db::jobs::NoTest;
use crate::control::machines::Target;
use crate::jobs::tester::{FILES, LARGE, Line, MADE, SMALL, SMALL_SIZE, Step};

/// Why jobs wait meanwhile.
pub(super) const BUSY: &str = "the machine is being tested in the web UI";

/// Docker gives a container 64 MB of shared memory.
const LARGE_SIZE: usize = 32 << 20;
const SMALL_FILES: usize = 500;

const PREFIX: &str = "driftwatch-test-";

/// How long the container may run.
const RUNS: Duration = Duration::from_secs(120);

/// What works or doesn't.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Part {
    /// This side: no room for the files.
    Driftwatch,
    /// Its agent, or `docker-jobs`.
    Machine,
    Lan,
    Mount,
    Read,
    Write,
    SmallFiles,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Problem {
    part: Part,
    message: String,
}

/// The last test of a machine, or the one that runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    /// Unix seconds.
    started_at: i64,
    /// Something of it is still there, maybe on the machine.
    running: bool,
    /// The result is known.
    decided: bool,
    lan: Option<SocketAddr>,
    /// Of the control link, in microseconds.
    response: Option<u64>,
    /// Bytes each second, as the machine sees it.
    read: Option<f64>,
    write: Option<f64>,
    /// Files each second.
    small_read: Option<f64>,
    small_write: Option<f64>,
    failed: Option<Problem>,
}

/// What a test has that a job doesn't.
#[derive(Default)]
pub(super) struct Test {
    folder: Mutex<Option<Folder>>,
    /// Until the machine's ids and the path are known.
    files: Mutex<Option<OpenFiles>>,
    server: OnceLock<FileServer>,
    /// A stream from the machine has arrived.
    streamed: AtomicBool,
    /// Where it failed, if that is known better than from the reason.
    part: OnceLock<Part>,
}

// ---- the web UI ----

/// `POST /api/machines/{id}/jobs/test`. It answers once the test is accepted.
pub async fn start(
    State(app): State<App>,
    UrlPath(id): UrlPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let machine = app.registry.get(&id).await;
    let machine = machine.ok_or_else(|| ApiError::not_found("machine"))?;
    if !matches!(machine.target, Target::Remote(_)) {
        return Err(ApiError::bad_request(
            "only machines with an agent can run jobs",
        ));
    }
    let row = match app.db.insert_test(&random_id(), &id, &spec(&id))? {
        Ok(row) => row,
        Err(no) => {
            let why = match no {
                NoTest::Stopping => "the machine is shutting down",
                NoTest::Busy if app.jobs.test_of(&id).is_some() => "a test runs already",
                NoTest::Busy if app.jobs.has_open(&id) => {
                    "a job waits or runs on this machine, and a test would get in its way"
                }
                NoTest::Busy => {
                    "something of an earlier job is left on this machine. It is removed as soon as its agent answers"
                }
            };
            return Err(ApiError::new(StatusCode::CONFLICT, why));
        }
    };
    tracing::info!("testing '{id}' for jobs");
    let report = Report {
        started_at: row.created_at,
        running: true,
        ..Report::default()
    };
    app.jobs.reports.lock().unwrap().insert(id.clone(), report);
    let live = add(&app, row);
    tokio::spawn(watch(app.clone(), live));
    run::ensure(&app, &id);
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "ok": true })),
    ))
}

/// `GET /api/machines/{id}/jobs/test`: the last one since Driftwatch started, or `null`.
pub async fn show(State(app): State<App>, UrlPath(id): UrlPath<String>) -> impl IntoResponse {
    Json(app.jobs.reports.lock().unwrap().get(&id).cloned())
}

fn spec(machine: &str) -> Spec {
    Spec {
        version: VERSION,
        machine: machine.into(),
        // Only a name: the agent has its own.
        image: "driftwatch".into(),
        args: vec![],
        env_names: vec![],
        workdir: None,
        user: User::Ids { uid: 0, gid: 0 },
        mounts: vec![Mount {
            target: FILES.into(),
            read_only: false,
        }],
        scratch: vec![],
        network: Network::None,
        cpus: None,
        memory_mb: None,
        start_within: None,
        timeout: Some(RUNS.as_secs()),
    }
}

/// Nobody waits forever in front of a button. It ends with the test.
async fn watch(app: App, live: Arc<Live>) {
    let Some(test) = &live.test else { return };
    let times = app.jobs.times;
    let no_stream = async {
        // From when the machine has it: making the files takes a moment too.
        let mut view = live.view.subscribe();
        let _ = view.wait_for(|v| v.state != JobState::Queued).await;
        tokio::time::sleep(times.test_stream).await;
        let state = live.view.borrow().state;
        if state != JobState::Preparing || test.streamed.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
    };
    let mut ends = live.decided.subscribe();
    let why = tokio::select! {
        _ = ends.wait_for(Option::is_some) => return,
        () = no_stream => {
            test.fails_at(Part::Lan);
            "the machine can connect to Driftwatch, but none of its streams arrives here"
        }
        () = tokio::time::sleep(times.test) => "it took too long",
    };
    decide(
        &app,
        &live,
        Outcome::failed(JobState::Failed, Reason::Timeout, why),
    );
}

// ---- while it runs ----

pub(super) fn report(app: &App, machine: &str, change: impl FnOnce(&mut Report)) {
    if let Some(report) = app.jobs.reports.lock().unwrap().get_mut(machine) {
        change(report);
    }
}

pub(super) fn found_lan(app: &App, live: &Live, lan: SocketAddr) {
    report(app, &live.machine, |r| r.lan = Some(lan));
}

pub(super) fn answered(app: &App, live: &Live, time: Duration) {
    let micros = time.as_micros() as u64;
    report(app, &live.machine, |r| r.response = Some(micros));
}

/// It is known how it ended. Something of it may still be on the machine.
pub(super) fn decided(app: &App, live: &Live, test: &Test, outcome: &Outcome) {
    let failed = (outcome.state != JobState::Done).then(|| Problem {
        part: test.part.get().copied().unwrap_or(match outcome.reason {
            Some(Reason::LanUnreachable) => Part::Lan,
            Some(Reason::MountFailed) => Part::Mount,
            Some(Reason::WritesUnconfirmed) => Part::Write,
            _ => Part::Machine,
        }),
        message: outcome.message.clone().unwrap_or_default(),
    });
    report(app, &live.machine, |r| {
        r.decided = true;
        r.failed = failed;
    });
}

/// Nothing of it is on the machine any more, or the machine is away. Its files go when no call uses them.
pub(super) fn over(app: &App, live: &Arc<Live>) {
    let (app, live) = (app.clone(), Arc::clone(live));
    tokio::spawn(async move {
        let Some(test) = &live.test else { return };
        if let Some(server) = test.server.get() {
            server.finish().await;
        }
        let folder = test.folder.lock().unwrap().take();
        let _ = tokio::task::spawn_blocking(move || drop(folder)).await;
        report(&app, &live.machine, |r| r.running = false);
    });
}

impl Test {
    pub fn fails_at(&self, part: Part) {
        let _ = self.part.set(part);
    }

    pub async fn make_files(&self, shm: &Path) -> Result<(), String> {
        let shm = shm.to_path_buf();
        let made = tokio::task::spawn_blocking(move || {
            let folder = Folder::make(&shm)
                .map_err(|e| format!("no room for its files in {}: {e}", shm.display()))?;
            let files = OpenFiles::open(&[Files::dir(&folder.path)]).map_err(|e| e.to_string())?;
            Ok::<_, String>((folder, files))
        });
        let (folder, files) = made.await.map_err(|e| e.to_string())??;
        *self.folder.lock().unwrap() = Some(folder);
        *self.files.lock().unwrap() = Some(files);
        Ok(())
    }

    pub fn serve(&self, id_shift: u32, export_path: &str) -> io::Result<()> {
        let worker = Worker {
            id_shift,
            export_path: export_path.into(),
            image_user: false,
        };
        if let Some(files) = self.files.lock().unwrap().take() {
            let _ = self.server.set(files.serve(&worker)?);
        }
        Ok(())
    }

    /// A stream of the machine's kernel. `false`: there are no files.
    pub fn stream(&self, live: &Live, upgraded: OnUpgrade) -> bool {
        let Some(server) = self.server.get().cloned() else {
            return false;
        };
        self.streamed.store(true, Ordering::Relaxed);
        let mut cut = live.cut.subscribe();
        tokio::spawn(async move {
            let Ok(stream) = upgraded.await else { return };
            tokio::select! {
                _ = server.stream(TokioIo::new(stream)) => {}
                _ = cut.changed() => {}
            }
        });
        true
    }

    /// The container has ended. `failed`: why the agent says that it didn't end well. `log`: what it printed.
    pub async fn result(
        &self,
        app: &App,
        live: &Live,
        failed: Option<(Reason, String)>,
        log: Option<JobLog>,
    ) -> Outcome {
        let fail = |reason, message: String| Outcome::failed(JobState::Failed, reason, message);
        let lines: Vec<Line> = log
            .iter()
            .flat_map(JobLog::lines)
            .filter_map(|(_, _, text)| serde_json::from_str(text).ok())
            .collect();
        let mut left = Step::ALL.into_iter();
        for line in &lines {
            match line {
                Line::Done {
                    step,
                    count,
                    micros,
                } => {
                    let speed = *count as f64 * 1e6 / (*micros).max(1) as f64;
                    report(app, &live.machine, |r| {
                        *match step {
                            Step::Read => &mut r.read,
                            Step::Write => &mut r.write,
                            Step::SmallRead => &mut r.small_read,
                            Step::SmallWrite => &mut r.small_write,
                        } = Some(speed);
                    });
                    left.next();
                }
                Line::Failed { step, message } => {
                    self.fails_at(part(*step));
                    // It comes from the machine, so it could be anything.
                    let message = message.chars().take(300).collect();
                    return fail(Reason::ContainerFailed, message);
                }
            }
        }
        let next = left.next();
        if let Some((reason, message)) = failed {
            // The others say where by themselves.
            if let Some(step) = next.filter(|_| reason == Reason::Timeout) {
                self.fails_at(part(step));
            }
            return fail(reason, message);
        }
        if next.is_some() {
            let what = "it ended without a result, or its log can't be read";
            return fail(Reason::Internal, what.into());
        }
        let folder = self.folder.lock().unwrap().take();
        let checked = tokio::task::spawn_blocking(move || {
            let right = folder.as_ref().is_some_and(Folder::is_right);
            (folder, right)
        });
        let (folder, right) = checked.await.unwrap_or_default();
        *self.folder.lock().unwrap() = folder;
        if !right {
            self.fails_at(Part::Write);
            let what = "what arrived isn't what the machine wrote";
            return fail(Reason::WritesUnconfirmed, what.into());
        }
        Outcome {
            state: JobState::Done,
            code: Some(0),
            reason: None,
            message: None,
        }
    }
}

fn part(step: Step) -> Part {
    match step {
        Step::Read => Part::Read,
        Step::Write => Part::Write,
        Step::SmallRead | Step::SmallWrite => Part::SmallFiles,
    }
}

// ---- its files ----

/// A folder in memory, as long as this exists.
struct Folder {
    path: PathBuf,
    /// Held so that another process doesn't take it for a leftover.
    _lock: File,
    /// Of what the machine makes of the large file.
    expected: [u8; 32],
}

impl Folder {
    fn make(shm: &Path) -> io::Result<Self> {
        let name = crate::pki::hex(&rand::random::<[u8; 8]>());
        let path = shm.join(format!("{PREFIX}{name}"));
        DirBuilder::new().mode(0o700).create(&path)?;
        let lock = File::open(&path)?;
        let _ = lock.try_lock();
        let mut folder = Self {
            path,
            _lock: lock,
            expected: [0; 32],
        };
        let mut large = File::create(folder.path.join(LARGE))?;
        let (mut chunk, mut sum) = (vec![0u8; 1 << 20], Sha256::new());
        for _ in 0..LARGE_SIZE / chunk.len() {
            rand::fill(&mut chunk[..]);
            large.write_all(&chunk)?;
            chunk.iter_mut().for_each(|b| *b = !*b);
            sum.update(&chunk);
        }
        folder.expected = sum.finalize().into();
        for dir in [SMALL, MADE] {
            DirBuilder::new()
                .mode(0o700)
                .create(folder.path.join(dir))?;
        }
        for n in 0..SMALL_FILES {
            let file = folder.path.join(SMALL).join(n.to_string());
            std::fs::write(file, [7; SMALL_SIZE])?;
        }
        Ok(folder)
    }

    /// Every byte of the large file went both ways.
    fn is_right(&self) -> bool {
        let sum = || -> io::Result<[u8; 32]> {
            let mut large = File::open(self.path.join(LARGE))?;
            let (mut chunk, mut sum) = (vec![0u8; 1 << 20], Sha256::new());
            loop {
                match large.read(&mut chunk)? {
                    0 => return Ok(sum.finalize().into()),
                    n => sum.update(&chunk[..n]),
                }
            }
        };
        sum().is_ok_and(|s| s == self.expected)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.path) {
            tracing::warn!("couldn't remove the files of a test: {e}");
        }
    }
}

/// Removes what a killed Driftwatch left behind. In a container, a restart does that by itself.
pub(super) fn clean(shm: &Path) {
    for entry in std::fs::read_dir(shm).into_iter().flatten().flatten() {
        let ours = entry.file_name().to_string_lossy().starts_with(PREFIX);
        if ours && File::open(entry.path()).is_ok_and(|f| f.try_lock().is_ok()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
