//! The whole way from the agent's routes to a fake Docker, without a kernel that mounts anything.

use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener};

use super::*;
use crate::jobs::docker_jobs;
use crate::jobs::fake_docker::{FakeDocker, NO_PROGRAM, OWN_ID};
use crate::jobs::tests::PORTS;

const ID: &str = "4f0123456789abcdef";
const OTHER: &str = "another0123456789";
const SHIFTED: Ids = Ids {
    shift: 200_000,
    users: 65_536,
    groups: 65_536,
};
const LONG: Duration = Duration::from_secs(10);

/// An agent with its ports on other addresses than it believes.
struct Agent {
    client: Client,
    at: Vec<std::net::SocketAddr>,
    jobs: Shared,
}

async fn agent(docker: &FakeDocker) -> Agent {
    agent_since(docker, None).await
}

/// The routes of an agent for other tests, and where its ports really are. Its keeper may take long. `quick`: how long it
/// waits for what `docker-jobs` says about its jobs.
pub async fn routes(docker: &FakeDocker, quick: Duration) -> (Router, Vec<std::net::SocketAddr>) {
    let times = Times {
        stall: Duration::from_secs(30),
        retry: Duration::from_millis(20),
        answer: quick,
    };
    let (jobs, at) = build(docker, None, times, quick).await;
    (router(jobs), at)
}

/// On a machine that started then.
async fn agent_since(docker: &FakeDocker, booted_at: Option<i64>) -> Agent {
    let times = Times {
        stall: Duration::from_millis(600),
        retry: Duration::from_millis(20),
        answer: Duration::from_secs(1),
    };
    let (jobs, at) = build(docker, booted_at, times, QUICK).await;
    let socket = docker
        .dir
        .0
        .join(format!("agent-{}", rand::random::<u64>()));
    let listener = UnixListener::bind(&socket).unwrap();
    let app = router(Arc::clone(&jobs));
    tokio::spawn(async move { axum::serve(listener, app).await });
    Agent {
        client: Client::new(socket, "the agent"),
        at,
        jobs,
    }
}

async fn build(
    docker: &FakeDocker,
    booted_at: Option<i64>,
    times: Times,
    quick: Duration,
) -> (Shared, Vec<std::net::SocketAddr>) {
    let settings = Settings {
        docker: docker.dir.0.join("jobs.sock"),
        address: Ipv4Addr::new(172, 30, 0, 2),
        ports: PORTS,
    };
    let mut jobs = Jobs::new(settings, Ok(SHIFTED), times);
    jobs.booted_at = booted_at;
    jobs.docker = jobs.docker.with_quick(quick);
    let jobs = Arc::new(jobs);
    let (mut listeners, mut at) = (vec![], vec![]);
    for _ in PORTS.iter() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        at.push(listener.local_addr().unwrap());
        listeners.push(listener);
    }
    jobs.ports.accept_on(listeners);
    *jobs.deaf.lock().unwrap() = None;
    (jobs, at)
}

/// An agent that knows that there are no jobs yet.
async fn ready() -> (FakeDocker, Agent) {
    let docker = FakeDocker::start();
    docker_jobs::tests::serve(&docker);
    let agent = agent(&docker).await;
    agent.put(json!({})).await.unwrap();
    (docker, agent)
}

/// It answers, but streams never come.
fn target() -> serde_json::Value {
    serde_json::to_value(crate::jobs::dial::tests::nowhere()).unwrap()
}

fn job() -> serde_json::Value {
    json!({
        "image": "ghcr.io/example/worker", "args": ["process"], "env": {"KEY": "hunter2"},
        "user": {"ids": {"uid": 1000, "gid": 1000}},
        "mounts": [{"target": "/in", "readOnly": true}, {"target": "/out"}],
        "timeout": 3600, "port": 20490, "exportPath": format!("/{}", "x".repeat(32)),
        "data": target(),
    })
}

fn known(timeout: u64) -> serde_json::Value {
    json!({"port": 20490, "timeout": timeout, "data": target()})
}

