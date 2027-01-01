//! Jobs on the agent: the routes under `/v1/jobs`, and one task for each job that takes it from the pull to its end.
//!
//! The agent keeps nothing. After a start it holds its ports until the control server has said which jobs exist, and goes
//! on from what Docker says about their containers. It removes a job's containers only when it is told to, so that their
//! logs can still be read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use driftwatch_proto::{Network, Reason, Secret, User};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::Instant;

use super::dial::{Dial, Target};
use super::docker_jobs::{Container, Overview, Pull, Pulled, Synced, read_body};
use super::ports::{Live, Ports};
use super::registry::Login;
use super::unix::{Client, QUICK, Refused};
use super::{Failure, Job, JobId, Mount, PortRange, full_reference};
use crate::docker::now_micros;

/// Making the volumes and containers: `docker-jobs` has shorter limits for each of its steps.
const CREATE: Duration = Duration::from_secs(300);

pub struct Settings {
    /// The socket of `docker-jobs`.
    pub docker: PathBuf,
    /// This agent's fixed address. Mounts go there.
    pub address: Ipv4Addr,
    pub ports: PortRange,
}

/// How long things take, shorter in tests.
#[derive(Clone, Copy)]
struct Times {
    /// Without a byte from the submitter while the last writes are on their way.
    stall: Duration,
    /// Before something that failed is tried again.
    retry: Duration,
    /// For what `docker-jobs` says about the machine: while a mount hangs, it says nothing, and the control server waits.
    answer: Duration,
}

// ---- bodies ----

/// `POST /v1/jobs/{id}`. Unknown fields are refused, see [`Job`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartJob {
    pub image: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    pub user: User,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scratch: Vec<String>,
    #[serde(default)]
    pub network: Network,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    /// Seconds from the container's start.
    pub timeout: u64,
    /// The control server picks the one that was unused the longest: only it knows that after a restart.
    pub port: u16,
    pub export_path: Secret,
    pub data: Target,
    /// See [`Job::test`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
    /// For the pull only: nothing that makes a container gets it. Only for agents that know it (`Worker::logins`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<Login>,
}

/// A job that exists, in `PUT /v1/jobs`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KnownJob {
    pub port: u16,
    pub timeout: u64,
    /// May have a new token: the control server keeps only its hash.
    pub data: Target,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownJobs {
    pub jobs: BTreeMap<JobId, KnownJob>,
}

/// `GET /v1/jobs`
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worker {
    pub ready: bool,
    /// Why it can't run jobs.
    pub problem: Option<String>,
    /// The agent has started and doesn't know which jobs exist: it waits for `PUT /v1/jobs`.
    pub holding: bool,
    /// What Docker adds to the ids in containers.
    pub id_shift: u32,
    pub ports: PortRange,
    pub arch: String,
    pub cpus: u32,
    pub memory_mb: u64,
    /// It and its `docker-jobs` can run a test.
    #[serde(default)]
    pub tests: bool,
    /// Both know `StartJob::login`.
    #[serde(default)]
    pub logins: bool,
    pub jobs: Vec<Listed>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Listed {
    pub id: JobId,
    pub port: u16,
    #[serde(flatten)]
    pub status: Status,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Preparing,
    Running,
    /// The container has ended, and its last writes are on their way.
    Finishing,
    /// Without a `reason`: it ended by itself, and every write has arrived.
    Ended,
    /// It was told to go.
    Removing,
}

/// A job's whole state, and a line of `GET /v1/jobs/{id}/events`: whoever connects again has missed nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Unix microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// The image that the container is made from, once it is there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<String>,
    #[serde(default)]
    pub oom_killed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// ---- state ----

pub struct Jobs {
    docker: Client,
    address: Ipv4Addr,
    range: PortRange,
    ports: Ports,
    ids: Result<Ids, String>,
    /// When the machine started, in Unix seconds.
    booted_at: Option<i64>,
    /// Why the ports can't be listened on.
    deaf: Mutex<Option<String>>,
    state: Mutex<Inner>,
    times: Times,
}

struct Inner {
    holding: bool,
    /// Everything that may still have a container. A job goes from here only after its containers.
    jobs: HashMap<JobId, Known>,
}

struct Known {
    port: u16,
    live: Arc<Live>,
    status: watch::Sender<Status>,
    task: AbortHandle,
}

type Shared = Arc<Jobs>;

struct Problem(StatusCode, Failure);

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<Failure> for Problem {
    fn from(f: Failure) -> Self {
        Self(StatusCode::BAD_REQUEST, f)
    }
}

fn conflict(message: impl Into<String>) -> Problem {
    Problem(StatusCode::CONFLICT, Failure::bad(message))
}

fn failure(e: Refused) -> Failure {
    Failure::new(e.reason.unwrap_or(Reason::Internal), e.message)
}

/// The ids in this machine's containers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ids {
    /// What `userns-remap` adds to them.
    shift: u32,
    /// How many users and groups there are, from 0 on.
    users: u32,
    groups: u32,
}

