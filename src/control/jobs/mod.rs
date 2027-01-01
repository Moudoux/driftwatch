//! Jobs on the control server: a submitter's container runs on another machine, with the submitter's own files. See
//! docs/JOBS.md.
//!
//! - `keys.rs`: the keys that submitters use, and `GET /api/v1/ca`.
//! - `streams.rs`: the requests that become byte streams: a job's control stream, and its data streams, which are only
//!   copied from one side to the other.
//! - `run.rs`: one task for each machine. Only it changes something on the machine's agent, so requests can't overtake
//!   each other.
//! - `turn_on.rs`: turning a machine on for a job that waits for it. The rules are in `power`.
//! - `turn_off.rs`: turning it off again, and what the web UI says about that.
//! - `logs.rs`: the end of each job's log, stored before its container is removed.
//! - `probe.rs`: the Test button of a machine, a small job by Driftwatch itself.
//! - `web.rs`: the list of jobs, their logs, and cancelling one, for the web UI.
//! - `limits.rs`: how much a job may use, for each machine and each key.
//! - `logins.rs`: logins for private registries, and which job gets one.
//! - `lan.rs`: where agents and submitters reach Driftwatch on the LAN.
//! - `settings.rs`: which machines accept jobs, and their limits, for the web UI.
//!
//! A job's state is in the database before anybody is told about it. Tokens are stored as hashes, and values of variables
//! never.

pub mod keys;
pub mod lan;
pub mod limits;
pub mod logins;
pub mod logs;
pub mod probe;
mod run;
pub mod settings;
pub mod streams;
#[cfg(test)]
mod tests;
pub mod turn_off;
mod turn_on;
pub mod web;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use driftwatch_proto::{DEFAULT_START_WITHIN, PING_EVERY, PING_LIMIT, Reason, Secret, State};
use hyper::upgrade::Upgraded;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::Instant;

use super::App;
use super::db::jobs::JobRow;
use super::db::now;
use crate::jobs::unix::QUICK;
use crate::jobs::{Failure, Job, JobId, Mount, PortRange};

/// What the submitter asked for. It has the names of its variables only.
pub type Spec = driftwatch_proto::Submit;

/// No sum of times can overflow with this.
const LONGEST: u64 = 100 * 365 * 86_400;

/// Jobs that wait or run, over all machines.
const MAX_OPEN: usize = 200;

/// How long things take, shorter in tests.
#[derive(Clone, Copy)]
pub struct Times {
    /// A submitter that is away this long has lost its job.
    pub away: Duration,
    /// A machine that is away this long has lost its job. Long, since the files take another way than the control link.
    pub machine_lost: Duration,
    /// For a data stream to get its other half.
    pub stream: Duration,
    /// For what the agent says about its jobs, after it has asked Docker.
    pub agent: Duration,
    /// Before something that failed is tried again.
    pub retry: Duration,
    /// Between two looks at an agent that has nothing to do.
    pub idle: Duration,
    pub ping_every: Duration,
    pub ping_limit: Duration,
    /// For the variables of a job, for its last log lines, and for the log that is stored.
    pub answer: Duration,
    /// For the log of a job that should be gone at once.
    pub last_look: Duration,
    /// How long a machine stays on without a job before it is turned off.
    pub turn_off: Duration,
    /// Between two looks for jobs and logs that are too old.
    pub cleanup: Duration,
    /// Before a wrong key is answered.
    pub wrong_key: Duration,
    /// For a whole test, and for the first stream of its machine.
    pub test: Duration,
    pub test_stream: Duration,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            away: Duration::from_secs(120),
            machine_lost: Duration::from_secs(600),
            stream: Duration::from_secs(10),
            // Older agents wait for `docker-jobs` as long as `QUICK` themselves, and newer ones 10 seconds. An answer that says so is
            // worth more than none.
            agent: QUICK + Duration::from_secs(15),
            retry: Duration::from_secs(2),
            idle: Duration::from_secs(30),
            ping_every: Duration::from_secs(PING_EVERY),
            ping_limit: Duration::from_secs(PING_LIMIT),
            answer: Duration::from_secs(30),
            last_look: Duration::from_secs(3),
            turn_off: Duration::from_secs(600),
            cleanup: Duration::from_secs(86_400),
            wrong_key: Duration::from_secs(1),
            test: Duration::from_secs(180),
            // The agent takes up to 33 to find out that it can't connect at all.
            test_stream: Duration::from_secs(45),
        }
    }
}

/// `job_machines.settings`. The default is a machine that accepts no jobs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineSettings {
    pub accepts: bool,
    /// Jobs that wait may turn it on, if it has power control.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turn_on: bool,
    /// And it is turned off again after the last one, if nobody uses it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turn_off: bool,
    /// For each job.
    #[serde(default, skip_serializing_if = "limits::Limits::is_empty")]
    pub limits: limits::Limits,
}