impl Agent {
    async fn put(&self, jobs: serde_json::Value) -> Result<Worker, Refused> {
        let body = json!({"jobs": jobs});
        self.client
            .json(Method::PUT, "/v1/jobs", Some(&body), Some(QUICK))
            .await
    }

    async fn post(&self, id: &str, job: &serde_json::Value) -> Result<(), Refused> {
        let path = format!("/v1/jobs/{id}");
        let sent = self
            .client
            .bytes(Method::POST, &path, Some(job), Some(QUICK));
        sent.await.map(drop)
    }

    async fn delete(&self, id: &str) -> Result<(), Refused> {
        let path = format!("/v1/jobs/{id}");
        let sent = self
            .client
            .bytes(Method::DELETE, &path, None::<&()>, Some(QUICK));
        sent.await.map(drop)
    }

    async fn worker(&self) -> Worker {
        self.client.get("/v1/jobs").await.unwrap()
    }

    async fn events(&self, id: &str) -> Events {
        let path = format!("/v1/jobs/{id}/events");
        let response = self.client.send(Method::GET, &path, None::<&()>).await;
        Events(response.unwrap().into_body())
    }

    /// Whether the job's port answers with an error.
    async fn is_dead(&self) -> bool {
        let mut tcp = TcpStream::connect(self.at[0]).await.unwrap();
        tcp.write_all(&[0x80, 0, 0, 4, 0, 0, 0, 7]).await.unwrap();
        let answer = tokio::time::timeout(Duration::from_millis(300), tcp.read_u8());
        matches!(answer.await, Ok(Ok(0x80)))
    }
}

struct Events(Incoming);

impl Events {
    /// The next state, or `None` at the end.
    async fn next(&mut self) -> Option<Status> {
        let frame = tokio::time::timeout(LONG, self.0.frame())
            .await
            .expect("no event")?;
        Some(serde_json::from_slice(&frame.unwrap().into_data().unwrap()).unwrap())
    }

    async fn until(&mut self, phase: Phase) -> Status {
        loop {
            let status = self.next().await.expect("the events ended");
            if status.phase == phase {
                return status;
            }
        }
    }
}

fn name() -> String {
    format!("driftwatch-job-{ID}")
}

fn is_gone(docker: &FakeDocker) -> bool {
    docker.with(|w| w.containers.keys().all(|k| k == OWN_ID) && w.volumes.is_empty())
}

async fn eventually(what: &str, mut is: impl AsyncFnMut() -> bool) {
    for _ in 0..500 {
        if is().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what}");
}

#[test]
fn the_shift_of_ids() {
    let shifted = id_range("         0     200000      65536\n");
    assert_eq!(shifted, Ok((200_000, 65_536)));
    let own = id_range("         0          0 4294967295\n");
    assert_eq!(own, Ok((0, u32::MAX)));
    for odd in [
        "",
        "1 200000 65536\n",
        "0 1000 1\n1 100000 65536\n",
        "a b c\n",
    ] {
        assert!(id_range(odd).is_err(), "{odd:?}");
    }
}

#[tokio::test]
async fn ids_that_containers_cant_have_are_refused() {
    let (docker, agent) = ready().await;
    let submit = async |uid: u32, gid: u32| {
        let mut job = job();
        job["user"] = json!({"ids": {"uid": uid, "gid": gid}});
        agent.post(ID, &job).await
    };
    for (uid, gid, says) in [(70_000, 0, "user id 70000"), (0, 65_536, "group id 65536")] {
        let refused = submit(uid, gid).await.unwrap_err();
        assert_eq!(refused.reason, Some(Reason::BadRequest));
        assert!(refused.message.contains(says), "{refused}");
        assert!(refused.message.contains("the highest one there is 65535"));
    }
    assert!(docker.with(|w| w.changes.is_empty()) && agent.worker().await.jobs.is_empty());
    submit(65_535, 65_535).await.unwrap();
    // Without a shift, every id exists.
    let own = Ids {
        shift: 0,
        users: u32::MAX,
        groups: u32::MAX,
    };
    let high = User::Ids {
        uid: 1_001_230_000,
        gid: 70_000,
    };
    assert!(own.check(high).is_ok() && SHIFTED.check(User::Image).is_ok());
}

