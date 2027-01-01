//! Whole jobs, from the client library to a fake Docker: the library, the control server, the agent and `docker-jobs` are
//! the real ones. Each control server and each agent has a runtime of its own, so that stopping it ends everything it does,
//! as the end of its process would. The test itself is the worker's kernel.

mod history;
mod limits;
mod logins;
mod probe;
mod turn_off;
mod turn_on;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State as Extract};
use axum::response::IntoResponse;
use driftwatch_client::{Client, Error, Event, Exit, Files, Job, JobBuilder};
use driftwatch_proto::{Reason, State, TOKEN_HEADER};
use http_body_util::BodyExt;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};

use super::{Times, keys, lan, settings};
use crate::control::db::AgentRow;
use crate::control::db::jobs::JobRow;
use crate::control::db::now;
use crate::control::testing::{self, TestApp};
use crate::jobs::JobId;
use crate::jobs::fake_docker::{FakeDocker, NO_PROGRAM, OWN_ID};
use crate::jobs::unix::QUICK;
use crate::pki::{self, Issued};

const URL: &str = "https://logs.agent.driftwatch";
const MACHINE: &str = "worker";
/// What `userns-remap` adds to ids in the agent's tests.
const SHIFT: u32 = 200_000;
const LONG: Duration = Duration::from_secs(30);

/// Short where the tests wait for it. `idle` isn't, so that nothing works only because of it.
fn times() -> Times {
    Times {
        away: LONG,
        machine_lost: LONG,
        stream: Duration::from_secs(5),
        retry: Duration::from_millis(30),
        answer: Duration::from_secs(5),
        wrong_key: Duration::from_millis(20),
        ..Times::default()
    }
}

/// Something that runs until it is killed.
struct Process<T> {
    runtime: Option<Runtime>,
    it: T,
}

impl<T: Send + 'static> Process<T> {
    async fn start(run: impl Future<Output = T> + Send + 'static) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let it = runtime.spawn(run).await.unwrap();
        Self {
            runtime: Some(runtime),
            it,
        }
    }

    /// Nothing of it runs any more after this.
    async fn kill(&mut self) {
        let runtime = self.runtime.take().unwrap();
        tokio::task::spawn_blocking(move || runtime.shutdown_timeout(Duration::from_secs(5)))
            .await
            .unwrap();
    }
}

impl<T> Drop for Process<T> {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// The reverse proxy: TLS in front of whichever control server runs now.
struct Front {
    at: SocketAddr,
    to: watch::Sender<Option<SocketAddr>>,
    cut: watch::Sender<u64>,
    ca: String,
}

impl Front {
    async fn new() -> Self {
        let (ca, key) = pki::Ca::generate().unwrap();
        let issued = pki::Ca::load(&ca, &key).unwrap();
        let issued = issued.issue_agent("logs").unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let cert = CertificateDer::from_pem_slice(issued.cert_pem.as_bytes()).unwrap();
        let key = PrivateKeyDer::from_pem_slice(issued.key_pem.as_bytes()).unwrap();
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let front = Self {
            at: listener.local_addr().unwrap(),
            to: watch::Sender::new(None),
            cut: watch::Sender::new(0),
            ca,
        };
        let (to, cut) = (front.to.clone(), front.cut.clone());
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (to, mut cut, acceptor) = (*to.borrow(), cut.subscribe(), acceptor.clone());
                let Some(to) = to else { continue };
                let pass = async move {
                    let mut from = acceptor.accept(tcp).await?;
                    let mut to = TcpStream::connect(to).await?;
                    tokio::io::copy_bidirectional(&mut from, &mut to).await
                };
                tokio::spawn(async move {
                    tokio::select! {
                        _ = pass => {}
                        _ = cut.changed() => {}
                    }
                });
            }
        });
        front
    }

    fn cut(&self) {
        self.cut.send_modify(|n| *n += 1);
    }

    /// Nobody gets through until `open`.
    fn close(&self) {
        self.to.send_replace(None);
        self.cut();
    }
}

struct Control {
    app: TestApp,
    at: SocketAddr,
}

struct Agent {
    /// Where its jobs' ports really are.
    ports: Vec<SocketAddr>,
}

struct Rig {
    front: Front,
    docker: FakeDocker,
    control: Process<Control>,
    agent: Option<Process<Agent>>,
    agent_at: SocketAddr,
    /// The CA of the agents, and the agent's certificate.
    agent_tls: (String, Issued),
    times: Times,
    switchboard: Option<String>,
    key: String,
    folder: Folder,
    /// Where the files of a test go.
    shm: Folder,
    /// Where the worker's collector writes, if it has one. From the agent's next start on, as the next one.
    host_state: Option<PathBuf>,
    /// The agent has the routes of jobs.
    runs_jobs: bool,
    /// How long the agent waits for what Docker says about its jobs. From its next start on.
    agent_waits: Duration,
}

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        // Not in /tmp: a tmpfs never uses an inode number twice.
        let exe = std::env::current_exe().unwrap();
        let name = format!("jobs-{:016x}", rand::random::<u64>());
        let path = exe.with_file_name("tmp").join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn start_control(
    from: Option<&Process<Control>>,
    front: &Front,
    agent_at: SocketAddr,
    times: Times,
    switchboard: Option<&str>,
    shm: &Folder,
) -> Process<Control> {
    let jobs = super::Jobs::new(Some(front.ca.clone()))
        .with_times(times)
        .with_shm(shm.0.clone());
    // A copy of the database, made before the new one starts.
    let app = testing::app_with(from.map(|c| &c.it.app), switchboard, URL, jobs).await;
    let control = Process::start(async move {
        if app.app.db.agent(MACHINE).unwrap().is_none() {
            app.app
                .db
                .insert_agent(&AgentRow {
                    id: MACHINE.into(),
                    name: "Worker".into(),
                    address: agent_at.ip().to_string(),
                    port: agent_at.port(),
                    fingerprint: String::new(),
                    created_at: now(),
                    cert_issued_at: now(),
                })
                .unwrap();
        }
        app.app.reload_machines().await.unwrap();
        crate::control::power::spawn(app.app.clone());
        super::spawn(&app.app).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let routes = crate::control::routes(&app.app);
        tokio::spawn(async move { axum::serve(listener, routes).await });
        Control { app, at }
    })
    .await;
    front.to.send_replace(Some(control.it.at));
    control
}

async fn body(answer: impl IntoResponse) -> Value {
    let body = answer.into_response().into_body().collect().await;
    serde_json::from_slice(&body.unwrap().to_bytes()).unwrap()
}

impl Rig {
    /// A machine that is on and accepts jobs, and a key for it.
    async fn new() -> Self {
        Self::with(times()).await
    }

    async fn with(times: Times) -> Self {
        Self::told(times, None).await
    }

