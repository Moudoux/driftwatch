//! `docker-jobs`: the only process that can start job containers. It has Docker's socket and no network, and takes
//! descriptions of jobs from the agent over a Unix socket. It never passes on a body that it was sent: every request to
//! Docker is written here, and only for containers and volumes that are named and labelled as a job's.

use std::collections::{BTreeMap, HashMap};
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use driftwatch_proto::{Network, Reason, User};
use http_body_util::BodyExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};

use super::registry::{self, Login};
use super::unix::{Client, QUICK, Refused};
use super::{Failure, Job, JobId, PortRange, full_reference, keeper, tester};
use crate::docker::{Decoder, parse_ts};

/// On every container and volume of a job, with the job's id.
pub const LABEL: &str = "driftwatch.job";
/// What the submitter called the image.
const IMAGE_LABEL: &str = "driftwatch.job.image";
/// The Docker network for jobs. Setting up a worker makes it, together with its firewall rules.
const NETWORK: &str = "driftwatch-jobs";

/// Everything but the address, the ports and the path. See "Mounts" in docs/JOBS.md.
const MOUNT_OPTIONS: &str = "nfsvers=3,proto=tcp,mountproto=tcp,hard,nolock,nosuid,nodev,noresvport,rsize=1048576,wsize=1048576,acregmin=1,acregmax=5,acdirmin=1,acdirmax=5,nconnect=4";

/// Starting a container includes mounting its volumes.
const START: Duration = Duration::from_secs(120);
/// How long the keeper may take to open the mounts.
const READY: Duration = Duration::from_secs(60);
/// Docker itself gives up a kill after 12 seconds.
const REMOVE: Duration = Duration::from_secs(60);

pub struct Settings {
    /// Docker's socket.
    pub docker: PathBuf,
    /// Where the agent connects.
    pub listen: PathBuf,
    /// The agent's address and ports: the only NFS server that volumes are made for.
    pub address: Ipv4Addr,
    pub ports: PortRange,
}

// ---- answers ----

/// `GET /jobs`
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Overview {
    pub ready: bool,
    /// Why no job can be started.
    pub problem: Option<String>,
    pub address: Ipv4Addr,
    pub ports: PortRange,
    /// As in images: `amd64`, `arm64`.
    pub arch: String,
    pub cpus: u32,
    pub memory_mb: u64,
    /// Docker shifts the ids of containers (`userns-remap`).
    #[serde(default)]
    pub remapped: bool,
    /// It knows `Job::test`.
    #[serde(default)]
    pub tests: bool,
    /// It knows `Pull::login`.
    #[serde(default)]
    pub logins: bool,
    pub jobs: Vec<Found>,
}