/// How a job ends.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Outcome {
    pub fn failed(state: State, reason: Reason, message: impl Into<String>) -> Self {
        Self {
            state,
            code: None,
            reason: Some(reason),
            message: Some(message.into()),
        }
    }

    fn cancelled() -> Self {
        Self {
            state: State::Cancelled,
            code: None,
            reason: None,
            message: None,
        }
    }

    /// Whoever gave a job up wants it gone at once. Otherwise its submitter gets its whole log first.
    fn at_once(&self) -> bool {
        !matches!(self.state, State::Done | State::Failed)
            || matches!(self.reason, Some(Reason::KeyRevoked | Reason::MachineLost))
    }

    /// Whether the submitter should know if the end of the log is missing. Otherwise the job was stopped, and its log ends
    /// there.
    fn log_matters(&self) -> bool {
        matches!(self.state, State::Done | State::Failed) && self.reason != Some(Reason::KeyRevoked)
    }
}

/// What Driftwatch waits for from the submitter. It is asked again whenever it connects again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    Env,
    Sync,
}

/// What the submitter answered.
enum Answer {
    Env(std::collections::BTreeMap<String, Secret>),
    Synced(Option<String>),
}

/// What the submitter sees of its job.
#[derive(Clone, Debug, PartialEq)]
struct View {
    state: State,
    detail: Option<String>,
    ask: Option<Ask>,
    /// Unix microseconds. Its logs can be read from then on.
    started_at: Option<i64>,
    exit: Option<Outcome>,
}

/// What a data stream needs to know of a job that the agent has.
#[derive(Clone)]
struct OnWorker {
    agent_hash: Vec<u8>,
    id_shift: u32,
    export_path: String,
}

#[derive(Default)]
struct Seat {
    /// To the submitter's control stream.
    out: Option<mpsc::Sender<driftwatch_proto::ToSubmitter>>,
    /// The machine's task has it. Until then, whoever decides about its end also ends it.
    taken: bool,
    /// The port and export path it got, since the agent was told.
    given: Option<(u16, String)>,
    /// Without it, the agent's streams are refused: after a restart, until the agent has a new token.
    on_worker: Option<OnWorker>,
    /// Agents' streams that wait for the submitter's.
    waiting: HashMap<String, oneshot::Sender<Upgraded>>,
}

/// A job that isn't over.
pub struct Live {
    id: JobId,
    key_id: i64,
    machine: String,
    spec: Spec,
    resume_hash: Vec<u8>,
    created_at: i64,
    seat: Mutex<Seat>,
    /// The number of the control stream that counts: the newest. `None` while the submitter is away.
    attached: watch::Sender<Option<u64>>,
    view: watch::Sender<View>,
    decided: watch::Sender<Option<Outcome>>,
    /// The submitter has every log line that there is.
    logged: watch::Sender<bool>,
    /// Changes when all data streams have to end.
    cut: watch::Sender<u64>,
    /// It is a test, and nobody is at its other end but Driftwatch.
    test: Option<probe::Test>,
    answers: mpsc::UnboundedSender<Answer>,
    answered: tokio::sync::Mutex<mpsc::UnboundedReceiver<Answer>>,
}

impl Live {
    fn new(row: JobRow) -> Arc<Self> {
        let (answers, answered) = mpsc::unbounded_channel();
        Arc::new(Self {
            id: row.id,
            key_id: row.key_id,
            machine: row.machine,
            spec: row.spec,
            resume_hash: row.resume_hash,
            created_at: row.created_at,
            seat: Mutex::new(Seat {
                taken: row.state != State::Queued,
                given: row.port.zip(row.export_path),
                ..Seat::default()
            }),
            attached: watch::Sender::new(None),
            view: watch::Sender::new(View {
                state: row.state,
                detail: None,
                ask: None,
                started_at: row.started_at.map(|t| t * 1_000_000),
                exit: None,
            }),
            decided: watch::Sender::new(row.outcome),
            logged: watch::Sender::new(false),
            cut: watch::Sender::new(0),
            test: row.test.then(probe::Test::default),
            answers,
            answered: tokio::sync::Mutex::new(answered),
        })
    }

    fn change(&self, change: impl FnOnce(&mut View)) {
        self.view.send_if_modified(|v| {
            let before = v.clone();
            change(v);
            *v != before
        });
    }

    fn detail(&self, detail: impl Into<String>) {
        let detail = detail.into();
        self.change(|v| v.detail = Some(detail));
    }

    fn is_attached(&self) -> bool {
        self.attached.borrow().is_some()
    }