#[tokio::test]
async fn an_agent_outside_the_user_namespace_says_so() {
    let (docker, _) = ready().await;
    let settings = Settings {
        docker: docker.dir.0.join("jobs.sock"),
        address: Ipv4Addr::new(172, 30, 0, 2),
        ports: PORTS,
    };
    let times = Times {
        stall: LONG,
        retry: LONG,
        answer: LONG,
    };
    let jobs = Jobs::new(
        settings,
        Ok(Ids {
            shift: 0,
            ..SHIFTED
        }),
        times,
    );
    *jobs.deaf.lock().unwrap() = None;
    let worker = jobs.overview().await;
    assert!(!worker.ready && worker.problem.unwrap().contains("userns_mode"));
}

#[tokio::test]
async fn a_job_from_its_start_to_its_removal() {
    let (docker, agent) = ready().await;
    let worker = agent.worker().await;
    assert!(worker.ready && !worker.holding, "{:?}", worker.problem);
    assert_eq!((worker.id_shift, worker.cpus), (200_000, 8));
    assert!(agent.is_dead().await);

    agent.post(ID, &job()).await.unwrap();
    let mut events = agent.events(ID).await;
    let running = events.until(Phase::Running).await;
    assert_eq!(running.started_at, Some(1_798_761_600_000_000));
    assert!(running.image_id.as_ref().unwrap().starts_with("sha256:"));
    assert!(!agent.is_dead().await);
    assert_eq!(agent.worker().await.jobs[0].status, running);

    docker.end(&name(), 7);
    let ended = events.until(Phase::Ended).await;
    assert_eq!((ended.exit_code, ended.reason), (Some(7), None));
    // Until the submitter has synced, nothing is taken away.
    assert!(!agent.is_dead().await && !is_gone(&docker));
    // Whoever asks again sees the same.
    assert_eq!(agent.events(ID).await.next().await, Some(ended));

    agent.delete(ID).await.unwrap();
    assert!(agent.is_dead().await && is_gone(&docker));
    assert!(agent.worker().await.jobs.is_empty());
    while let Some(status) = events.next().await {
        assert_eq!(status.phase, Phase::Removing);
    }
    agent.delete(ID).await.unwrap();
}

#[tokio::test]
async fn what_is_taken_or_wrong_is_refused() {
    let (docker, agent) = ready().await;
    agent.post(ID, &job()).await.unwrap();
    assert!(
        agent
            .post(ID, &job())
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );
    assert!(
        agent
            .post(OTHER, &job())
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );
    for (field, value) in [
        ("port", json!(22)),
        ("timeout", json!(0)),
        ("privileged", json!(true)),
        ("network", json!("host")),
        ("env", json!("hunter2")),
        (
            "data",
            json!({"address": "logs.example.lan:443", "serverName": "a", "token": "hunter2"}),
        ),
        ("mounts", json!([{"target": "/in"}, {"target": "/in/sub"}])),
    ] {
        let mut wrong = job();
        wrong["port"] = json!(20491);
        wrong[field] = value;
        let refused = agent.post(OTHER, &wrong).await.unwrap_err();
        assert!(refused.is(StatusCode::BAD_REQUEST), "{field}");
        assert!(!refused.message.contains("hunter2"), "{field}");
    }
    let path = format!("/v1/jobs/{OTHER}/events");
    let gone = agent.client.send(Method::GET, &path, None::<&()>);
    assert!(gone.await.unwrap_err().is(StatusCode::GONE));
    assert_eq!(agent.worker().await.jobs.len(), 1);
    drop(docker);
}

#[tokio::test]
async fn a_job_that_takes_too_long_loses_its_files_first() {
    let (docker, agent) = ready().await;
    let mut short = job();
    short["timeout"] = json!(1);
    agent.post(ID, &short).await.unwrap();
    let ended = agent.events(ID).await.until(Phase::Ended).await;
    assert_eq!(
        (ended.reason, ended.exit_code),
        (Some(Reason::Timeout), None)
    );
    assert!(agent.is_dead().await);
    docker.with(|w| {
        assert_eq!(w.containers[&name()].exit_code, 137);
        // Its logs can still be read.
        assert!(w.changes.iter().all(|c| c.0 != Method::DELETE));
    });
}