    /// With notifications that go to this Switchboard.
    async fn told(times: Times, switchboard: Option<String>) -> Self {
        let front = Front::new().await;
        let docker = FakeDocker::start();
        crate::jobs::docker_jobs::tests::serve(&docker);
        docker.with(|w| {
            w.log = vec![(1, "one"), (2, "two")];
            w.real_time = true;
        });
        // An address of its own, which it can listen on again after a restart.
        let [a, b, c] = rand::random::<[u8; 3]>();
        let agent_at = SocketAddr::from(([127, a, b, c.clamp(2, 250)], 7443));
        let shm = Folder::new();
        let to = switchboard.as_deref();
        let control = start_control(None, &front, agent_at, times, to, &shm).await;
        let app = &control.it.app.app;
        let issued = app.ca.issue_agent(MACHINE).unwrap();
        app.db
            .set_agent_fingerprint(MACHINE, &issued.fingerprint)
            .unwrap();
        app.reload_machines().await.unwrap();
        let agent_tls = (app.ca.cert_pem.clone(), issued);
        let mut rig = Self {
            front,
            docker,
            control,
            agent: None,
            agent_at,
            agent_tls,
            times,
            switchboard,
            key: String::new(),
            folder: Folder::new(),
            shm,
            host_state: None,
            runs_jobs: true,
            agent_waits: QUICK,
        };
        rig.start_agent().await;
        rig.accept(true).await;
        lan::set(rig.app(), Some(rig.front.at)).unwrap();
        rig.key = rig.new_key(None).await.1;
        rig
    }

    fn app(&self) -> &crate::control::App {
        &self.control.it.app.app
    }

    /// In the control server, where what it starts has to live.
    async fn there<F: Future<Output: Send> + Send + 'static>(
        &self,
        run: impl FnOnce(crate::control::App) -> F,
    ) -> F::Output {
        let runtime = self.control.runtime.as_ref().unwrap();
        runtime.spawn(run(self.app().clone())).await.unwrap()
    }

    async fn accept(&self, accepts: bool) {
        self.there(async move |app| {
            let body = Json(settings::SaveBody {
                accepts: Some(accepts),
                ..settings::SaveBody::default()
            });
            let saved = settings::save(Extract(app), Path(MACHINE.into()), body).await;
            assert!(saved.is_ok());
        })
        .await;
    }

    /// Asks every machine, while somebody looks at the web UI.
    async fn poll(&self) {
        self.there(async |app| {
            app.registry.viewed();
            app.registry.poll_all().await;
        })
        .await;
    }

    /// What an MCP key for everything gets from a tool: whether it failed, and the answer as text.
    async fn mcp(&self, tool: &str, args: Value) -> (bool, String) {
        let key = json!({"name": "tests", "expiresAt": now() + 86_400, "permissions": {
            "machines": null, "containers": null, "logs": true, "usage": true,
        }});
        let key = Json(serde_json::from_value(key).unwrap());
        let made = crate::control::mcp::keys::create(Extract(self.app().clone()), key).await;
        let token = body(made.expect("no MCP key")).await["token"].clone();
        let bearer = format!("Bearer {}", token.as_str().unwrap());
        let headers = [("authorization".parse().unwrap(), bearer.parse().unwrap())];
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": tool, "arguments": args}});
        let (app, call) = (Extract(self.app().clone()), call.to_string().into());
        let answer = crate::control::mcp::handle(app, headers.into_iter().collect(), call).await;
        let result = &body(answer).await["result"];
        (result["isError"] == true, result.to_string())
    }

    async fn new_key(&self, machines: Option<Vec<String>>) -> (i64, String) {
        let permissions = json!({ "machines": machines });
        self.key_with(serde_json::from_value(permissions).unwrap())
            .await
    }

    async fn key_with(&self, permissions: keys::Permissions) -> (i64, String) {
        let body_ = Json(keys::CreateBody {
            name: "tests".into(),
            expires_at: now() + 86_400,
            permissions,
        });
        let made = keys::create(Extract(self.app().clone()), body_).await;
        let made = body(made.expect("no key")).await;
        assert_eq!(made["lan"], json!(self.front.at));
        let token = made["token"].as_str().unwrap().to_string();
        (made["id"].as_i64().unwrap(), token)
    }

    async fn start_agent(&mut self) {
        let (ca, issued) = &self.agent_tls;
        let tls = pki::server_config(ca, &issued.cert_pem, &issued.key_pem).unwrap();
        let (docker, at) = (self.docker.clone(), self.agent_at);
        let (host_state, runs_jobs) = (self.host_state.clone(), self.runs_jobs);
        let waits = self.agent_waits;
        let agent = Process::start(async move {
            let (jobs, ports) = crate::jobs::agent::tests::routes(&docker, waits).await;
            let socket = format!("unix://{}", docker.socket().display());
            let logs = crate::agent::routes(crate::docker::Docker::new(&socket), host_state);
            let listener = TcpListener::bind(at).await.unwrap();
            tokio::spawn(crate::agent::serve(
                listener,
                tls,
                if runs_jobs { logs.merge(jobs) } else { logs },
            ));
            Agent { ports }
        });
        self.agent = Some(agent.await);
    }

    async fn kill_agent(&mut self) {
        self.agent.take().unwrap().kill().await;
    }

    async fn kill_control(&mut self) {
        self.front.close();
        self.control.kill().await;
    }

    /// After `kill_control`.
    async fn start_control(&mut self) {
        let from = Some(&self.control);
        let (at, switchboard) = (self.agent_at, self.switchboard.as_deref());
        let (front, shm) = (&self.front, &self.shm);
        self.control = start_control(from, front, at, self.times, switchboard, shm).await;
    }

    async fn restart_control(&mut self) {
        self.kill_control().await;
        self.start_control().await;
    }

    fn client(&self) -> Client {
        Client::new(&self.key).unwrap()
    }

    /// A job with one writable folder, a variable and arguments.
    fn job(&self) -> JobBuilder {
        self.client()
            .job("ghcr.io/example/worker:1")
            .on(MACHINE)
            .args(["process", "argument-1"])
            .env("KEY", "hunter2")
            .mount("/out", Files::dir(&self.folder.0))
    }

    async fn submit(&self) -> Job {
        self.job().submit().await.unwrap()
    }

    fn row(&self, job: &str) -> JobRow {
        let id = JobId::try_from(job.to_string()).unwrap();
        self.app().db.job(&id).unwrap().unwrap()
    }

    async fn until(&self, job: &str, state: State) {
        let what = format!("the job never was {state:?}");
        eventually(&what, async || self.row(job).state == state).await;
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.folder.0.join(name)).unwrap()
    }

    /// Nothing of any job is left on the worker.
    fn is_clean(&self) -> bool {
        self.docker
            .with(|w| w.containers.keys().all(|k| k == OWN_ID) && w.volumes.is_empty())
    }

    /// How many containers were ever started for a job, without keepers.
    fn starts(&self, job: &str) -> usize {
        let start = format!("/containers/{}/start", container(job));
        self.docker.bodies(&start).len()
    }

    /// The kernel of the worker, which has the job's first mount.
    async fn kernel(&self, job: &str) -> Kernel {
        let (mut kernel, export) = self.before_mount(job);
        kernel.mount(&export).await;
        kernel
    }

    /// It hasn't asked for anything yet. Also returns what it is to mount.
    fn before_mount(&self, job: &str) -> (Kernel, String) {
        let device = self.docker.with(|w| {
            let its = |v: &&Value| v["Labels"]["driftwatch.job"] == *job;
            let volume = w.volumes.values().find(its).expect("no volume");
            let of = |k: &str| volume["Options"][k].as_str().unwrap().to_string();
            (of("device"), of("o"))
        });
        let port = device.1.split(',').find_map(|o| o.strip_prefix("port="));
        let port: usize = port.unwrap().parse().unwrap();
        let export = device.0.trim_start_matches(':').to_string();
        let at = self.agent.as_ref().unwrap().it.ports[port - 20490];
        let kernel = Kernel {
            at,
            tcp: None,
            xid: rand::random(),
            root: vec![],
        };
        (kernel, export)
    }

    /// The mount hangs until the job's port is dead, as in a real kernel.
    async fn mount_ends_with_port(&self, job: &str) {
        let (mut kernel, _) = self.before_mount(job);
        assert!(kernel.is_dead().await);
        self.docker.with(|w| w.mount_hangs = false);
    }
}