impl Ids {
    /// The agent runs under the same Docker as the jobs, so theirs are the same.
    fn read() -> Result<Self, String> {
        let map = |name| {
            std::fs::read_to_string(format!("/proc/self/{name}"))
                .map_err(|e| format!("read /proc/self/{name}: {e}"))
                .and_then(|map| id_range(&map))
        };
        let ((shift, users), (_, groups)) = (map("uid_map")?, map("gid_map")?);
        Ok(Self {
            shift,
            users,
            groups,
        })
    }

    /// Docker says no more than that it can't change the owner of `/dev/stdout`. Who an image names is only known in there.
    fn check(self, user: User) -> Result<(), Failure> {
        let User::Ids { uid, gid } = user else {
            return Ok(());
        };
        for (what, id, count) in [("user", uid, self.users), ("group", gid, self.groups)] {
            if id >= count {
                return Err(Failure::bad(format!(
                    "the job can't run as its submitter's {what} id {id}: Docker shifts the ids of containers on this machine \
                     (userns-remap), and the highest one there is {}. Submit it as another {what}, or let it run as the image's \
                     own user (`dw run --user image`)",
                    count.saturating_sub(1)
                )));
            }
        }
        Ok(())
    }
}

/// The shift and the count, from a file like `/proc/self/uid_map`: lines of "first id inside, first id outside, count".
fn id_range(map: &str) -> Result<(u32, u32), String> {
    let mut lines = map.lines().map(|l| {
        l.split_whitespace()
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
    });
    match (lines.next(), lines.next()) {
        // One range from 0 on, so the shift is the same for every id.
        (Some(Ok(ids)), None) if ids.len() == 3 && ids[0] == 0 => Ok((ids[1], ids[2])),
        _ => Err("the ids of this machine's containers are shifted in more than one way".into()),
    }
}

/// Whether a container that has ended was started before the machine was. Its times are Docker's, in microseconds, and the
/// machine's are whole seconds: what Docker started right after boot is never older.
fn died_with_the_machine(started: i64, booted: Option<i64>) -> bool {
    booted.is_some_and(|b| started < b.saturating_mul(1_000_000))
}

/// Starts listening, and returns the routes.
pub fn routes(settings: Settings) -> Router {
    let times = Times {
        stall: Duration::from_secs(60),
        retry: Duration::from_secs(2),
        answer: Duration::from_secs(10),
    };
    let jobs = Arc::new(Jobs::new(settings, Ids::read(), times));
    tokio::spawn(Arc::clone(&jobs).listen());
    router(jobs)
}

fn router(jobs: Shared) -> Router {
    Router::new()
        .route("/v1/jobs", get(overview).put(known))
        // How long an answer takes. Not the id of a job, which is longer.
        .route("/v1/jobs/ping", get(async || StatusCode::NO_CONTENT))
        .route("/v1/jobs/{id}", post(start).delete(remove))
        .route("/v1/jobs/{id}/events", get(events))
        .layer(DefaultBodyLimit::max(4 << 20))
        .with_state(jobs)
}