#[tokio::test]
async fn failures_say_why_and_end_the_port() {
    for (change, reason) in [
        (
            (|w| w.pull = Err("pull access denied")) as fn(&mut crate::jobs::fake_docker::World),
            Reason::ImageNotFound,
        ),
        (|w| w.pull = Ok("arm64"), Reason::ImageArchitecture),
        (
            |w| w.keeper_says = "mount 0: Input/output error",
            Reason::MountFailed,
        ),
        (
            |w| w.start_fails = Some(NO_PROGRAM),
            Reason::ContainerFailed,
        ),
    ] {
        let (docker, agent) = ready().await;
        docker.with(change);
        agent.post(ID, &job()).await.unwrap();
        let ended = agent.events(ID).await.until(Phase::Ended).await;
        assert_eq!(ended.reason, Some(reason));
        assert!(agent.is_dead().await);
        agent.delete(ID).await.unwrap();
        assert!(is_gone(&docker));
    }
}

#[tokio::test]
async fn writes_are_only_confirmed_by_the_keeper() {
    // One reports an error, the other never comes back, and the submitter sends nothing either.
    for keeper_ends in [Some(3), None] {
        let (docker, agent) = ready().await;
        docker.with(|w| w.keeper_ends = keeper_ends);
        agent.post(ID, &job()).await.unwrap();
        let mut events = agent.events(ID).await;
        events.until(Phase::Running).await;
        docker.end(&name(), 0);
        let ended = events.until(Phase::Ended).await;
        assert_eq!(ended.reason, Some(Reason::WritesUnconfirmed));
        // The job itself was fine, and that is known too.
        assert_eq!(ended.exit_code, Some(0));
        assert!(agent.is_dead().await);
    }
}

#[tokio::test]
async fn an_agent_that_restarts_goes_on_with_the_job() {
    let (docker, first) = ready().await;
    first.post(ID, &job()).await.unwrap();
    first.events(ID).await.until(Phase::Running).await;
    // Another agent for the same Docker stands for the same one after its restart.
    let agent = agent(&docker).await;
    assert!(agent.worker().await.holding);
    assert!(!agent.is_dead().await, "a port on hold answers nothing");
    assert!(
        agent
            .post(OTHER, &job())
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );
    assert!(agent.delete(ID).await.unwrap_err().is(StatusCode::CONFLICT));

    // Docker says it started on 2027-01-01, and that counts.
    let worker = agent
        .put(json!({ID: known(100 * 365 * 86400)}))
        .await
        .unwrap();
    assert!(!worker.holding && worker.jobs.len() == 1);
    let mut events = agent.events(ID).await;
    events.until(Phase::Running).await;
    assert!(!agent.is_dead().await);
    docker.end(&name(), 0);
    assert_eq!(events.until(Phase::Ended).await.reason, None);
    agent.delete(ID).await.unwrap();
    assert!(is_gone(&docker));
}

#[tokio::test]
async fn time_goes_on_while_the_agent_is_away() {
    let (docker, first) = ready().await;
    first.post(ID, &job()).await.unwrap();
    first.events(ID).await.until(Phase::Running).await;
    let now = now_micros();
    if now / 1_000_000 < 1_798_761_600 + 2 {
        // The fake Docker's date of the start is still to come on this machine's clock.
        return;
    }
    let agent = agent(&docker).await;
    agent.put(json!({ID: known(1)})).await.unwrap();
    let ended = agent.events(ID).await.until(Phase::Ended).await;
    assert_eq!(ended.reason, Some(Reason::Timeout));
    docker.with(|w| assert_eq!(w.containers[&name()].state, "exited"));
}