/// What Docker has of a job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Found {
    pub id: JobId,
    pub container: Option<Container>,
    pub keeper: Option<Container>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Container {
    /// created, running, paused, restarting, removing, exited, dead
    pub state: String,
    pub exit_code: i64,
    pub oom_killed: bool,
    /// Unix microseconds.
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

impl Container {
    pub fn has_ended(&self) -> bool {
        matches!(self.state.as_str(), "exited" | "dead")
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pull {
    pub image: String,
    /// Left out without one, or an older `docker-jobs` refuses every pull.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<Login>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pulled {
    pub image_id: String,
    /// Something the submitter should know.
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Synced {
    /// Every write has reached the submitter.
    pub confirmed: bool,
    pub message: Option<String>,
}

// ---- what Docker says ----

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawInfo {
    #[serde(default)]
    mem_total: u64,
    #[serde(default, rename = "NCPU")]
    ncpu: u32,
    #[serde(default)]
    security_options: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawVersion {
    arch: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawNetwork {
    #[serde(default)]
    driver: String,
    #[serde(default)]
    options: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawImage {
    id: String,
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    os: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawInspect {
    #[serde(default)]
    image: String,
    state: RawState,
    config: RawConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawConfig {
    #[serde(default)]
    labels: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawState {
    #[serde(default)]
    status: String,
    #[serde(default)]
    exit_code: i64,
    #[serde(default, rename = "OOMKilled")]
    oom_killed: bool,
    #[serde(default)]
    started_at: String,
    #[serde(default)]
    finished_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawListed {
    #[serde(default)]
    labels: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawVolume {
    name: String,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    options: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawVolumes {
    #[serde(default)]
    volumes: Option<Vec<RawVolume>>,
}

impl From<RawState> for Container {
    fn from(s: RawState) -> Self {
        // Docker writes the year 1 for "not yet".
        let time = |t: String| parse_ts(t.as_bytes()).filter(|t| *t > 0);
        Self {
            state: s.status,
            exit_code: s.exit_code,
            oom_killed: s.oom_killed,
            started_at: time(s.started_at),
            finished_at: time(s.finished_at),
        }
    }
}

// ---- names and requests ----

pub fn container_name(id: &JobId) -> String {
    format!("driftwatch-job-{id}")
}

fn keeper_name(id: &JobId) -> String {
    format!("driftwatch-job-{id}-keeper")
}

/// The job that a container belongs to. By the label, and its name has to fit: an image can have any label, and would hide
/// its containers with it.
pub fn job_of(name: &str, labels: &HashMap<String, String>) -> Option<JobId> {
    let id = JobId::try_from(labels.get(LABEL)?.clone()).ok()?;
    (name == container_name(&id) || name == keeper_name(&id)).then_some(id)
}

fn mount_name(id: &JobId, n: usize) -> String {
    format!("driftwatch-job-{id}-mount-{n}")
}

fn scratch_name(id: &JobId, n: usize) -> String {
    format!("driftwatch-job-{id}-scratch-{n}")
}

/// Always without a copy. Docker would otherwise write the image's files into the submitter's folder, and give a scratch
/// folder the owner and mode that the image's folder has.
fn volume_mount(source: String, target: &str, read_only: bool) -> Value {
    json!({
        "Type": "volume", "Source": source, "Target": target, "ReadOnly": read_only,
        "VolumeOptions": {"NoCopy": true},
    })
}

fn volume_requests(id: &JobId, job: &Job, settings: &Settings) -> Vec<Value> {
    let labels = json!({LABEL: id});
    let (address, port) = (settings.address, job.port);
    let mounts = (0..job.mounts.len()).map(|n| {
        json!({
            "Name": mount_name(id, n), "Driver": "local", "Labels": labels,
            "DriverOpts": {
                "type": "nfs",
                "device": format!(":{}/{n}", job.export_path.0),
                "o": format!("addr={address},port={port},mountport={port},{MOUNT_OPTIONS}"),
            },
        })
    });
    let scratch = (0..job.scratch.len()).map(|n| {
        json!({"Name": scratch_name(id, n), "Driver": "local", "Labels": labels, "DriverOpts": {}})
    });
    mounts.chain(scratch).collect()
}

fn logs() -> Value {
    json!({"Type": "local", "Config": {"max-size": "10m", "max-file": "3"}})
}

/// Why a container doesn't start. Of a mount that failed, Docker quotes everything, also the path that is a secret.
fn brief(error: &str) -> String {
    // The submitter's own ids are checked by the agent. Those of an image can be names, which only Docker looks up.
    if let Some((_, why)) = error.split_once("unable to setup user: ")
        && why.contains("invalid argument")
    {
        return "the image's user or group has an id that doesn't exist in containers on this machine: Docker shifts their ids \
                (userns-remap), and the highest one is usually 65535"
            .into();
    }
    match error.split_once("failed to mount local volume: ") {
        Some((_, mount)) => {
            let why = mount.rsplit(": ").next().unwrap_or_default();
            format!("Docker couldn't mount the files: {why}")
        }
        None => error.into(),
    }
}

fn keeper_request(id: &JobId, job: &Job, image: &str) -> Value {
    let (m, s) = (job.mounts.len(), job.scratch.len());
    let mounts = (0..m)
        .map(|n| {
            volume_mount(
                mount_name(id, n),
                &format!("{}/{n}", keeper::MOUNTS),
                job.mounts[n].read_only,
            )
        })
        .chain((0..s).map(|n| {
            volume_mount(
                scratch_name(id, n),
                &format!("{}/{n}", keeper::SCRATCH),
                false,
            )
        }))
        .collect::<Vec<_>>();
    json!({
        "Image": image,
        "Entrypoint": ["/usr/local/bin/driftwatch"],
        "Cmd": ["keeper", "--mounts", m.to_string(), "--scratch", s.to_string()],
        "User": "0:0",
        "Labels": {LABEL: id},
        // The image's own one asks for a server.
        "Healthcheck": {"Test": ["NONE"]},
        "HostConfig": {
            "Mounts": mounts,
            "NetworkMode": "none",
            "ReadonlyRootfs": true,
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"],
            "Memory": 64 << 20,
            "MemorySwap": 64 << 20,
            "PidsLimit": 64,
            "RestartPolicy": {"Name": "no"},
            "LogConfig": logs(),
        },
    })
}

/// Instead of a job's container. As container root, which the submitter takes for the job's user: Driftwatch's own id may be one
/// that containers here can't have.
fn test_request(id: &JobId, image: &str) -> Value {
    json!({
        "Image": image,
        "Entrypoint": ["/usr/local/bin/driftwatch"],
        "Cmd": ["job-test"],
        "User": "0:0",
        "Labels": {LABEL: id},
        "Healthcheck": {"Test": ["NONE"]},
        "HostConfig": {
            "Mounts": [volume_mount(mount_name(id, 0), tester::FILES, false)],
            "NetworkMode": "none",
            "ReadonlyRootfs": true,
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"],
            // Its files, in its own memory and in the cache.
            "Memory": 256 << 20,
            "MemorySwap": 256 << 20,
            "PidsLimit": 64,
            "RestartPolicy": {"Name": "no"},
            "LogConfig": logs(),
        },
    })
}

fn container_request(id: &JobId, job: &Job, machine: &Machine) -> Value {
    let mounts = job
        .mounts
        .iter()
        .enumerate()
        .map(|(n, m)| volume_mount(mount_name(id, n), &m.target, m.read_only))
        .chain(
            job.scratch
                .iter()
                .enumerate()
                .map(|(n, target)| volume_mount(scratch_name(id, n), target, false)),
        )
        .collect::<Vec<_>>();
    let memory = job.memory_mb.map_or(machine.memory / 10 * 8, |m| m << 20);
    let cpus = job.cpus.unwrap_or(f64::from(machine.cpus));
    let mut request = json!({
        "Image": job.image_id,
        "Env": job.env.iter().map(|(k, v)| format!("{k}={}", v.0)).collect::<Vec<_>>(),
        "Labels": {LABEL: id, IMAGE_LABEL: job.image},
        "HostConfig": {
            "Mounts": mounts,
            "NetworkMode": match job.network {
                Network::Internet => NETWORK,
                Network::None => "none",
            },
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"],
            "Memory": memory,
            // Equal means no swap. Docker otherwise allows as much again.
            "MemorySwap": memory,
            "NanoCpus": (cpus * 1e9) as i64,
            "PidsLimit": 4096,
            "RestartPolicy": {"Name": "no"},
            "LogConfig": logs(),
        },
    });
    // Left out, they are the image's own.
    if !job.args.is_empty() {
        request["Cmd"] = json!(job.args);
    }
    if let Some(dir) = &job.workdir {
        request["WorkingDir"] = json!(dir);
    }
    if let User::Ids { uid, gid } = job.user {
        request["User"] = json!(format!("{uid}:{gid}"));
    }
    request
}

// ---- the server ----

struct Machine {
    arch: String,
    cpus: u32,
    /// Bytes.
    memory: u64,
    remapped: bool,
}

struct Server {
    settings: Settings,
    docker: Client,
    /// This container's id, to find the image for the keeper.
    hostname: String,
    /// Making and removing one job's things never overlap.
    busy: Mutex<HashMap<JobId, Arc<tokio::sync::Mutex<()>>>>,
}

type Shared = Arc<Server>;

struct Problem(StatusCode, Failure);

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<Failure> for Problem {
    fn from(f: Failure) -> Self {
        let status = match f.reason {
            Reason::BadRequest => StatusCode::BAD_REQUEST,
            Reason::Internal => StatusCode::BAD_GATEWAY,
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        };
        Self(status, f)
    }
}

fn internal(e: impl std::fmt::Display) -> Failure {
    Failure::new(Reason::Internal, e.to_string())
}

fn conflict(message: impl Into<String>) -> Problem {
    Problem(StatusCode::CONFLICT, Failure::bad(message))
}

pub async fn run(settings: Settings) -> Result<()> {
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .context("read the container's host name")?
        .trim()
        .to_string();
    let listen = settings.listen.clone();
    let docker = settings.docker.clone();
    let server = Arc::new(Server::new(settings, hostname));
    match server.machine().await {
        Ok((_, None)) => tracing::info!("ready to start jobs"),
        Ok((_, Some(problem))) => tracing::warn!("can't start jobs yet: {problem}"),
        Err(e) => tracing::warn!("Docker is not reachable yet: {e}"),
    }
    // A killed process leaves its socket behind.
    match std::fs::remove_file(&listen) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("remove the old {}", listen.display()));
        }
        _ => {}
    }
    let listener =
        UnixListener::bind(&listen).with_context(|| format!("listen on {}", listen.display()))?;
    // Who can connect can start containers. The agent has to run as the same user.
    std::fs::set_permissions(&listen, std::fs::Permissions::from_mode(0o600))?;
    tracing::info!("docker-jobs listening on {}", listen.display());
    tokio::select! {
        served = axum::serve(listener, router(server)) => served.context("serve"),
        () = crate::shutdown_signal() => Ok(()),
        () = cut_off(&docker, Duration::from_secs(5), Duration::from_secs(30)) => anyhow::bail!(
            "nothing listens on {} any more, so this ends to be started again with the new socket",
            docker.display()
        ),
    }
}

/// Resolves once nobody has listened on Docker's socket for `limit`. An upgrade of Docker makes a new socket, and a container
/// that mounts the file keeps the old one until it starts again: the end of a running job would never be noticed. Nothing is
/// lost by ending, since everything about a job is in Docker, and the agent asks again until there is an answer.
async fn cut_off(docker: &std::path::Path, every: Duration, limit: Duration) {
    let mut since = None;
    loop {
        match UnixStream::connect(docker).await {
            Ok(_) => since = None,
            Err(_) if since.get_or_insert_with(Instant::now).elapsed() >= limit => return,
            Err(_) => {}
        }
        tokio::time::sleep(every).await;
    }
}

fn router(server: Shared) -> Router {
    Router::new()
        .route("/jobs", get(overview))
        .route("/images/pull", post(pull))
        .route("/jobs/{id}", put(create).delete(remove))
        .route("/jobs/{id}/start", post(start))
        .route("/jobs/{id}/wait", get(wait))
        .route("/jobs/{id}/sync", post(sync))
        .route("/jobs/{id}/kill", post(kill))
        .layer(DefaultBodyLimit::max(4 << 20))
        .with_state(server)
}

/// Reads a body. The message says where it is wrong, not what is there, which could be a secret.
pub fn read_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, Failure> {
    serde_json::from_slice(body).map_err(|e| {
        let text = e.to_string();
        // Names of fields are no secrets, and this is what a newer agent runs into.
        let what = if text.starts_with("unknown field") {
            text.split(',').next().unwrap_or_default()
        } else {
            "not valid"
        };
        Failure::bad(format!(
            "the description of the job: {what} (line {}, byte {})",
            e.line(),
            e.column()
        ))
    })
}

fn job_id(id: String) -> Result<JobId, Failure> {
    JobId::try_from(id).map_err(Failure::bad)
}

async fn overview(State(s): State<Shared>) -> Result<Json<Overview>, Problem> {
    let (machine, problem) = s.machine().await?;
    Ok(Json(Overview {
        ready: problem.is_none(),
        problem,
        address: s.settings.address,
        ports: s.settings.ports,
        arch: machine.arch,
        cpus: machine.cpus,
        memory_mb: machine.memory >> 20,
        remapped: machine.remapped,
        tests: true,
        logins: true,
        jobs: s.jobs().await?,
    }))
}

async fn pull(State(s): State<Shared>, body: Bytes) -> Result<Json<Pulled>, Problem> {
    let wanted: Pull = read_body(&body)?;
    let image = full_reference(&wanted.image)?;
    if let Some(login) = &wanted.login {
        login.check(&image)?;
    }
    Ok(Json(s.pull(&image, wanted.login.as_ref()).await?))
}

async fn create(
    State(s): State<Shared>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<StatusCode, Problem> {
    let id = job_id(id)?;
    let job: Job = read_body(&body)?;
    job.check(s.settings.ports)?;
    // In a task of its own: if the agent goes away, what Docker is doing for it still ends before a `DELETE` begins.
    let made = tokio::spawn(async move {
        let busy = s.busy(&id);
        let _busy = busy.lock().await;
        s.create(&id, &job).await
    });
    made.await.map_err(internal)??;
    Ok(StatusCode::CREATED)
}

async fn start(State(s): State<Shared>, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    let id = job_id(id)?;
    let found = s.found(&id).await?;
    if found
        .container
        .as_ref()
        .is_none_or(|c| c.state != "created")
    {
        return Err(conflict("the job isn't waiting for its start"));
    }
    // Without it, nobody would notice lost writes.
    if found.keeper.is_none_or(|k| k.state != "running") {
        return Err(Failure::new(Reason::MountFailed, "the keeper isn't running").into());
    }
    let path = format!("/containers/{}/start", container_name(&id));
    s.docker
        .bytes(Method::POST, &path, None::<&()>, Some(START))
        .await
        .map_err(|e| Failure::new(Reason::ContainerFailed, brief(&e.to_string())))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Answers once the job's container has ended.
async fn wait(State(s): State<Shared>, Path(id): Path<String>) -> Result<Json<Container>, Problem> {
    let id = job_id(id)?;
    Ok(Json(s.wait(&id, &container_name(&id)).await?))
}

async fn sync(State(s): State<Shared>, Path(id): Path<String>) -> Result<Json<Synced>, Problem> {
    let id = job_id(id)?;
    let found = s.found(&id).await?;
    if !found.container.is_some_and(|c| c.has_ended()) {
        return Err(conflict("the job hasn't ended"));
    }
    let name = keeper_name(&id);
    let Some(keeper) = found.keeper else {
        return Ok(Json(Synced {
            confirmed: false,
            message: Some("the keeper is gone".into()),
        }));
    };
    if keeper.state == "running" {
        let path = format!("/containers/{name}/kill?signal=SIGUSR1");
        let sent = s
            .docker
            .bytes(Method::POST, &path, None::<&()>, Some(QUICK))
            .await;
        match sent {
            // It may have ended in between.
            Err(e) if !e.is(StatusCode::CONFLICT) => return Err(internal(e).into()),
            _ => {}
        }
    }
    let keeper = s.wait(&id, &name).await?;
    let confirmed = keeper.exit_code == 0;
    let message = if confirmed {
        None
    } else {
        let said = s.keeper_output(&name).await.unwrap_or_default();
        let said = said
            .iter()
            .filter(|l| *l != keeper::READY)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        Some(if said.is_empty() {
            format!("the keeper ended with {}", keeper.exit_code)
        } else {
            said
        })
    };
    Ok(Json(Synced { confirmed, message }))
}

async fn kill(State(s): State<Shared>, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    let id = job_id(id)?;
    let name = container_name(&id);
    if s.inspect(&id, &name).await?.is_some() {
        let path = format!("/containers/{name}/kill");
        let killed = s
            .docker
            .bytes(Method::POST, &path, None::<&()>, Some(REMOVE))
            .await;
        match killed {
            Err(e) if e.is(StatusCode::CONFLICT) || e.is(StatusCode::NOT_FOUND) => {}
            Err(e) => return Err(internal(e).into()),
            Ok(_) => {}
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The agent has made the job's port dead before this: Docker deletes a volume with everything in it.
async fn remove(State(s): State<Shared>, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    let id = job_id(id)?;
    let removed = tokio::spawn(async move {
        let busy = s.busy(&id);
        let lock = busy.lock().await;
        let removed = s.remove(&id).await;
        drop(lock);
        s.busy
            .lock()
            .unwrap()
            .retain(|_, b| Arc::strong_count(b) > 1);
        removed
    });
    removed.await.map_err(internal)??;
    Ok(StatusCode::NO_CONTENT)
}

impl Server {
    fn new(settings: Settings, hostname: String) -> Self {
        Self {
            docker: Client::new(settings.docker.clone(), "Docker"),
            settings,
            hostname,
            busy: Mutex::default(),
        }
    }

    fn busy(&self, id: &JobId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.busy.lock().unwrap().entry(id.clone()).or_default())
    }

    /// The machine, and why it can't run jobs, if so.
    async fn machine(&self) -> Result<(Machine, Option<String>), Failure> {
        let (info, version): (RawInfo, RawVersion) =
            tokio::try_join!(self.docker.get("/info"), self.docker.get("/version"))
                .map_err(internal)?;
        let has = |name: &str| info.security_options.iter().any(|o| o.starts_with(name));
        let machine = Machine {
            arch: version.arch,
            cpus: info.ncpu,
            memory: info.mem_total,
            remapped: has("name=userns"),
        };
        if has("name=rootless") {
            let problem = "Docker is rootless here, and can't mount NFS";
            return Ok((machine, Some(problem.into())));
        }
        let problem = match self
            .docker
            .get::<RawNetwork>(&format!("/networks/{NETWORK}"))
            .await
        {
            Err(e) if e.is(StatusCode::NOT_FOUND) => {
                Some(format!("the Docker network {NETWORK} doesn't exist"))
            }
            Err(e) => return Err(internal(e)),
            Ok(n) => {
                let apart = n.options.is_some_and(|o| {
                    o.get("com.docker.network.bridge.enable_icc")
                        .is_some_and(|v| v == "false")
                });
                (n.driver != "bridge" || !apart).then(|| {
                    format!(
                        "the Docker network {NETWORK} has to be a bridge with com.docker.network.bridge.enable_icc=false"
                    )
                })
            }
        };
        let problem = match problem {
            None => self.own_image().await.err().map(|e| e.message),
            some => some,
        };
        Ok((machine, problem))
    }

    /// The image this process runs in, by its id: the keeper is a subcommand of the same program.
    async fn own_image(&self) -> Result<String, Failure> {
        let unknown = || {
            internal(
                "docker-jobs doesn't find its own container: its host name has to be the one that Docker gave it",
            )
        };
        let good = (12..=64).contains(&self.hostname.len())
            && self.hostname.bytes().all(|b| b.is_ascii_hexdigit());
        if !good {
            return Err(unknown());
        }
        match self
            .docker
            .get::<RawInspect>(&format!("/containers/{}/json", self.hostname))
            .await
        {
            Ok(own) if is_image_id(&own.image) => Ok(own.image),
            Err(e) if !e.is(StatusCode::NOT_FOUND) => Err(internal(e)),
            _ => Err(unknown()),
        }
    }

    /// A container of this job. One with its name but without its label is somebody else's.
    async fn inspect(&self, id: &JobId, name: &str) -> Result<Option<Container>, Failure> {
        match self
            .docker
            .get::<RawInspect>(&format!("/containers/{name}/json"))
            .await
        {
            Err(e) if e.is(StatusCode::NOT_FOUND) => Ok(None),
            Err(e) => Err(internal(e)),
            Ok(c) => {
                let label = c.config.labels.unwrap_or_default();
                if label.get(LABEL) != Some(&id.to_string()) {
                    return Err(Failure::bad(format!("{name} isn't a job's container")));
                }
                Ok(Some(c.state.into()))
            }
        }
    }

    async fn found(&self, id: &JobId) -> Result<Found, Failure> {
        let (container, keeper) = (container_name(id), keeper_name(id));
        let (container, keeper) =
            tokio::try_join!(self.inspect(id, &container), self.inspect(id, &keeper))?;
        Ok(Found {
            id: id.clone(),
            container,
            keeper,
        })
    }

    async fn volumes(&self, label: &str) -> Result<Vec<RawVolume>, Failure> {
        let filters = encode(&json!({"label": [label]}).to_string());
        let found: RawVolumes = self
            .docker
            .get(&format!("/volumes?filters={filters}"))
            .await
            .map_err(internal)?;
        Ok(found.volumes.unwrap_or_default())
    }

    /// Every job that Docker still has something of.
    async fn jobs(&self) -> Result<Vec<Found>, Failure> {
        let filters = encode(&json!({"label": [LABEL]}).to_string());
        let containers: Vec<RawListed> = self
            .docker
            .get(&format!("/containers/json?all=1&filters={filters}"))
            .await
            .map_err(internal)?;
        let volumes = self.volumes(LABEL).await?;
        let mut ids: Vec<JobId> = containers
            .into_iter()
            .filter_map(|c| c.labels?.remove(LABEL))
            .chain(volumes.into_iter().filter_map(|v| v.labels?.remove(LABEL)))
            .filter_map(|id| JobId::try_from(id).ok())
            .collect();
        ids.sort();
        ids.dedup();
        let mut jobs = vec![];
        for id in ids {
            match self.found(&id).await {
                Ok(found) => jobs.push(found),
                // Labelled by somebody else. One such container mustn't hide the real jobs.
                Err(e) if e.reason == Reason::BadRequest => tracing::warn!("{e}"),
                Err(e) => return Err(e),
            }
        }
        Ok(jobs)
    }

    async fn image(&self, reference: &str) -> Result<Option<RawImage>, Failure> {
        match self.docker.get(&format!("/images/{reference}/json")).await {
            Ok(image) => Ok(Some(image)),
            Err(e) if e.is(StatusCode::NOT_FOUND) => Ok(None),
            Err(e) => Err(internal(e)),
        }
    }

    /// Docker starts an image for another architecture with no more than a warning.
    async fn check_image(&self, name: &str, image: &RawImage) -> Result<(), Failure> {
        let machine: RawVersion = self.docker.get("/version").await.map_err(internal)?;
        if image.os == "linux" && image.architecture == machine.arch {
            return Ok(());
        }
        Err(Failure::new(
            Reason::ImageArchitecture,
            format!(
                "{name} is for {}/{}, and this machine is linux/{}",
                image.os, image.architecture, machine.arch
            ),
        ))
    }

    async fn pull(&self, reference: &str, login: Option<&Login>) -> Result<Pulled, Failure> {
        let mut note = None;
        let mut image = None;
        if reference.contains('@') {
            // It can't have changed.
            image = self.image(reference).await?;
        }
        if image.is_none() {
            let pulled = self.fetch(reference, login).await;
            image = self.image(reference).await?;
            match (pulled, &image) {
                (Ok(()), _) => {}
                (Err(e), Some(_)) if e.reason != Reason::ImageArchitecture => {
                    note = Some(format!("using the image that is already here: {e}"));
                }
                (Err(e), _) => return Err(e),
            }
        }
        let image = image.ok_or_else(|| {
            Failure::new(
                Reason::ImageNotFound,
                format!("{reference} isn't there after the pull"),
            )
        })?;
        self.check_image(reference, &image).await?;
        Ok(Pulled {
            image_id: image.id,
            note,
        })
    }

    /// Docker reports errors after the first progress message inside an answer with status 200.
    async fn fetch(&self, reference: &str, login: Option<&Login>) -> Result<(), Failure> {
        let failed = |message: String| {
            if login.is_some() {
                return refused_with_login(&message);
            }
            let reason = if message.contains("no matching manifest") {
                Reason::ImageArchitecture
            } else {
                Reason::ImageNotFound
            };
            Failure::new(reason, message)
        };
        let path = format!("/images/create?fromImage={}", encode(reference));
        let header = match login {
            Some(login) => Some((registry::HEADER, login.header(reference)?)),
            None => None,
        };
        let response = self
            .docker
            .send_with(Method::POST, &path, None::<&()>, header)
            .await
            .map_err(|e| match e.status {
                Some(_) => failed(e.to_string()),
                None => internal(e),
            })?;
        let lines = crate::http::lines(response.into_body());
        tokio::pin!(lines);
        while let Some(line) = futures_util::StreamExt::next(&mut lines).await {
            let line = line.map_err(|e| internal(format!("the pull broke: {e:#}")))?;
            let Ok(line) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let error = line["errorDetail"]["message"]
                .as_str()
                .or(line["error"].as_str());
            if let Some(error) = error {
                return Err(failed(error.to_string()));
            }
        }
        Ok(())
    }

    /// Makes the volumes, starts the keeper and waits until it has opened them, and makes the job's container. If that
    /// fails, what was made stays until `DELETE`: the port has to be dead before a volume goes.
    async fn create(&self, id: &JobId, job: &Job) -> Result<(), Problem> {
        if !job.test && !is_image_id(&job.image_id) {
            return Err(Failure::bad("the image's id isn't valid").into());
        }
        let (machine, problem) = self.machine().await?;
        if let Some(problem) = problem {
            return Err(Failure::new(Reason::Internal, problem).into());
        }
        if !job.test {
            let image = self
                .image(&job.image_id)
                .await?
                .ok_or_else(|| Failure::new(Reason::ImageNotFound, "the image is gone"))?;
            self.check_image(&job.image, &image).await?;
        }
        let own_image = self.own_image().await?;

        let found = self.found(id).await?;
        if found.container.is_some() || found.keeper.is_some() {
            return Err(conflict("the job exists already"));
        }
        let volumes = volume_requests(id, job, &self.settings);
        // Docker answers with the old volume if the name is taken, with its old options, as if it were new.
        for volume in &volumes {
            let name = volume["Name"].as_str().unwrap_or_default();
            match self.docker.get::<Value>(&format!("/volumes/{name}")).await {
                Err(e) if e.is(StatusCode::NOT_FOUND) => {}
                Err(e) => return Err(internal(e).into()),
                Ok(_) => return Err(conflict(format!("the volume {name} exists already"))),
            }
        }
        for volume in &volumes {
            let made: RawVolume = self
                .docker
                .json(Method::POST, "/volumes/create", Some(volume), Some(QUICK))
                .await
                .map_err(internal)?;
            let same = json!(made.options.unwrap_or_default()) == volume["DriverOpts"]
                && json!(made.labels.unwrap_or_default()) == volume["Labels"];
            if !same {
                return Err(conflict(format!(
                    "the volume {} isn't the one asked for",
                    made.name
                )));
            }
        }

        let keeper = keeper_name(id);
        self.create_container(&keeper, &keeper_request(id, job, &own_image))
            .await
            .map_err(internal)?;
        let path = format!("/containers/{keeper}/start");
        self.docker
            .bytes(Method::POST, &path, None::<&()>, Some(START))
            .await
            .map_err(|e| Failure::new(Reason::MountFailed, brief(&e.to_string())))?;
        self.keeper_is_ready(&keeper).await?;

        let request = if job.test {
            test_request(id, &own_image)
        } else {
            container_request(id, job, &machine)
        };
        self.create_container(&container_name(id), &request)
            .await
            .map_err(|e| {
                let reason = match e.status {
                    Some(StatusCode::BAD_REQUEST) => Reason::BadRequest,
                    Some(_) => Reason::ContainerFailed,
                    None => Reason::Internal,
                };
                Failure::new(reason, e.to_string())
            })?;
        Ok(())
    }

    async fn create_container(&self, name: &str, request: &Value) -> Result<(), Refused> {
        let path = format!("/containers/create?name={name}");
        self.docker
            .bytes(Method::POST, &path, Some(request), Some(START))
            .await
            .map(drop)
    }

    async fn keeper_is_ready(&self, name: &str) -> Result<(), Failure> {
        let failed = |message: String| Failure::new(Reason::MountFailed, message);
        let path = format!("/containers/{name}/logs?follow=1&stdout=1&stderr=1");
        let read = async {
            let mut body = self
                .docker
                .send(Method::GET, &path, None::<&()>)
                .await
                .map_err(internal)?
                .into_body();
            let mut decoder = Decoder::new(false);
            let mut said = vec![];
            while let Some(frame) = body.frame().await {
                let frame =
                    frame.map_err(|e| internal(format!("read the keeper's output: {e}")))?;
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                for (_, line) in decoder.push(&data) {
                    let line = String::from_utf8_lossy(&line).into_owned();
                    if line == keeper::READY {
                        return Ok(());
                    }
                    said.push(line);
                }
            }
            Err(failed(format!(
                "the keeper couldn't open the mounts: {}",
                said.join("; ")
            )))
        };
        tokio::time::timeout(READY, read)
            .await
            .unwrap_or_else(|_| Err(failed("the mounts didn't answer in time".into())))
    }

    async fn keeper_output(&self, name: &str) -> Result<Vec<String>, Refused> {
        let path = format!("/containers/{name}/logs?stdout=1&stderr=1&tail=50");
        let bytes = self
            .docker
            .bytes(Method::GET, &path, None::<&()>, Some(QUICK))
            .await?;
        let mut decoder = Decoder::new(false);
        let mut lines = decoder.push(&bytes);
        lines.extend(decoder.finish());
        Ok(lines
            .into_iter()
            .map(|(_, l)| String::from_utf8_lossy(&l).into_owned())
            .collect())
    }

    async fn wait(&self, id: &JobId, name: &str) -> Result<Container, Problem> {
        loop {
            let Some(container) = self.inspect(id, name).await? else {
                return Err(Problem(
                    StatusCode::NOT_FOUND,
                    internal(format!("{name} is gone")),
                ));
            };
            if container.has_ended() {
                return Ok(container);
            }
            if container.state == "created" {
                // Docker's own wait would return at once, with exit code 0.
                return Err(conflict(format!("{name} was never started")));
            }
            let path = format!("/containers/{name}/wait");
            self.docker
                .bytes(Method::POST, &path, None::<&()>, None)
                .await
                .map_err(internal)?;
            // Docker answers a moment before the state says so, at times.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn remove(&self, id: &JobId) -> Result<(), Problem> {
        for name in [container_name(id), keeper_name(id)] {
            if self.inspect(id, &name).await?.is_none() {
                continue;
            }
            // `v=1`: also the volumes without a name that the image asked for. Those with a name stay.
            let path = format!("/containers/{name}?force=1&v=1");
            let removed = self
                .docker
                .bytes(Method::DELETE, &path, None::<&()>, Some(REMOVE))
                .await;
            match removed {
                Err(e) if !e.is(StatusCode::NOT_FOUND) => return Err(internal(e).into()),
                _ => {}
            }
        }
        let prefix = format!("{}-", container_name(id));
        for volume in self.volumes(&format!("{LABEL}={id}")).await? {
            if !volume.name.starts_with(&prefix) {
                continue;
            }
            let path = format!("/volumes/{}", volume.name);
            let removed = self
                .docker
                .bytes(Method::DELETE, &path, None::<&()>, Some(REMOVE))
                .await;
            match removed {
                Err(e) if !e.is(StatusCode::NOT_FOUND) => return Err(internal(e).into()),
                _ => {}
            }
        }
        Ok(())
    }
}

/// Why a pull with a login failed, never in Docker's words: they can have what a registry says, and that could be anything.
fn refused_with_login(error: &str) -> Failure {
    let error = error.to_lowercase();
    if error.contains("no matching manifest") {
        let message = "the image isn't there for this machine's architecture";
        return Failure::new(Reason::ImageArchitecture, message);
    }
    let refused = [
        "unauthorized",
        "denied",
        "authentication",
        "credentials",
        "forbidden",
        "not found",
        "unknown",
        "does not exist",
    ];
    let message = if refused.iter().any(|r| error.contains(r)) {
        "the registry didn't take the login that Driftwatch has for this image, or there is no such image"
    } else {
        "Docker couldn't pull the image with the login that Driftwatch has for it. Docker's own log on that machine says why"
    };
    Failure::new(Reason::ImageNotFound, message)
}

fn is_image_id(id: &str) -> bool {
    id.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// For a query.
fn encode(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

#[cfg(test)]
pub mod tests;