    fn outcome(&self) -> Option<Outcome> {
        self.decided.borrow().clone()
    }

    fn cut_streams(&self) {
        self.seat.lock().unwrap().waiting.clear();
        self.cut.send_modify(|n| *n += 1);
    }
}

pub struct Jobs {
    live: Mutex<HashMap<JobId, Arc<Live>>>,
    /// Held while a job is counted and added, so that two at once can't both be the last one.
    submitting: Mutex<()>,
    /// The machines with a task, and what wakes it.
    workers: Mutex<HashMap<String, Arc<Notify>>>,
    /// Machines without a job that may be turned off.
    quiet: turn_off::Quiet,
    /// The last test of each machine.
    reports: Mutex<HashMap<String, probe::Report>>,
    /// When a test used a port of a machine: its row goes, and the next job should take another one.
    tested_ports: Mutex<HashMap<(String, u16), i64>>,
    /// Where the files of a test are.
    shm: PathBuf,
    /// Requests that Driftwatch makes to itself, see `lan.rs`.
    expected: Mutex<HashSet<String>>,
    /// More CAs that may have signed the certificate of the public URL (`DRIFTWATCH_OIDC_CA_FILE`).
    web_ca: Option<String>,
    times: Times,
}

impl Jobs {
    pub fn new(web_ca: Option<String>) -> Self {
        Self {
            live: Mutex::default(),
            submitting: Mutex::default(),
            workers: Mutex::default(),
            quiet: turn_off::Quiet::default(),
            reports: Mutex::default(),
            tested_ports: Mutex::default(),
            shm: "/dev/shm".into(),
            expected: Mutex::default(),
            web_ca,
            times: Times::default(),
        }
    }

    #[cfg(test)]
    pub fn with_times(mut self, times: Times) -> Self {
        self.times = times;
        self
    }

    #[cfg(test)]
    pub fn with_shm(mut self, shm: PathBuf) -> Self {
        self.shm = shm;
        self
    }

    fn get(&self, id: &JobId) -> Option<Arc<Live>> {
        self.live.lock().unwrap().get(id).cloned()
    }

    /// Something changed for a machine's task.
    pub fn wake(&self, machine: &str) {
        if let Some(w) = self.workers.lock().unwrap().get(machine) {
            w.notify_one();
        }
    }

    /// The test that runs on a machine.
    fn test_of(&self, machine: &str) -> Option<Arc<Live>> {
        let live = self.live.lock().unwrap();
        let mut tests = live.values().filter(|j| j.test.is_some());
        tests.find(|j| j.machine == machine).cloned()
    }

    /// Whether a machine has a job that waits or runs, or a test.
    pub fn has_open(&self, machine: &str) -> bool {
        let live = self.live.lock().unwrap();
        live.values().any(|j| j.machine == machine)
    }
}

/// Goes on with every job from before a restart.
pub fn spawn(app: &App) -> Result<()> {
    probe::clean(&app.jobs.shm);
    for row in app.db.open_jobs()? {
        // Only its remains on the worker are left.
        if row.state.is_final() {
            continue;
        }
        if row.test {
            // Its files are gone. The agent removes what it has of it.
            let over = Outcome::failed(State::Failed, Reason::Internal, "Driftwatch restarted");
            app.db.decide_job(&row.id, &over)?;
            app.db
                .end_job(&row.id, State::Failed, row.state == State::Queued)?;
            continue;
        }
        let waits = row.state == State::Queued;
        let live = add(app, row);
        if let Some(outcome) = live.outcome().filter(|_| waits) {
            end(app, &live, &outcome, true);
        }
    }
    for machine in app.db.job_machines()? {
        run::ensure(app, &machine);
    }
    let app = app.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = app.db.prune_jobs() {
                tracing::warn!("couldn't remove old jobs and their logs: {e:#}");
            }
            tokio::time::sleep(app.jobs.times.cleanup).await;
        }
    });
    Ok(())
}

fn add(app: &App, row: JobRow) -> Arc<Live> {
    let live = Live::new(row);
    let mut all = app.jobs.live.lock().unwrap();
    all.insert(live.id.clone(), Arc::clone(&live));
    drop(all);
    if live.test.is_none() {
        tokio::spawn(attend(app.clone(), Arc::clone(&live)));
    }
    live
}

/// Decides how a job ends. Only the first one counts. Its machine's task then removes it there.
fn decide(app: &App, live: &Arc<Live>, outcome: Outcome) {
    let outcome = app.db.decide_job(&live.id, &outcome).unwrap_or_else(|e| {
        tracing::error!("job {}: couldn't store how it ends: {e:#}", live.id);
        outcome
    });
    let first = live.decided.send_if_modified(|d| {
        let first = d.is_none();
        if first {
            *d = Some(outcome.clone());
        }
        first
    });
    if !first {
        return;
    }
    if let Some(test) = &live.test {
        probe::decided(app, live, test, &outcome);
    }
    if outcome.state != State::Done {
        // Nothing more reaches the submitter's files.
        live.cut_streams();
    }
    let waits = {
        let mut seat = live.seat.lock().unwrap();
        !std::mem::replace(&mut seat.taken, true)
    };
    if waits {
        end(app, live, &outcome, true);
    }
}