#[tokio::test]
async fn a_machine_that_restarted_lost_its_job() {
    // The fake Docker's containers start at this second.
    const STARTED: i64 = 1_798_761_600;
    for (booted_at, lost) in [(STARTED + 1, true), (STARTED, false)] {
        let (docker, first) = ready().await;
        first.post(ID, &job()).await.unwrap();
        first.events(ID).await.until(Phase::Running).await;
        docker.end(&name(), 255);
        let agent = agent_since(&docker, Some(booted_at)).await;
        agent
            .put(json!({ID: known(100 * 365 * 86400)}))
            .await
            .unwrap();
        let ended = agent.events(ID).await.until(Phase::Ended).await;
        assert_eq!(ended.reason == Some(Reason::MachineLost), lost);
    }
}

#[tokio::test]
async fn without_a_way_to_driftwatch_nothing_is_pulled() {
    let (docker, agent) = ready().await;
    let mut job = job();
    job["data"]["address"] = json!("127.0.0.1:9");
    agent.post(ID, &job).await.unwrap();
    let ended = agent.events(ID).await.until(Phase::Ended).await;
    assert_eq!(ended.reason, Some(Reason::LanUnreachable));
    assert!(docker.with(|w| w.changes.is_empty()));
}

#[tokio::test]
async fn jobs_that_nobody_knows_are_removed() {
    let (docker, first) = ready().await;
    first.post(ID, &job()).await.unwrap();
    first.events(ID).await.until(Phase::Running).await;
    // From before its restart, so only Docker has it.
    let agent = agent(&docker).await;
    agent.put(json!({})).await.unwrap();
    assert!(agent.is_dead().await);
    eventually("the job is still there", async || is_gone(&docker)).await;

    // And one that the agent itself knows.
    agent.post(ID, &job()).await.unwrap();
    agent.events(ID).await.until(Phase::Running).await;
    agent.put(json!({})).await.unwrap();
    assert!(agent.is_dead().await);
    eventually("the job is still there", async || {
        is_gone(&docker) && agent.worker().await.jobs.is_empty()
    })
    .await;
}

#[tokio::test]
async fn a_job_that_never_started_is_not_started_again() {
    let docker = FakeDocker::start();
    docker_jobs::tests::serve(&docker);
    let agent = agent(&docker).await;
    agent.put(json!({ID: known(3600)})).await.unwrap();
    let ended = agent.events(ID).await.until(Phase::Ended).await;
    assert_eq!(ended.reason, Some(Reason::Internal));
    assert!(ended.message.unwrap().contains("before"));
    assert!(docker.with(|w| w.changes.is_empty()));
}

#[tokio::test]
async fn a_list_of_jobs_with_a_mistake_changes_nothing() {
    let docker = FakeDocker::start();
    docker_jobs::tests::serve(&docker);
    let agent = agent(&docker).await;
    let mut wrong = known(3600);
    wrong["port"] = json!(22);
    for jobs in [
        json!({ID: known(3600), OTHER: known(3600)}),
        json!({ID: wrong}),
        json!({"short": known(3600)}),
    ] {
        assert!(
            agent
                .put(jobs)
                .await
                .unwrap_err()
                .is(StatusCode::BAD_REQUEST)
        );
        let worker = agent.worker().await;
        assert!(worker.holding && worker.jobs.is_empty());
    }
}

#[tokio::test]
async fn a_known_job_gets_its_new_token_without_a_new_task() {
    let (docker, agent) = ready().await;
    agent.post(ID, &job()).await.unwrap();
    let mut events = agent.events(ID).await;
    events.until(Phase::Running).await;
    agent.put(json!({ID: known(3600)})).await.unwrap();
    let mut moved = known(3600);
    moved["port"] = json!(20491);
    assert!(
        agent
            .put(json!({ID: moved}))
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );
    docker.end(&name(), 0);
    assert_eq!(events.until(Phase::Ended).await.reason, None);
    assert_eq!(docker.bodies("/containers/create").len(), 2);
}