fn job_id(id: String) -> Result<JobId, Failure> {
    JobId::try_from(id).map_err(Failure::bad)
}

fn check_timeout(timeout: u64) -> Result<(), Failure> {
    // A hundred years, so that no sum of times can overflow.
    (1..=100 * 365 * 86400)
        .contains(&timeout)
        .then_some(())
        .ok_or_else(|| Failure::bad("the timeout has to be at least a second"))
}

// None of these answers 404: the control server takes that for an agent that can't run jobs.

async fn overview(State(s): State<Shared>) -> Json<Worker> {
    Json(s.overview().await)
}

async fn known(State(s): State<Shared>, body: Bytes) -> Result<Json<Worker>, Problem> {
    let KnownJobs { jobs } = read_body(&body)?;
    s.know(jobs)?;
    Ok(Json(s.overview().await))
}

async fn start(
    State(s): State<Shared>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<StatusCode, Problem> {
    s.start(job_id(id)?, read_body(&body)?)?;
    Ok(StatusCode::ACCEPTED)
}

async fn remove(State(s): State<Shared>, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    let id = job_id(id)?;
    if s.state.lock().unwrap().holding {
        // The job's port isn't known, so it can't go dead first.
        return Err(conflict("PUT /v1/jobs has to say first which jobs exist"));
    }
    // In a task of its own, so that it ends even if the control server goes away.
    tokio::spawn(async move { s.remove(&id).await })
        .await
        .map_err(|e| Failure::new(Reason::Internal, e.to_string()))
        .and_then(|removed| removed.map_err(failure))
        .map_err(|f| Problem(StatusCode::BAD_GATEWAY, f))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn events(State(s): State<Shared>, Path(id): Path<String>) -> Result<Response, Problem> {
    let id = job_id(id)?;
    let status = s
        .state
        .lock()
        .unwrap()
        .jobs
        .get(&id)
        .map(|j| j.status.subscribe());
    let Some(mut status) = status else {
        return Err(Problem(
            StatusCode::GONE,
            Failure::bad("the agent doesn't know this job"),
        ));
    };
    let lines = async_stream::stream! {
        let mut tick = tokio::time::interval(crate::agent::HEARTBEAT);
        tick.reset();
        loop {
            let now = status.borrow_and_update().clone();
            yield line(&now);
            loop {
                tokio::select! {
                    // Ends when the job is removed.
                    changed = status.changed() => match changed {
                        Ok(()) => break,
                        Err(_) => return,
                    },
                    _ = tick.tick() => yield line(&serde_json::json!({"type": "ping"})),
                }
            }
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(lines),
    )
        .into_response())
}

fn line(value: &impl Serialize) -> Result<Bytes, Infallible> {
    let mut line = serde_json::to_vec(value).unwrap_or_default();
    line.push(b'\n');
    Ok(line.into())
}

impl Jobs {
    fn new(settings: Settings, ids: Result<Ids, String>, times: Times) -> Self {
        Self {
            docker: Client::new(settings.docker, "docker-jobs"),
            address: settings.address,
            range: settings.ports,
            ports: Ports::new(settings.ports),
            ids,
            booted_at: crate::host::booted_at(),
            deaf: Mutex::new(Some("the agent doesn't listen on its ports yet".into())),
            state: Mutex::new(Inner {
                holding: true,
                jobs: HashMap::new(),
            }),
            times,
        }
    }

    /// A wrong address mustn't take the machine's logs offline, so this goes on trying.
    async fn listen(self: Arc<Self>) {
        loop {
            match self.ports.listen(self.address).await {
                Ok(()) => {
                    let (first, last) = (self.range.first, self.range.first + self.range.count - 1);
                    tracing::info!("holding the jobs' ports {}:{first}-{last}", self.address);
                    *self.deaf.lock().unwrap() = None;
                    return;
                }
                Err(e) => {
                    let problem = format!("{e:#}");
                    let mut deaf = self.deaf.lock().unwrap();
                    if deaf.as_ref() != Some(&problem) {
                        tracing::warn!("can't run jobs: {problem}");
                        *deaf = Some(problem);
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn overview(&self) -> Worker {
        let docker = self
            .docker
            .get_within::<Overview>("/jobs", self.times.answer)
            .await;
        let deaf = self.deaf.lock().unwrap().clone();
        let problem = deaf
            .or_else(|| self.ids.clone().err())
            .or_else(|| match &docker {
                Err(e) => Some(e.to_string()),
                Ok(d) if (d.address, d.ports) != (self.address, self.range) => {
                    Some("the agent and docker-jobs have different addresses or ports".into())
                }
                // The submitter would take the jobs' users for strangers, and refuse them their files.
                Ok(d) if d.remapped && self.ids.as_ref().is_ok_and(|ids| ids.shift == 0) => Some(
                    "the agent runs with userns_mode: host, so it can't know how the ids of jobs are shifted"
                        .into(),
                ),
                Ok(d) => d.problem.clone(),
            });
        let state = self.state.lock().unwrap();
        let mut jobs: Vec<Listed> = state
            .jobs
            .iter()
            .map(|(id, job)| Listed {
                id: id.clone(),
                port: job.port,
                status: job.status.borrow().clone(),
            })
            .collect();
        jobs.sort_by(|a, b| a.id.cmp(&b.id));
        let (arch, cpus, memory_mb, tests, logins) = docker.map_or_else(
            |_| Default::default(),
            |d| (d.arch, d.cpus, d.memory_mb, d.tests, d.logins),
        );
        Worker {
            ready: problem.is_none(),
            problem,
            holding: state.holding,
            id_shift: self.ids.as_ref().map_or(0, |ids| ids.shift),
            ports: self.range,
            arch,
            cpus,
            memory_mb,
            tests,
            logins,
            jobs,
        }
    }

    fn start(self: &Arc<Self>, id: JobId, job: StartJob) -> Result<(), Problem> {
        check_timeout(job.timeout)?;
        let streams = Arc::new(Dial::new(id.clone(), &job.data)?);
        let (timeout, port, login) = (Duration::from_secs(job.timeout), job.port, job.login);
        let job = Job {
            image: job.image,
            // Known after the pull.
            image_id: String::new(),
            args: job.args,
            env: job.env,
            workdir: job.workdir,
            user: job.user,
            mounts: job.mounts,
            scratch: job.scratch,
            network: job.network,
            cpus: job.cpus,
            memory_mb: job.memory_mb,
            port,
            export_path: job.export_path,
            test: job.test,
        };
        job.check(self.range)?;
        if let Some(login) = &login {
            if job.test {
                return Err(Failure::bad("a test pulls nothing, so it has no login").into());
            }
            login.check(&full_reference(&job.image)?)?;
        }
        let deaf = self.deaf.lock().unwrap().clone();
        let ids = match deaf {
            Some(problem) => Err(problem),
            None => self.ids.clone(),
        };
        let ids = ids.map_err(|problem| {
            let failure = Failure::new(Reason::Internal, problem);
            Problem(StatusCode::SERVICE_UNAVAILABLE, failure)
        })?;
        ids.check(job.user)?;

        let mut state = self.state.lock().unwrap();
        if state.holding {
            return Err(conflict("PUT /v1/jobs has to say first which jobs exist"));
        }
        if state.jobs.contains_key(&id) {
            return Err(conflict("the job exists already"));
        }
        let live = Live::new(
            id.clone(),
            Arc::clone(&streams) as Arc<dyn super::ports::Streams>,
        );
        if !self.ports.live(port, &live) {
            return Err(conflict(format!("another job has port {port}")));
        }
        tracing::info!("job {id}: starting {}", job.image);
        let new = New {
            job,
            login,
            streams,
        };
        self.add(&mut state, id, port, live, Some(new), timeout);
        Ok(())
    }

    /// The jobs that exist, and no others. Checks all of them before it changes anything.
    fn know(self: &Arc<Self>, known: BTreeMap<JobId, KnownJob>) -> Result<(), Problem> {
        let mut ports = HashSet::new();
        let mut checked = vec![];
        for (id, job) in known {
            check_timeout(job.timeout)?;
            if !self.range.contains(job.port) || !ports.insert(job.port) {
                return Err(Failure::bad(format!("port {} can't be used", job.port)).into());
            }
            checked.push((id.clone(), job.port, job.timeout, Dial::new(id, &job.data)?));
        }
        let mut state = self.state.lock().unwrap();
        for (id, port, ..) in &checked {
            let other = state
                .jobs
                .iter()
                .any(|(i, j)| (i == id) != (j.port == *port));
            if other {
                return Err(conflict(format!("job {id} isn't the one on port {port}")));
            }
        }
        let listed: HashSet<JobId> = checked.iter().map(|(id, ..)| id.clone()).collect();
        for (id, port, timeout, streams) in checked {
            if let Some(job) = state.jobs.get(&id) {
                job.live.use_streams(Arc::new(streams));
                continue;
            }
            let live = Live::new(id.clone(), Arc::new(streams));
            self.ports.live(port, &live);
            tracing::info!("job {id}: going on with it on port {port}");
            let timeout = Duration::from_secs(timeout);
            self.add(&mut state, id, port, live, None, timeout);
        }
        state.holding = false;
        self.ports.release();
        let unlisted: Vec<JobId> = state
            .jobs
            .keys()
            .filter(|id| !listed.contains(id))
            .cloned()
            .collect();
        drop(state);
        tokio::spawn(Arc::clone(self).sweep(unlisted));
        Ok(())
    }

    /// Removes jobs that the control server didn't list, and everything of a job in Docker that the agent doesn't know:
    /// nobody else would.
    async fn sweep(self: Arc<Self>, unlisted: Vec<JobId>) {
        for id in &unlisted {
            self.remove_surely(id).await;
        }
        loop {
            // Asked before the agent's own list: a job is on that one before Docker has anything of it.
            match self.docker.get::<Overview>("/jobs").await {
                Ok(docker) => {
                    for job in docker.jobs {
                        if !self.state.lock().unwrap().jobs.contains_key(&job.id) {
                            self.remove_surely(&job.id).await;
                        }
                    }
                    return;
                }
                Err(e) => tracing::warn!("can't look for old jobs yet: {e}"),
            }
            tokio::time::sleep(self.times.retry).await;
        }
    }

    async fn remove_surely(&self, id: &JobId) {
        tracing::info!("job {id}: nobody knows it any more");
        while let Err(e) = self.remove(id).await {
            tracing::warn!("job {id}: {e}");
            tokio::time::sleep(self.times.retry).await;
        }
    }

    /// The port goes dead first. Then nothing in the containers can hang, and what Docker deletes stays on this machine.
    async fn remove(&self, id: &JobId) -> Result<(), Refused> {
        {
            let state = self.state.lock().unwrap();
            if let Some(job) = state.jobs.get(id) {
                job.task.abort();
                self.ports.dead(job.port, id);
                job.status.send_modify(|s| s.phase = Phase::Removing);
            }
        }
        let path = format!("/jobs/{id}");
        self.docker
            .bytes(Method::DELETE, &path, None::<&()>, Some(CREATE))
            .await?;
        if self.state.lock().unwrap().jobs.remove(id).is_some() {
            tracing::info!("job {id}: removed");
        }
        Ok(())
    }

    /// Starts the job's task: from its description, or without one from what Docker has of it.
    fn add(
        self: &Arc<Self>,
        state: &mut Inner,
        id: JobId,
        port: u16,
        live: Arc<Live>,
        job: Option<New>,
        timeout: Duration,
    ) {
        let status = watch::Sender::new(Status {
            phase: Phase::Preparing,
            detail: None,
            started_at: None,
            exit_code: None,
            image_id: None,
            oom_killed: false,
            reason: None,
            message: None,
        });
        let run = Run {
            jobs: Arc::clone(self),
            id: id.clone(),
            port,
            live: Arc::clone(&live),
            status: status.clone(),
            timeout,
        };
        let task = tokio::spawn(run.run(job)).abort_handle();
        let known = Known {
            port,
            live,
            status,
            task,
        };
        state.jobs.insert(id, known);
    }
}

/// A job that Docker has nothing of yet.
struct New {
    job: Job,
    login: Option<Login>,
    streams: Arc<Dial>,
}

/// The task of one job.
struct Run {
    jobs: Shared,
    id: JobId,
    port: u16,
    live: Arc<Live>,
    status: watch::Sender<Status>,
    timeout: Duration,
}

impl Run {
    async fn run(self, job: Option<New>) {
        let ended = match job {
            Some(new) => self.begin(new).await,
            None => self.resume().await,
        };
        let failure = match ended {
            Ok(()) => {
                // The port stays as it is until the submitter has synced its files and the job is removed.
                self.set(|s| s.phase = Phase::Ended);
                tracing::info!("job {}: ended, every write has arrived", self.id);
                return;
            }
            Err(failure) => failure,
        };
        self.jobs.ports.dead(self.port, &self.id);
        tracing::info!("job {}: failed: {failure}", self.id);
        self.set(|s| {
            s.phase = Phase::Ended;
            s.detail = None;
            s.reason = Some(failure.reason);
            s.message = Some(failure.message);
        });
    }

    fn set(&self, change: impl FnOnce(&mut Status)) {
        self.status.send_if_modified(|s| {
            let stays = s.phase != Phase::Removing;
            if stays {
                change(s);
            }
            stays
        });
    }

    fn path(&self, rest: &str) -> String {
        format!("/jobs/{}{rest}", self.id)
    }

    async fn pause(&self) {
        tokio::time::sleep(self.jobs.times.retry).await;
    }

    async fn begin(&self, new: New) -> Result<(), Failure> {
        let New {
            mut job,
            login,
            streams,
        } = new;
        let docker = &self.jobs.docker;
        if !job.mounts.is_empty() {
            streams.check().await?;
        }
        if job.test {
            self.set(|s| s.detail = Some("mounting the files".into()));
        } else {
            self.set(|s| s.detail = Some("pulling the image".into()));
            // Gone with the end of the pull.
            let pull = Pull {
                image: job.image.clone(),
                login,
            };
            let pulled: Pulled = docker
                .json(Method::POST, "/images/pull", Some(&pull), None)
                .await
                .map_err(failure)?;
            self.set(|s| {
                s.detail = pulled.note.or(Some("mounting the files".into()));
                s.image_id = Some(pulled.image_id.clone());
            });
            job.image_id = pulled.image_id;
        }
        docker
            .bytes(Method::PUT, &self.path(""), Some(&job), Some(CREATE))
            .await
            .map_err(failure)?;
        // The values of its variables aren't needed any more.
        drop(job);
        let start = Instant::now();
        docker
            .bytes(
                Method::POST,
                &self.path("/start"),
                None::<&()>,
                Some(CREATE),
            )
            .await
            .map_err(failure)?;
        let Some(container) = self.container().await else {
            return Err(Failure::new(
                Reason::Internal,
                "the job's container is gone",
            ));
        };
        self.supervise(container, start + self.timeout).await
    }

    /// After a restart of the agent.
    async fn resume(&self) -> Result<(), Failure> {
        let container = self.container().await;
        let Some(container) = container.filter(|c| c.state != "created") else {
            return Err(Failure::new(
                Reason::Internal,
                "the agent restarted before the job's container was started",
            ));
        };
        let started = container.started_at.unwrap_or_else(now_micros);
        if container.has_ended() && died_with_the_machine(started, self.jobs.booted_at) {
            return Err(Failure::new(
                Reason::MachineLost,
                "the machine restarted while the job ran",
            ));
        }
        let ran = |until: i64| Duration::from_micros(until.saturating_sub(started).max(0) as u64);
        if container.has_ended() && ran(container.finished_at.unwrap_or(started)) >= self.timeout {
            // It was this agent that ended it, before its restart.
            return Err(self.took_too_long());
        }
        let left = self.timeout.saturating_sub(ran(now_micros()));
        self.supervise(container, Instant::now() + left).await
    }

    /// What Docker says about the job's container. Waits for an answer.
    async fn container(&self) -> Option<Container> {
        loop {
            match self.jobs.docker.get::<Overview>("/jobs").await {
                Ok(docker) => {
                    let found = docker.jobs.into_iter().find(|j| j.id == self.id);
                    return found.and_then(|j| j.container);
                }
                Err(e) => tracing::debug!("job {}: {e}", self.id),
            }
            self.pause().await;
        }
    }

    async fn supervise(&self, container: Container, deadline: Instant) -> Result<(), Failure> {
        self.set(|s| {
            s.phase = Phase::Running;
            s.started_at = container.started_at;
            // A note about the image stays.
            s.detail = s.detail.take().filter(|d| d != "mounting the files");
        });
        let container = tokio::select! {
            ended = self.wait(container) => ended?,
            () = tokio::time::sleep_until(deadline) => {
                // As for a cancelled job: a process that is killed while it writes would hang on a live port.
                self.jobs.ports.dead(self.port, &self.id);
                self.kill().await;
                return Err(self.took_too_long());
            }
        };
        self.set(|s| {
            s.phase = Phase::Finishing;
            s.exit_code = Some(container.exit_code);
            s.oom_killed = container.oom_killed;
        });
        tokio::select! {
            synced = self.sync() => match synced {
                Synced { confirmed: true, .. } => Ok(()),
                Synced { message, .. } => Err(Failure::new(
                    Reason::WritesUnconfirmed,
                    message.unwrap_or_else(|| "a write was lost".into()),
                )),
            },
            () = self.stalled() => Err(Failure::new(
                Reason::WritesUnconfirmed,
                "the submitter stopped taking the job's last writes",
            )),
        }
    }

    /// Until the container has ended. Docker and `docker-jobs` may restart in between.
    async fn wait(&self, mut container: Container) -> Result<Container, Failure> {
        while !container.has_ended() {
            let ended = self
                .jobs
                .docker
                .json(Method::GET, &self.path("/wait"), None::<&()>, None)
                .await;
            match ended {
                Ok(ended) => container = ended,
                Err(e) if e.is(StatusCode::NOT_FOUND) => {
                    return Err(Failure::new(
                        Reason::Internal,
                        "somebody removed the job's container",
                    ));
                }
                Err(e) => {
                    tracing::debug!("job {}: {e}", self.id);
                    self.pause().await;
                }
            }
        }
        Ok(container)
    }

    async fn kill(&self) {
        while let Err(e) = self
            .jobs
            .docker
            .bytes(
                Method::POST,
                &self.path("/kill"),
                None::<&()>,
                Some(2 * QUICK),
            )
            .await
        {
            tracing::warn!("job {}: {e}", self.id);
            self.pause().await;
        }
    }

    async fn sync(&self) -> Synced {
        loop {
            let synced = self
                .jobs
                .docker
                .json(Method::POST, &self.path("/sync"), None::<&()>, None)
                .await;
            match synced {
                Ok(synced) => return synced,
                // `stalled` ends this if it goes on.
                Err(e) => tracing::debug!("job {}: {e}", self.id),
            }
            self.pause().await;
        }
    }

    /// Resolves when the submitter hasn't answered anything for too long.
    async fn stalled(&self) {
        let stall = self.jobs.times.stall;
        let (mut answered, mut since) = (self.live.answered(), Instant::now());
        while since.elapsed() < stall {
            tokio::time::sleep(stall / 60).await;
            let now = self.live.answered();
            if now != answered {
                (answered, since) = (now, Instant::now());
            }
        }
    }

    fn took_too_long(&self) -> Failure {
        let message = format!("the job ran for more than {} s", self.timeout.as_secs());
        Failure::new(Reason::Timeout, message)
    }
}

#[cfg(test)]
pub mod tests;