fn container(job: &str) -> String {
    format!("driftwatch-job-{job}")
}

async fn eventually(what: &str, mut is: impl AsyncFnMut() -> bool) {
    let start = Instant::now();
    while !is().await {
        assert!(start.elapsed() < LONG, "{what}");
        sleep(Duration::from_millis(10)).await;
    }
}

/// Everything that is left to hear, and how it ended.
async fn finish(mut job: Job) -> (Vec<Event>, Exit) {
    let all = async {
        let mut events = vec![];
        while let Some(event) = job.next().await {
            events.push(event);
        }
        (events, job.wait().await.unwrap())
    };
    timeout(LONG, all).await.expect("the job never ended")
}

fn log(events: &[Event]) -> Vec<&str> {
    fn text(event: &Event) -> Option<&str> {
        match event {
            Event::Log { text, .. } => Some(text),
            _ => None,
        }
    }
    events.iter().filter_map(text).collect()
}

fn states(events: &[Event]) -> Vec<State> {
    let state = |e: &Event| match e {
        Event::State { state, .. } => Some(*state),
        _ => None,
    };
    let mut states: Vec<State> = events.iter().filter_map(state).collect();
    states.dedup();
    states
}

// ---- the worker's kernel ----

/// As much of an NFS client as it takes to write a file. Like the kernel, it sends a call again, with the same id, until
/// it has an answer.
struct Kernel {
    at: SocketAddr,
    tcp: Option<TcpStream>,
    xid: u32,
    root: Vec<u8>,
}

#[derive(Default)]
struct Xdr(Vec<u8>);

impl Xdr {
    fn words(mut self, words: &[u32]) -> Self {
        self.0.extend(words.iter().flat_map(|w| w.to_be_bytes()));
        self
    }