/// The job is over, and the submitter gets to know.
fn end(app: &App, live: &Arc<Live>, outcome: &Outcome, removed: bool) {
    if let Err(e) = app.db.end_job(&live.id, outcome.state, removed) {
        tracing::error!("job {}: couldn't store its end: {e:#}", live.id);
    }
    // Without the message, which is in the web UI: it can have an address, and MCP can read this log.
    let why = outcome.reason.map(|r| format!(" ({r:?})"));
    let why = why.unwrap_or_default();
    tracing::info!("job {}: {:?}{why}", live.id, outcome.state);
    live.cut_streams();
    app.jobs.live.lock().unwrap().remove(&live.id);
    live.change(|v| {
        v.state = outcome.state;
        v.ask = None;
        v.exit = Some(outcome.clone());
    });
    if live.test.is_some() {
        probe::over(app, live);
    }
}

/// The clocks of one job: for a submitter that is away, and for a job that waits too long. Both start again when
/// Driftwatch does, except that a job's waiting counts from its submission.
async fn attend(app: App, live: Arc<Live>) {
    let mut attached = live.attached.subscribe();
    let mut view = live.view.subscribe();
    let mut since = Instant::now();
    let within = live.spec.start_within.unwrap_or(DEFAULT_START_WITHIN);
    let waited = now().saturating_sub(live.created_at).max(0) as u64;
    let start_by = Instant::now() + Duration::from_secs(within.saturating_sub(waited));
    loop {
        if view.borrow_and_update().exit.is_some() {
            return;
        }
        let open = live.decided.borrow().is_none();
        let away = open && attached.borrow_and_update().is_none();
        let waits = open && !live.seat.lock().unwrap().taken;
        tokio::select! {
            _ = attached.changed() => since = Instant::now(),
            _ = view.changed() => {}
            () = tokio::time::sleep_until(since + app.jobs.times.away), if away => {
                decide(&app, &live, Outcome::failed(
                    State::Lost,
                    Reason::SubmitterAway,
                    "the submitter was away for too long",
                ));
            }
            () = tokio::time::sleep_until(start_by), if waits => {
                decide(&app, &live, Outcome::failed(
                    State::Failed,
                    Reason::StartTimeout,
                    format!("the job couldn't start within {within} s"),
                ));
            }
        }
    }
}

/// Whether the job can run at all, as the agent will check it again.
fn check(spec: &Spec) -> Result<(), Failure> {
    let bad = |m: &str| Err(Failure::new(Reason::BadRequest, m));
    if spec.version != driftwatch_proto::VERSION {
        return bad("Driftwatch doesn't know this version of the messages");
    }
    for time in [spec.timeout, spec.start_within].into_iter().flatten() {
        if !(1..=LONGEST).contains(&time) {
            return bad("a time has to be at least a second");
        }
    }
    let names: HashSet<&String> = spec.env_names.iter().collect();
    if names.len() != spec.env_names.len() {
        return bad("an environment variable is there twice");
    }
    let env = names
        .into_iter()
        .map(|n| (n.clone(), Secret(String::new())))
        .collect();
    let any = PortRange { first: 1, count: 1 };
    Job {
        image: spec.image.clone(),
        image_id: String::new(),
        args: spec.args.clone(),
        env,
        workdir: spec.workdir.clone(),
        user: spec.user,
        mounts: mounts(spec),
        scratch: spec.scratch.clone(),
        network: spec.network,
        cpus: spec.cpus,
        memory_mb: spec.memory_mb,
        port: any.first,
        export_path: Secret(format!("/{}", "x".repeat(32))),
        test: false,
    }
    .check(any)
}

fn mounts(spec: &Spec) -> Vec<Mount> {
    spec.mounts
        .iter()
        .map(|m| Mount {
            target: m.target.clone(),
            read_only: m.read_only,
        })
        .collect()
}

/// Waits for a value, without keeping hold of it.
async fn until<T>(receiver: &mut watch::Receiver<T>, is: impl FnMut(&T) -> bool) {
    // The sender lives as long as the job.
    let _ = receiver.wait_for(is).await;
}

/// For a job's id: letters and digits only.
fn random_id() -> JobId {
    JobId::try_from(crate::pki::hex(&rand::random::<[u8; 16]>())).expect("hex digits are an id")
}