#[tokio::test]
async fn a_worker_says_what_is_missing() {
    let docker = FakeDocker::start();
    let agent = agent(&docker).await;
    let worker = agent.worker().await;
    assert!(!worker.ready && worker.problem.unwrap().contains("docker-jobs"));
    docker_jobs::tests::serve(&docker);
    assert!(agent.worker().await.ready);
    *agent.jobs.deaf.lock().unwrap() = Some("listen on 172.30.0.2:20490: no".into());
    assert!(agent.worker().await.problem.unwrap().contains("listen"));
    agent.put(json!({})).await.unwrap();
    let refused = agent.post(ID, &job()).await.unwrap_err();
    assert!(refused.is(StatusCode::SERVICE_UNAVAILABLE));
}

#[tokio::test]
async fn a_test_pulls_nothing() {
    let (docker, agent) = ready().await;
    assert!(agent.worker().await.tests);
    let ping = agent
        .client
        .bytes(Method::GET, "/v1/jobs/ping", None::<&()>, Some(QUICK));
    assert!(ping.await.unwrap().is_empty());

    let mut test = job();
    test["test"] = json!(true);
    let refused = agent.post(ID, &test).await.unwrap_err();
    assert!(refused.is(StatusCode::BAD_REQUEST), "it takes no command");
    for field in ["args", "env"] {
        test.as_object_mut().unwrap().remove(field);
    }
    test["mounts"] = json!([{"target": "/files"}]);
    test["user"] = json!({"ids": {"uid": 0, "gid": 0}});
    test["network"] = json!("none");
    agent.post(ID, &test).await.unwrap();
    agent.events(ID).await.until(Phase::Running).await;
    assert!(docker.bodies("/images/create").is_empty());
    let request = docker.with(|w| w.containers[&name()].request.clone());
    assert_eq!(request["Cmd"], json!(["job-test"]));
    agent.delete(ID).await.unwrap();
    assert!(is_gone(&docker));
}

/// While a mount hangs, Docker says nothing. The control server waits for this answer before it goes on with a job.
#[tokio::test]
async fn it_answers_soon_while_docker_says_nothing() {
    let (docker, agent) = ready().await;
    docker.with(|w| w.mount_hangs = true);
    agent.post(ID, &job()).await.unwrap();
    let keeper = format!("/containers/{}-keeper/start", name());
    eventually("no mount", async || !docker.bodies(&keeper).is_empty()).await;
    let start = Instant::now();
    let worker = agent.worker().await;
    assert!(start.elapsed() < LONG / 2, "{:?}", start.elapsed());
    assert!(!worker.ready && worker.problem.unwrap().contains("in time"));
    assert_eq!(worker.jobs.len(), 1);
    docker.with(|w| w.mount_hangs = false);
}

#[tokio::test]
async fn a_login_is_for_the_pull_only() {
    let (docker, agent) = ready().await;
    assert!(agent.worker().await.logins);
    let login = |scope: &str| json!({"scope": scope, "username": "made-up-user", "password": "made-up-password"});
    let mut job = job();
    for (scope, field) in [
        ("ghcr.io/other", None),
        ("ghcr.io/example", Some("identitytoken")),
    ] {
        job["login"] = login(scope);
        if let Some(field) = field {
            job["login"][field] = json!("made-up-password");
        }
        let refused = agent.post(ID, &job).await.unwrap_err();
        assert!(refused.is(StatusCode::BAD_REQUEST));
        assert!(!refused.message.contains("made-up"), "{refused}");
    }
    job["login"] = login("ghcr.io/example");
    agent.post(ID, &job).await.unwrap();
    agent.events(ID).await.until(Phase::Running).await;
    docker.with(|w| {
        assert_eq!(w.logins.len(), 1);
        let sent = crate::jobs::registry::tests::read(w.logins[0].as_deref().unwrap());
        assert_eq!(sent["password"], "made-up-password");
        // Nothing else that Docker was asked for has it.
        assert!(!format!("{:?}", w.changes).contains("made-up"));
    });
    agent.delete(ID).await.unwrap();

    // One without a login reads as it always did for an older agent.
    job.as_object_mut().unwrap().remove("login");
    let start: StartJob = serde_json::from_value(job).unwrap();
    assert!(serde_json::to_value(&start).unwrap().get("login").is_none());
}