    fn bytes(self, bytes: &[u8]) -> Self {
        let mut out = self.words(&[bytes.len() as u32]);
        out.0.extend(bytes);
        out.0.resize(out.0.len().next_multiple_of(4), 0);
        out
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

const MOUNT: u32 = 100_005;
const NFS: u32 = 100_003;

impl Kernel {
    /// The results of a call, or `None` if the port is dead.
    async fn call(&mut self, program: u32, procedure: u32, args: Xdr) -> Option<Vec<u8>> {
        self.xid = self.xid.wrapping_add(1);
        let uid = SHIFT + rustix_uid();
        let user = Xdr::default().words(&[0]).bytes(b"worker");
        let user = user.words(&[uid, uid, 0]);
        let mut call = Xdr::default()
            .words(&[self.xid, 0, 2, program, 3, procedure, 1])
            .bytes(&user.0)
            .words(&[0, 0]);
        call.0.extend(args.0);
        let mut record = Xdr::default().words(&[1 << 31 | call.0.len() as u32]).0;
        record.extend(call.0);

        let start = Instant::now();
        loop {
            match timeout(Duration::from_secs(10), self.exchange(&record)).await {
                Ok(Ok(reply)) => {
                    assert_eq!(word(&reply, 0), self.xid);
                    // Accepted, without a verifier, and with success.
                    let fine = reply[4..].starts_with(&Xdr::default().words(&[1, 0, 0, 0, 0]).0);
                    return fine.then(|| reply[24..].to_vec());
                }
                _ => self.tcp = None,
            }
            assert!(start.elapsed() < LONG, "no answer to a call");
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn exchange(&mut self, record: &[u8]) -> std::io::Result<Vec<u8>> {
        if self.tcp.is_none() {
            self.tcp = Some(TcpStream::connect(self.at).await?);
        }
        let tcp = self.tcp.as_mut().unwrap();
        tcp.write_all(record).await?;
        let length = tcp.read_u32().await? & !(1 << 31);
        let mut reply = vec![0; length as usize];
        tcp.read_exact(&mut reply).await?;
        Ok(reply)
    }

    async fn mount(&mut self, export: &str) {
        let args = Xdr::default().bytes(export.as_bytes());
        let reply = self.call(MOUNT, 1, args).await.expect("the port is dead");
        assert_eq!(word(&reply, 0), 0, "mount {export}");
        self.root = handle(&reply[4..]);
    }

    async fn create(&mut self, name: &str) -> Vec<u8> {
        let args = Xdr::default().bytes(&self.root).bytes(name.as_bytes());
        // An ordinary file with mode 0644.
        let args = args.words(&[0, 1, 0o644, 0, 0, 0, 0, 0]);
        let reply = self.call(NFS, 8, args).await.expect("the port is dead");
        assert_eq!((word(&reply, 0), word(&reply, 4)), (0, 1), "create {name}");
        handle(&reply[8..])
    }

    /// Returns the status.
    async fn write(&mut self, file: &[u8], offset: usize, data: &str) -> Option<u32> {
        let args = Xdr::default().bytes(file);
        let args = args.words(&[0, offset as u32, data.len() as u32, 0]);
        let reply = self.call(NFS, 7, args.bytes(data.as_bytes())).await?;
        Some(word(&reply, 0))
    }

    async fn is_dead(&mut self) -> bool {
        self.call(NFS, 0, Xdr::default()).await.is_none()
    }
}

fn handle(bytes: &[u8]) -> Vec<u8> {
    bytes[4..4 + word(bytes, 0) as usize].to_vec()
}

fn rustix_uid() -> u32 {
    // SAFETY: always succeeds.
    unsafe { libc::geteuid() }
}

// ---- the tests ----

#[tokio::test]
async fn a_whole_job() {
    let rig = Rig::new().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    let mut kernel = rig.kernel(&id).await;
    let file = kernel.create("result").await;
    assert_eq!(kernel.write(&file, 0, "it worked").await, Some(0));
    rig.docker.with(|w| {
        let request = &w.containers[&container(&id)].request;
        assert_eq!(request["Env"], json!(["KEY=hunter2"]));
        assert_eq!(request["Cmd"], json!(["process", "argument-1"]));
    });
    // The agent has them, so they aren't needed any more.
    eventually("the arguments are still stored", async || {
        rig.row(&id).spec.args.is_empty()
    })
    .await;

    rig.docker.end(&container(&id), 7);
    let (events, exit) = finish(job).await;
    assert_eq!((exit.state, exit.code), (State::Done, Some(7)));
    assert!(!exit.success() && exit.reason.is_none());
    assert_eq!(rig.read("result"), "it worked");
    assert_eq!(log(&events), ["one", "two"]);
    let states = states(&events);
    assert!(states.is_sorted_by_key(|s| *s as u8), "{states:?}");
    assert!(states.contains(&State::Running), "{states:?}");
    assert!(rig.is_clean() && kernel.is_dead().await);
    assert_eq!(rig.row(&id).state, State::Done);

    // Driftwatch keeps the names of variables only, and no token.
    for entry in std::fs::read_dir(&rig.control.it.app.dir).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        for secret in ["hunter2", "argument-1", &rig.key] {
            let found = bytes.windows(secret.len()).any(|w| w == secret.as_bytes());
            // What was deleted may still be in the write-ahead log.
            assert!(!found || secret == "argument-1", "a secret is stored");
        }
    }
}

#[tokio::test]
async fn streams_that_break_lose_nothing() {
    let rig = Rig::new().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    let mut kernel = rig.kernel(&id).await;
    let file = kernel.create("result").await;
    let mut expected = String::new();
    for n in 0..60 {
        let line = format!("line {n}\n");
        if n % 10 == 5 {
            rig.front.cut();
        }
        assert_eq!(kernel.write(&file, expected.len(), &line).await, Some(0));
        expected += &line;
        if n == 30 {
            rig.docker.with(|w| w.log.push((3, "three")));
        }
    }
    rig.front.cut();
    rig.docker.end(&container(&id), 0);
    let (events, exit) = finish(job).await;
    assert!(exit.success(), "{exit:?}");
    assert_eq!(rig.read("result"), expected);
    // Each line once, although the library connected again and again.
    assert_eq!(log(&events), ["one", "two", "three"]);
    assert!(rig.is_clean());
}

/// Docker notes the time of a line before it stores it, separately for stdout and stderr. So several lines can have the same
/// time, and one can come after a later one.
#[tokio::test]
async fn log_lines_with_nearly_the_same_time() {
    let mut rig = Rig::new().await;
    let mut job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    let mut events = vec![];
    let mut expected = vec!["one", "two"];
    for (n, [first, same, earlier]) in [["a", "b", "c"], ["d", "e", "f"], ["g", "h", "i"]]
        .into_iter()
        .enumerate()
    {
        rig.docker.with(|w| w.log.push((3000 + n as u32, first)));
        expected.push(first);
        while log(&events).last() != Some(&first) {
            let event = timeout(LONG, job.next()).await.expect("no line");
            events.push(event.unwrap());
        }
        match n {
            0 => rig.front.cut(),
            1 => rig.kill_agent().await,
            _ => rig.kill_control().await,
        }
        rig.docker.with(|w| {
            w.log.push((3000 + n as u32, same));
            w.log.push((2999, earlier));
        });
        expected.extend([same, earlier]);
        match n {
            0 => {}
            1 => rig.start_agent().await,
            _ => rig.start_control().await,
        }
        while log(&events).len() < expected.len() {
            let Ok(event) = timeout(Duration::from_secs(8), job.next()).await else {
                break;
            };
            events.push(event.unwrap());
        }
        assert_eq!(log(&events), expected, "case {n}");
    }
    rig.docker.end(&container(&id), 0);
    let (rest, exit) = finish(job).await;
    assert!(exit.success());
    assert!(log(&rest).is_empty(), "{rest:?}");
}

/// Runs a job through a restart of the control server in one state, and checks that nobody notices.
async fn restart_in(state: State) {
    let mut rig = Rig::new().await;
    match state {
        State::Queued => rig.kill_agent().await,
        State::Preparing => rig.docker.with(|w| w.pull_waits = true),
        State::Finishing => rig.docker.with(|w| w.keeper_ends = None),
        _ => {}
    }
    let job = rig.submit().await;
    let id = job.id().to_string();
    let name = container(&id);
    if state == State::Finishing {
        rig.until(&id, State::Running).await;
        rig.docker.end(&name, 0);
    }
    rig.until(&id, state).await;
    let mut kernel = None;
    if state == State::Running {
        let mut k = rig.kernel(&id).await;
        let file = k.create("result").await;
        assert_eq!(k.write(&file, 0, "before ").await, Some(0));
        kernel = Some((k, file));
    }

    rig.restart_control().await;
    assert_eq!(rig.row(&id).state, state);
    match state {
        State::Queued => rig.start_agent().await,
        State::Preparing => rig.docker.with(|w| w.pull_waits = false),
        State::Finishing => {
            // The job's new token has to reach the agent first.
            sleep(Duration::from_millis(300)).await;
            rig.docker.end(&format!("{name}-keeper"), 0);
        }
        _ => {}
    }
    if let Some((k, file)) = &mut kernel {
        assert_eq!(k.write(file, 7, "after").await, Some(0));
        assert_eq!(rig.read("result"), "before after");
    }
    if state != State::Finishing {
        rig.until(&id, State::Running).await;
        rig.docker.end(&name, 0);
    }
    let (events, exit) = finish(job).await;
    assert!(exit.success(), "{exit:?}");
    assert_eq!(log(&events), ["one", "two"]);
    assert!(rig.is_clean());
    assert_eq!(rig.starts(&id), 1);
}

#[tokio::test]
async fn a_restart_while_a_job_waits() {
    restart_in(State::Queued).await;
}

#[tokio::test]
async fn a_restart_while_a_job_is_prepared() {
    restart_in(State::Preparing).await;
}

#[tokio::test]
async fn a_restart_while_a_job_runs() {
    restart_in(State::Running).await;
}

#[tokio::test]
async fn a_restart_while_a_job_finishes() {
    restart_in(State::Finishing).await;
}

#[tokio::test]
async fn a_restart_before_the_submitter_has_synced() {
    let mut rig = Rig::new().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.front.close();
    rig.docker.end(&container(&id), 3);
    rig.until(&id, State::Finishing).await;
    // The agent is done, and only the submitter's answer is missing.
    sleep(Duration::from_millis(200)).await;
    assert!(!rig.is_clean());
    rig.restart_control().await;
    let (_, exit) = finish(job).await;
    assert_eq!((exit.state, exit.code), (State::Done, Some(3)));
    assert!(rig.is_clean());
}

#[tokio::test]
async fn a_restart_between_the_decision_and_the_removal() {
    let mut rig = Rig::new().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.kill_agent().await;
    job.cancel();
    eventually("nothing was decided", async || {
        rig.row(&id).outcome.is_some()
    })
    .await;
    rig.restart_control().await;
    assert!(!rig.is_clean());
    rig.start_agent().await;
    let (_, exit) = finish(job).await;
    assert_eq!(exit.state, State::Cancelled);
    assert!(rig.is_clean());
}

/// Docker doesn't answer about a container that it mounts something for, and the agent not about itself.
#[tokio::test]
async fn a_job_whose_mount_hangs_ends() {
    let rig = Rig::new().await;
    rig.docker.with(|w| w.mount_hangs = true);
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Preparing).await;
    let path = format!("/containers/{}-keeper/start", container(&id));
    eventually("no mount", async || !rig.docker.bodies(&path).is_empty()).await;
    job.cancel();
    let start = Instant::now();
    rig.mount_ends_with_port(&id).await;
    let (_, exit) = finish(job).await;
    assert_eq!(exit.state, State::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(rig.is_clean());
}

/// A job whose mount hangs. Both sides wait for what Docker says about it, a fifteenth of the time that they do otherwise.
async fn mounting() -> (Rig, Job, String) {
    let mut rig = Rig::with(Times {
        agent: Times::default().agent / 15,
        ..times()
    })
    .await;
    rig.agent_waits = QUICK / 15;
    rig.kill_agent().await;
    rig.start_agent().await;
    rig.docker.with(|w| w.mount_hangs = true);
    let job = rig.submit().await;
    let id = job.id().to_string();
    let path = format!("/containers/{}-keeper/start", container(&id));
    eventually("no mount", async || !rig.docker.bodies(&path).is_empty()).await;
    (rig, job, id)
}

/// The agent can't say anything about its jobs then, but it has to get the new token: without it, the mount never gets a
/// stream. And the first stream already needs the right ids.
async fn mount_while_docker_hangs(restart: bool) {
    let (mut rig, job, id) = mounting().await;
    if restart {
        rig.restart_control().await;
    }
    let mut kernel = rig.kernel(&id).await;
    rig.docker
        .with(|w| (w.mounted, w.mount_hangs) = (true, false));
    rig.until(&id, State::Running).await;
    let file = kernel.create("result").await;
    assert_eq!(kernel.write(&file, 0, "it went on").await, Some(0));
    rig.docker.end(&container(&id), 0);
    let (events, exit) = finish(job).await;
    assert!(exit.success(), "{exit:?}");
    assert_eq!(log(&events), ["one", "two"]);
    assert_eq!(rig.read("result"), "it went on");
    assert_eq!(rig.starts(&id), 1);
    assert!(rig.is_clean());
}

/// The control of the next one.
#[tokio::test]
async fn a_mount_while_docker_says_nothing() {
    mount_while_docker_hangs(false).await;
}

#[tokio::test]
async fn a_restart_while_a_job_mounts_its_files() {
    mount_while_docker_hangs(true).await;
}

/// The agent answers the list of jobs only after it has asked Docker again, which may still hang: the submitter isn't back
/// yet, for example. It has the token all the same, and shouldn't get another one each time.
#[tokio::test]
async fn a_mount_that_still_hangs_after_a_restart() {
    let (mut rig, job, id) = mounting().await;
    rig.restart_control().await;
    let live = rig.app().jobs.get(&rig.row(&id).id).unwrap();
    let detail = || live.view.borrow().detail.clone();
    eventually("nothing came of it", async || detail().is_some()).await;
    assert_eq!(detail().as_deref(), Some("mounting the files"));
    job.cancel();
    rig.mount_ends_with_port(&id).await;
    let (_, exit) = finish(job).await;
    assert_eq!(exit.state, State::Cancelled);
    assert!(rig.is_clean());
}

#[tokio::test]
async fn an_agent_that_restarts_goes_on() {
    let mut rig = Rig::new().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.kill_agent().await;
    rig.start_agent().await;
    let mut kernel = rig.kernel(&id).await;
    let file = kernel.create("result").await;
    assert_eq!(kernel.write(&file, 0, "still here").await, Some(0));
    rig.docker.end(&container(&id), 0);
    let (_, exit) = finish(job).await;
    assert!(exit.success(), "{exit:?}");
    assert_eq!(rig.starts(&id), 1);
    assert!(rig.is_clean());
}

#[tokio::test]
async fn a_machine_that_stays_away_has_lost_its_job() {
    let mut rig = Rig::with(Times {
        machine_lost: Duration::from_millis(500),
        ..times()
    })
    .await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.kill_agent().await;
    let (_, exit) = finish(job).await;
    assert_eq!(
        (exit.state, exit.reason),
        (State::Failed, Some(Reason::MachineLost))
    );
    // Also after a restart, Driftwatch knows that something may be left there.
    rig.restart_control().await;
    assert!(!rig.is_clean());
    rig.start_agent().await;
    eventually("it was never removed", async || rig.is_clean()).await;
}

#[tokio::test]
async fn a_submitter_that_goes_away_loses_its_job() {
    let rig = Rig::with(Times {
        away: Duration::from_millis(500),
        ..times()
    })
    .await;
    let builder = rig.job();
    let mut submitter = Process::start(async move { builder.submit().await.unwrap() }).await;
    let id = submitter.it.id().to_string();
    rig.until(&id, State::Running).await;
    let mut kernel = rig.kernel(&id).await;
    submitter.kill().await;
    rig.until(&id, State::Lost).await;
    eventually("it was never removed", async || rig.is_clean()).await;
    assert_eq!(
        rig.row(&id).outcome.unwrap().reason,
        Some(Reason::SubmitterAway)
    );
    assert!(kernel.is_dead().await);
}

#[tokio::test]
async fn cancelled_and_dropped_jobs_end() {
    let rig = Rig::new().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    job.cancel();
    let (_, exit) = finish(job).await;
    assert_eq!((exit.state, exit.code), (State::Cancelled, None));
    assert!(rig.is_clean());

    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    drop(job);
    rig.until(&id, State::Cancelled).await;
    assert!(rig.is_clean());
}

#[tokio::test]
async fn one_job_at_a_time_and_the_oldest_first() {
    let rig = Rig::new().await;
    let first = rig.submit().await;
    let first_id = first.id().to_string();
    rig.until(&first_id, State::Running).await;
    let second = rig.submit().await;
    let third = rig.submit().await;
    let (second_id, third_id) = (second.id().to_string(), third.id().to_string());
    sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.row(&second_id).state, State::Queued);
    // One that waits can be cancelled without the agent.
    let fourth = rig.submit().await;
    fourth.cancel();
    assert_eq!(finish(fourth).await.1.state, State::Cancelled);

    for (job, id) in [(first, &first_id), (second, &second_id), (third, &third_id)] {
        rig.until(id, State::Running).await;
        let running = rig.docker.with(|w| {
            let jobs = w.containers.keys().filter(|k| !k.ends_with("-keeper"));
            jobs.filter(|k| *k != OWN_ID).count()
        });
        assert_eq!(running, 1);
        rig.docker.end(&container(id), 0);
        assert!(finish(job).await.1.success());
    }
    assert!(rig.is_clean());
}

#[tokio::test]
async fn a_job_that_waits_too_long() {
    let mut rig = Rig::new().await;
    rig.kill_agent().await;
    let job = rig.job().start_within(Duration::from_secs(1));
    let (events, exit) = finish(job.submit().await.unwrap()).await;
    assert_eq!(exit.reason, Some(Reason::StartTimeout));
    assert_eq!(states(&events)[0], State::Queued);
}

#[tokio::test]
async fn a_result_that_nobody_was_there_for() {
    let mut rig = Rig::new().await;
    rig.docker
        .with(|w| (w.pull_waits, w.start_fails) = (true, Some(NO_PROGRAM)));
    let job = rig.submit().await;
    let id = job.id().to_string();
    // By then the agent has checked its way to Driftwatch.
    eventually("nothing was pulled", async || {
        !rig.docker.bodies("/images/create").is_empty()
    })
    .await;
    rig.front.close();
    rig.docker.with(|w| w.pull_waits = false);
    rig.until(&id, State::Failed).await;
    rig.restart_control().await;
    let (_, exit) = finish(job).await;
    assert_eq!(exit.reason, Some(Reason::ContainerFailed));
    assert!(rig.is_clean());
}

fn refused(result: Result<Job, Error>) -> Error {
    match result {
        Ok(_) => panic!("it was accepted"),
        Err(e) => e,
    }
}

#[tokio::test]
async fn keys_and_what_they_allow() {
    let mut rig = Rig::new().await;
    assert_eq!(Client::new("dwjob_nonsense").err(), Some(Error::BadKey));

    // Well-formed, but not one of ours.
    let mut other = driftwatch_proto::key::JobKey::parse(&rig.key).unwrap();
    other.secret = rand::random();
    let good = std::mem::replace(&mut rig.key, other.encode());
    assert_eq!(refused(rig.job().submit().await), Error::KeyRefused);
    assert_eq!(rig.client().key().await, Err(Error::KeyRefused));

    let (_, elsewhere) = rig.new_key(Some(vec!["pi".into()])).await;
    rig.key = elsewhere;
    let not_allowed =
        |e: Error| matches!(e, Error::Refused { reason, .. } if reason == Reason::NotAllowed);
    assert!(not_allowed(refused(rig.job().submit().await)));
    let about = rig.client().key().await.unwrap();
    assert_eq!(
        (about.name.as_str(), about.expired, about.machines),
        ("tests", false, Some(vec!["pi".into()]))
    );

    rig.key = good;
    rig.accept(false).await;
    let e = refused(rig.job().submit().await);
    assert!(matches!(e, Error::Refused { reason, .. } if reason == Reason::MachineNotAccepting));
    rig.accept(true).await;

    // An expired key's job goes on, also after a restart, but there are no new ones.
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.app().db.expire_job_keys();
    rig.restart_control().await;
    assert!(not_allowed(refused(rig.job().submit().await)));
    let about = rig.client().key().await.unwrap();
    assert!(about.expired && about.machines.is_none());
    let mut kernel = rig.kernel(&id).await;
    let file = kernel.create("result").await;
    assert_eq!(kernel.write(&file, 0, "still here").await, Some(0));
    rig.docker.end(&container(&id), 0);
    assert!(finish(job).await.1.success());
}

#[tokio::test]
async fn a_revoked_key_ends_its_jobs() {
    let mut rig = Rig::new().await;
    let (key, token) = rig.new_key(Some(vec![MACHINE.into()])).await;
    let other = rig.submit().await;
    rig.key = token;
    let job = rig.submit().await;
    let id = other.id().to_string();
    rig.until(&id, State::Running).await;
    let revoke = || keys::revoke(Extract(rig.app().clone()), Path(key));
    assert!(revoke().await.is_ok());
    let (_, exit) = finish(job).await;
    assert_eq!(exit.reason, Some(Reason::KeyRevoked));
    assert_eq!(refused(rig.job().submit().await), Error::KeyRefused);
    assert!(revoke().await.is_err());
    // The other key's job doesn't notice.
    rig.docker.end(&container(&id), 0);
    assert!(finish(other).await.1.success());

    // One that runs ends too, and its files are gone at once.
    let (key, token) = rig.new_key(None).await;
    rig.key = token;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    let mut kernel = rig.kernel(&id).await;
    let revoked = keys::revoke(Extract(rig.app().clone()), Path(key)).await;
    assert!(revoked.is_ok());
    assert_eq!(finish(job).await.1.reason, Some(Reason::KeyRevoked));
    assert!(rig.is_clean() && kernel.is_dead().await);
}

#[tokio::test]
async fn how_many_jobs_revoking_a_key_would_end() {
    let rig = Rig::new().await;
    let jobs = async || {
        let keys = body(keys::list(Extract(rig.app().clone())).await.ok().unwrap()).await;
        let keys = keys["keys"].as_array().unwrap().clone();
        keys.iter()
            .map(|k| k["jobs"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    let (_, token) = rig.new_key(None).await;
    assert_eq!(jobs().await, vec![0, 0]);
    // What the list shows of the keys tells them apart.
    let rows = rig.app().db.job_keys().unwrap();
    assert!(rig.key.starts_with(&rows[0].hint) && token.starts_with(&rows[1].hint));
    assert_ne!(rows[0].hint, rows[1].hint);
    // One that runs, and one that waits for it.
    let (first, second) = (rig.submit().await, rig.submit().await);
    let id = first.id().to_string();
    rig.until(&id, State::Running).await;
    assert_eq!(jobs().await, vec![2, 0]);
    second.cancel();
    finish(second).await;
    rig.docker.end(&container(&id), 0);
    finish(first).await;
    eventually("they still count", async || jobs().await == vec![0, 0]).await;
}

/// The containers of jobs aren't among the machine's containers anywhere, and its submitter gets its log all the same.
#[tokio::test]
async fn the_containers_of_jobs_are_left_out() {
    let (url, inbox) = testing::switchboard().await;
    let rig = Rig::told(times(), Some(url)).await;
    // The job stays after its container has ended, until the keeper has.
    rig.docker.with(|w| w.keeper_ends = None);
    let mut job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    let mut lines = vec![];
    while lines.len() < 2 {
        match timeout(LONG, job.next()).await.unwrap().unwrap() {
            Event::Log { text, .. } => lines.push(text),
            _ => continue,
        }
    }
    assert_eq!(lines, ["one", "two"]);

    // A name or a label alone hides nothing.
    let (named, label) = (container("0123456789abcdef"), json!({"driftwatch.job": id}));
    rig.docker.add("web", json!({}));
    rig.docker.add("labelled", label);
    rig.docker.add(&named, json!({}));
    let others = [OWN_ID, &named, "labelled", "web"];
    let keeper = format!("{}-keeper", container(&id));
    let reads = |name: &str| {
        rig.docker
            .with(|w| w.logs_read.iter().filter(|n| *n == name).count())
    };
    let before = (reads(&container(&id)), reads(&keeper));
    assert_eq!(before.0, 1);

    rig.there(async |app| {
        let rule = |kind: Value| {
            json!({"name": "Rule", "enabled": true, "priority": 3, "machines": null,
                   "containers": null, "kind": kind})
        };
        app.db
            .set_notify_settings(&crate::control::db::NotifySettingsRow {
                token: Some("sb_good_0123456789".into()),
                enabled: true,
                link: true,
            })
            .unwrap();
        for kind in [
            json!({"type": "container", "stopped": true, "onlyFailures": false, "unhealthy": true,
                   "restarting": true, "recovery": true}),
            json!({"type": "containerUpdated"}),
            json!({"type": "log", "filter": {"pattern": "nothing says this"}, "cooldownSecs": 60,
                   "includeLine": true, "quietDuringUpgrades": false}),
        ] {
            let spec = rule(kind).to_string();
            assert!(app.db.insert_notify_rule(&spec, 100).unwrap().is_some());
        }
        app.notify.reload(&app.db).unwrap();
        crate::control::notify::Notifier::spawn_sender(app.clone());
        crate::control::notify::engine::spawn(app);
    })
    .await;
    rig.poll().await;

    // The list, which is also the web UI's, and the usage.
    let status = rig.app().registry.status(MACHINE).await;
    let names: Vec<_> = status.containers.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, others);
    let measured = status.stats.unwrap().containers;
    let mut measured: Vec<_> = measured.keys().map(String::as_str).collect();
    measured.sort_unstable();
    assert_eq!(measured, others);
    eventually("there are no sizes", async || {
        let sizes = rig.app().registry.status(MACHINE).await.sizes;
        assert!(!sizes.keys().any(|name| name.contains(&id)));
        sizes.len() == others.len()
    })
    .await;

    // Log rules follow the others only.
    eventually("no log rule follows", async || {
        others.iter().all(|name| reads(name) > 0)
    })
    .await;
    assert_eq!((reads(&container(&id)), reads(&keeper)), before);

    // MCP shows neither them nor their logs, also if asked by name.
    for (tool, args) in [
        ("list_containers", json!({})),
        ("get_usage", json!({"machine": MACHINE})),
        (
            "search_logs",
            json!({"machine": MACHINE, "pattern": "one", "since": "2020-01-01T00:00:00Z"}),
        ),
    ] {
        let (failed, answer) = rig.mcp(tool, args).await;
        assert!(!failed && answer.contains("web"), "{tool}: {answer}");
        assert!(!answer.contains(&id), "{tool}: {answer}");
    }
    for name in [container(&id), keeper.clone()] {
        let args = json!({"machine": MACHINE, "container": name});
        let (failed, answer) = rig.mcp("get_logs", args).await;
        assert!(failed && answer.contains("no container"), "{answer}");
    }

    // The job's container ends. One of the others does too, a poll later.
    rig.docker.end(&container(&id), 7);
    rig.poll().await;
    rig.docker.end("web", 1);
    rig.poll().await;
    let told = inbox.wait(1).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].1["title"], "web stopped on Worker");
    let images = rig.app().db.container_images().unwrap();
    let mut images: Vec<_> = images.iter().map(|(_, name, _)| name.as_str()).collect();
    images.sort_unstable();
    assert_eq!(images, others);

    rig.docker.end(&keeper, 0);
    let (_, exit) = finish(job).await;
    assert_eq!((exit.state, exit.code), (State::Done, Some(7)));
    assert!(inbox.quiet().await);
}

/// It sends no `job`, and has none.
#[test]
fn a_list_from_an_agent_from_before_jobs() {
    let old = json!({"id": "a", "name": "web", "image": "app", "state": "running", "status": "Up",
                     "created": 0, "project": null, "service": null});
    let new: crate::model::ContainerInfo = serde_json::from_value(old).unwrap();
    assert!(new.job.is_none());
    // Nor does a container without one change for an older Driftwatch.
    assert!(serde_json::to_value(new).unwrap().get("job").is_none());
}

// ---- without the library ----

/// A request by hand, without TLS. Returns the head of the answer, and the stream after it.
async fn raw(rig: &Rig, path: &str, headers: &[(&str, &str)]) -> (String, BufReader<TcpStream>) {
    let mut tcp = TcpStream::connect(rig.control.it.at).await.unwrap();
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: logs.agent.driftwatch\r\n");
    for (name, value) in headers {
        request += &format!("{name}: {value}\r\n");
    }
    tcp.write_all((request + "\r\n").as_bytes()).await.unwrap();
    let mut io = BufReader::new(tcp);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert!(io.read_line(&mut head).await.unwrap() > 0, "{head}");
    }
    (head, io)
}

async fn status(rig: &Rig, path: &str, headers: &[(&str, &str)]) -> u16 {
    let (head, _) = raw(rig, path, headers).await;
    head.split(' ').nth(1).unwrap().parse().unwrap()
}

const UPGRADE: [(&str, &str); 2] = [("Connection", "Upgrade"), ("Upgrade", "driftwatch-job/1")];

#[tokio::test]
async fn who_gets_a_stream() {
    let rig = Rig::new().await;
    let job = rig.submit().await;
    rig.until(job.id(), State::Running).await;
    let key = format!("Bearer {}", rig.key);
    let attach = "/api/v1/jobs/attach";
    let conn = "c".repeat(32);
    let agent = format!("/api/v1/agent/jobs/{}/data/{conn}", job.id());
    let submitter = format!("/api/v1/jobs/{}/data/{conn}", job.id());
    // Somebody who is signed in.
    rig.app().db.insert_passkey(b"pk", "Laptop", "{}").unwrap();
    let passkey = crate::control::db::Principal::Passkey(b"pk".to_vec());
    let cookie = crate::control::auth::start_session(rig.app(), &passkey).unwrap();
    let cookie = cookie.split(';').next().unwrap();

    for path in [attach, &agent, &submitter] {
        let ask = async |more: &[(&str, &str)]| {
            let headers: Vec<_> = UPGRADE.iter().chain(more).copied().collect();
            status(&rig, path, &headers).await
        };
        assert_eq!(ask(&[]).await, 401, "{path}");
        assert_eq!(ask(&[("Cookie", cookie)]).await, 401, "{path}");
        assert_eq!(ask(&[("Authorization", "Bearer dwjob_x")]).await, 401);
        // A web page, even with the key.
        let page = [
            ("Authorization", key.as_str()),
            ("Origin", "https://evil.example"),
        ];
        assert_eq!(ask(&page).await, 403, "{path}");
    }
    let auth = ("Authorization", key.as_str());
    let about = "/api/v1/jobs/key";
    assert_eq!(status(&rig, about, &[("Cookie", cookie)]).await, 401);
    let page = [auth, ("Origin", "https://evil.example")];
    assert_eq!(status(&rig, about, &page).await, 403);
    assert_eq!(status(&rig, about, &[auth]).await, 200);
    // The key alone doesn't open another submitter's files, nor is it the agent's token.
    let with_key = [UPGRADE[0], UPGRADE[1], auth];
    assert_eq!(status(&rig, &submitter, &with_key).await, 401);
    assert_eq!(status(&rig, &agent, &with_key).await, 401);
    let wrong = [UPGRADE[0], UPGRADE[1], auth, (TOKEN_HEADER, "x")];
    assert_eq!(status(&rig, &submitter, &wrong).await, 401);
    assert_eq!(status(&rig, attach, &[auth]).await, 426);
    let own = [UPGRADE[0], UPGRADE[1], auth, ("Origin", URL)];
    assert_eq!(status(&rig, attach, &own).await, 101);

    // Keys are made in the web UI only, by somebody who is signed in.
    for path in [
        "/api/jobs/keys",
        "/api/jobs/lan",
        "/api/machines/worker/jobs",
    ] {
        assert_eq!(status(&rig, path, &[auth]).await, 401, "{path}");
        let signed_in = status(&rig, path, &[("Cookie", cookie)]).await;
        assert_eq!(signed_in, 200, "{path}");
    }
    assert_eq!(status(&rig, "/api/v1/ca", &[]).await, 200);
}

struct ByHand(BufReader<TcpStream>);

impl ByHand {
    async fn attach(rig: &Rig, token: Option<&str>, first: Value) -> Self {
        let key = format!("Bearer {}", rig.key);
        let mut headers = vec![UPGRADE[0], UPGRADE[1], ("Authorization", key.as_str())];
        headers.extend(token.map(|t| (TOKEN_HEADER, t)));
        let (head, io) = raw(rig, "/api/v1/jobs/attach", &headers).await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        let mut it = Self(io);
        it.say(first).await;
        it
    }

    async fn say(&mut self, message: Value) {
        let line = format!("{message}\n");
        self.0.get_mut().write_all(line.as_bytes()).await.unwrap();
    }

    /// `None` at the end of the stream.
    async fn next(&mut self) -> Option<Value> {
        let mut line = String::new();
        let read = timeout(LONG, self.0.read_line(&mut line)).await;
        let any = read.expect("nothing came").unwrap_or(0) > 0;
        any.then(|| serde_json::from_str(&line).unwrap())
    }

    /// The next message of a type, or `None` if the stream ends before.
    async fn hear(&mut self, kind: &str) -> Option<Value> {
        loop {
            let message = self.next().await?;
            if message["type"] == kind {
                return Some(message);
            }
        }
    }
}

fn by_hand() -> Value {
    json!({"type": "submit", "version": 1, "machine": MACHINE, "image": "ghcr.io/example/worker:1",
           "user": {"ids": {"uid": 1000, "gid": 1000}}})
}

#[tokio::test]
async fn files_that_never_got_to_the_disk() {
    let rig = Rig::new().await;
    let mut it = ByHand::attach(&rig, None, by_hand()).await;
    let accepted = it.hear("accepted").await.unwrap();
    let (job, token) = (&accepted["job"], accepted["token"].as_str().unwrap());
    it.hear("sendEnv").await.unwrap();
    it.say(json!({"type": "env", "variables": {}})).await;
    let id = job.as_str().unwrap();
    rig.until(id, State::Running).await;
    rig.docker.end(&container(id), 0);
    it.hear("sync").await.unwrap();

    // Whoever connects again is asked again, and the stream before it ends.
    let resume = json!({"type": "resume", "version": 1, "job": job});
    let mut again = ByHand::attach(&rig, Some(token), resume.clone()).await;
    again.hear("sync").await.unwrap();
    assert!(it.hear("exit").await.is_none());
    let full = json!({"type": "synced", "error": "No space left on device"});
    again.say(full).await;
    let exit = again.hear("exit").await.unwrap();
    assert_eq!(exit["state"], "failed");
    assert_eq!(exit["reason"], "writesUnconfirmed");
    assert!(exit["message"].as_str().unwrap().contains("No space left"));
    // The result can be read again, but only with the job's own token.
    let exit = ByHand::attach(&rig, Some(token), resume.clone()).await;
    assert_eq!({ exit }.hear("exit").await.unwrap()["state"], "failed");
    let mut wrong = ByHand::attach(&rig, Some("x"), resume).await;
    assert_eq!(wrong.hear("exit").await.unwrap()["reason"], "notAllowed");
}

/// The container goes right after the answer to `sync`, and its log with it.
#[tokio::test]
async fn the_whole_log_comes_before_the_question_whether_all_is_there() {
    let rig = Rig::new().await;
    let mut it = ByHand::attach(&rig, None, by_hand()).await;
    let accepted = it.hear("accepted").await.unwrap();
    let id = accepted["job"].as_str().unwrap().to_string();
    it.hear("sendEnv").await.unwrap();
    it.say(json!({"type": "env", "variables": {}})).await;
    rig.until(&id, State::Running).await;
    rig.docker.with(|w| w.log.extend([(3, "x"); 5000]));
    rig.docker.end(&container(&id), 0);
    let mut lines = 0;
    loop {
        let message = it.next().await.expect("it closed");
        match message["type"].as_str().unwrap() {
            "log" => lines += 1,
            "sync" => break,
            _ => {}
        }
    }
    assert_eq!(lines, 5002);
}

#[tokio::test]
async fn submissions_that_make_no_sense() {
    let rig = Rig::new().await;
    for (field, value, reason) in [
        ("version", json!(99), "badRequest"),
        ("image", json!("--privileged"), "badRequest"),
        ("timeout", json!(0), "badRequest"),
        ("startWithin", json!(u64::MAX), "badRequest"),
        ("envNames", json!(["A", "A"]), "badRequest"),
        ("machine", json!("nobody"), "notAllowed"),
        ("machine", json!("nas"), "machineNotAccepting"),
        (
            "mounts",
            json!([{"target": "/a"}, {"target": "/a/b"}]),
            "badRequest",
        ),
    ] {
        let mut wrong = by_hand();
        wrong[field] = value;
        let mut it = ByHand::attach(&rig, None, wrong).await;
        let exit = it.hear("exit").await.unwrap();
        assert_eq!(exit["reason"], reason, "{field}");
    }
    let mut it = ByHand::attach(&rig, None, json!({"type": "cancel"})).await;
    assert_eq!(it.hear("exit").await.unwrap()["reason"], "badRequest");

    // Values that don't belong to the names.
    let mut it = ByHand::attach(&rig, None, by_hand()).await;
    it.hear("sendEnv").await.unwrap();
    it.say(json!({"type": "env", "variables": {"hunter2": "x"}}))
        .await;
    let exit = it.hear("exit").await.unwrap();
    assert_eq!(exit["reason"], "badRequest");
    assert!(!exit.to_string().contains("hunter2"));
    assert!(rig.is_clean());
}
