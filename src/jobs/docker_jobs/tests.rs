//! Against a fake Docker: what `docker-jobs` asks it for, and what it refuses.

use driftwatch_proto::Secret;

use super::*;
use crate::jobs::fake_docker::{FakeDocker, NO_PROGRAM, OWN_ID, image_id};
use crate::jobs::tests::{PORTS, job};

const ID: &str = "4f0123456789abcdef";

/// `docker-jobs` on a socket next to the fake Docker's.
pub fn serve(docker: &FakeDocker) -> Client {
    let listen = docker.dir.0.join("jobs.sock");
    let settings = Settings {
        docker: docker.socket(),
        listen: listen.clone(),
        address: Ipv4Addr::new(172, 30, 0, 2),
        ports: PORTS,
    };
    let server = Arc::new(Server::new(settings, OWN_ID.into()));
    let listener = UnixListener::bind(&listen).unwrap();
    let docker = docker.clone();
    let older = move |answer: Response| {
        let left_out = docker.with(|w| {
            let older = [(w.before_tests, "tests"), (w.before_logins, "logins")];
            older.map(|(is, field)| is.then(|| format!(r#""{field}":true,"#)))
        });
        async move {
            let (head, body) = answer.into_parts();
            let body = body.collect().await.unwrap().to_bytes();
            if left_out.iter().all(Option::is_none) {
                return Response::from_parts(head, axum::body::Body::from(body));
            }
            let mut text = String::from_utf8_lossy(&body).into_owned();
            for field in left_out.iter().flatten() {
                text = text.replace(field, "");
            }
            Response::from_parts(head, axum::body::Body::from(text))
        }
    };
    let routes = router(server).layer(axum::middleware::map_response(older));
    tokio::spawn(async move { axum::serve(listener, routes).await });
    Client::new(listen, "docker-jobs")
}

/// With the image of `job()` already pulled.
async fn ready() -> (FakeDocker, Client) {
    let docker = FakeDocker::start();
    docker.with(|w| w.images.insert(image_id('a'), "amd64"));
    let jobs = serve(&docker);
    (docker, jobs)
}

async fn put(jobs: &Client, body: &impl Serialize) -> Result<(), Refused> {
    let path = format!("/jobs/{ID}");
    jobs.bytes(Method::PUT, &path, Some(body), Some(QUICK))
        .await
        .map(drop)
}

async fn call(jobs: &Client, method: Method, path: &str) -> Result<Bytes, Refused> {
    let path = format!("/jobs/{ID}{path}");
    jobs.bytes(method, &path, None::<&()>, Some(QUICK)).await
}

#[tokio::test]
async fn a_job_becomes_exactly_these_requests() {
    let (docker, jobs) = ready().await;
    put(&jobs, &job()).await.unwrap();

    let label = json!({"driftwatch.job": ID});
    let options = |n: u32| {
        json!({
            "type": "nfs", "device": format!(":/{}/{n}", "x".repeat(32)),
            "o": "addr=172.30.0.2,port=20490,mountport=20490,nfsvers=3,proto=tcp,mountproto=tcp,hard,nolock,nosuid,nodev,noresvport,rsize=1048576,wsize=1048576,acregmin=1,acregmax=5,acdirmin=1,acdirmax=5,nconnect=4",
        })
    };
    let name = |rest: &str| format!("driftwatch-job-{ID}{rest}");
    assert_eq!(
        docker.bodies("/volumes/create"),
        [
            json!({"Name": name("-mount-0"), "Driver": "local", "Labels": label, "DriverOpts": options(0)}),
            json!({"Name": name("-mount-1"), "Driver": "local", "Labels": label, "DriverOpts": options(1)}),
            json!({"Name": name("-scratch-0"), "Driver": "local", "Labels": label, "DriverOpts": {}}),
        ]
    );

    let mount = |rest: &str, target: &str, read_only: bool| {
        json!({"Type": "volume", "Source": name(rest), "Target": target, "ReadOnly": read_only,
               "VolumeOptions": {"NoCopy": true}})
    };
    let logs = json!({"Type": "local", "Config": {"max-size": "10m", "max-file": "3"}});
    let made = docker.bodies("/containers/create");
    assert_eq!(made.len(), 2);
    assert_eq!(
        made[0],
        json!({
            "Image": image_id('0'),
            "Entrypoint": ["/usr/local/bin/driftwatch"],
            "Cmd": ["keeper", "--mounts", "2", "--scratch", "1"],
            "User": "0:0", "Labels": label, "Healthcheck": {"Test": ["NONE"]},
            "HostConfig": {
                "Mounts": [mount("-mount-0", "/mounts/0", true), mount("-mount-1", "/mounts/1", false),
                           mount("-scratch-0", "/scratch/0", false)],
                "NetworkMode": "none", "ReadonlyRootfs": true, "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges"], "Memory": 67_108_864, "MemorySwap": 67_108_864,
                "PidsLimit": 64, "RestartPolicy": {"Name": "no"}, "LogConfig": logs,
            },
        })
    );
    assert_eq!(
        made[1],
        json!({
            "Image": image_id('a'), "Cmd": ["process", "/in"], "Env": ["QUALITY=high"], "User": "1000:1000",
            "Labels": {"driftwatch.job": ID, "driftwatch.job.image": "ghcr.io/example/worker:1"},
            "HostConfig": {
                "Mounts": [mount("-mount-0", "/in", true), mount("-mount-1", "/out", false),
                           mount("-scratch-0", "/tmp", false)],
                "NetworkMode": "driftwatch-jobs", "CapDrop": ["ALL"], "SecurityOpt": ["no-new-privileges"],
                "Memory": 8_000_000_000u64, "MemorySwap": 8_000_000_000u64, "NanoCpus": 8_000_000_000i64,
                "PidsLimit": 4096, "RestartPolicy": {"Name": "no"}, "LogConfig": logs,
            },
        })
    );
    // The keeper has the mounts open, and the job waits for its start.
    docker.with(|w| {
        assert_eq!(w.containers[&name("-keeper")].state, "running");
        assert_eq!(w.containers[&name("")].state, "created");
    });
}

/// Whatever image it names, and although none was pulled.
#[tokio::test]
async fn a_test_runs_only_this_program() {
    let docker = FakeDocker::start();
    let jobs = serve(&docker);
    let mut test = crate::jobs::tests::test_job();
    test.image_id = image_id('a');
    put(&jobs, &test).await.unwrap();
    let made = docker.bodies("/containers/create");
    assert_eq!(
        made[1],
        json!({
            "Image": image_id('0'), "Entrypoint": ["/usr/local/bin/driftwatch"], "Cmd": ["job-test"],
            "User": "0:0", "Labels": {"driftwatch.job": ID}, "Healthcheck": {"Test": ["NONE"]},
            "HostConfig": {
                "Mounts": [{"Type": "volume", "Source": format!("driftwatch-job-{ID}-mount-0"), "Target": "/files",
                            "ReadOnly": false, "VolumeOptions": {"NoCopy": true}}],
                "NetworkMode": "none", "ReadonlyRootfs": true, "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges"], "Memory": 268_435_456, "MemorySwap": 268_435_456,
                "PidsLimit": 64, "RestartPolicy": {"Name": "no"},
                "LogConfig": {"Type": "local", "Config": {"max-size": "10m", "max-file": "3"}},
            },
        })
    );
    test.args = vec!["sh".into()];
    let refused = put(&jobs, &test).await.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::BadRequest));
}

#[tokio::test]
async fn what_a_job_asks_for_itself() {
    let (docker, jobs) = ready().await;
    let mut wanted = job();
    wanted.args.clear();
    (wanted.user, wanted.network) = (User::Image, Network::None);
    (wanted.cpus, wanted.memory_mb) = (Some(1.5), Some(512));
    wanted.workdir = Some("/in".into());
    put(&jobs, &wanted).await.unwrap();
    let made = &docker.bodies("/containers/create")[1];
    assert!(made.get("User").is_none() && made.get("Cmd").is_none());
    assert_eq!(made["WorkingDir"], "/in");
    let host = &made["HostConfig"];
    assert_eq!(host["NetworkMode"], "none");
    assert_eq!(host["NanoCpus"], 1_500_000_000);
    assert_eq!(
        (&host["Memory"], &host["MemorySwap"]),
        (&json!(512 << 20), &json!(512 << 20))
    );
}

#[tokio::test]
async fn an_image_with_a_user_that_cant_exist() {
    let (docker, jobs) = ready().await;
    let mut wanted = job();
    wanted.user = User::Image;
    put(&jobs, &wanted).await.unwrap();
    // Docker 29.10.2 with userns-remap and `USER 70000`.
    docker.with(|w| {
        w.start_fails = Some(
            "failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable \
             to start container process: error during container init: unable to setup user: chown /dev/stdout: invalid argument",
        );
    });
    let refused = call(&jobs, Method::POST, "/start").await.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::ContainerFailed));
    assert!(
        refused
            .message
            .contains("the image's user or group has an id")
    );
    assert!(!refused.message.contains("chown"), "{refused}");
}

#[tokio::test]
async fn bodies_are_never_passed_on() {
    let (docker, jobs) = ready().await;
    for (field, value) in [
        ("HostConfig", json!({"Privileged": true})),
        ("privileged", json!(true)),
        ("binds", json!(["/:/host"])),
    ] {
        let mut body = serde_json::to_value(job()).unwrap();
        body[field] = value;
        let refused = put(&jobs, &body).await.unwrap_err();
        assert!(refused.is(StatusCode::BAD_REQUEST));
        assert!(refused.message.contains(field), "{refused}");
    }
    let refused = async |change: fn(&mut Job)| {
        let mut job = job();
        change(&mut job);
        put(&jobs, &job).await.unwrap_err()
    };
    refused(|j| j.port = 22).await;
    refused(|j| j.export_path = Secret("/,addr=192.0.2.1,xxxxxxxxxxxxxxxxx".into())).await;
    refused(|j| j.image_id = "debian".into()).await;
    refused(|j| j.mounts[0].target = "/in/../..".into()).await;
    for id in [
        "short",
        "4f0123456789abcdef-keeper",
        "4F0123456789ABCDEF",
        "..%2f..%2f..%2f..%2fx",
    ] {
        let path = format!("/jobs/{id}");
        let sent = jobs
            .bytes(Method::PUT, &path, Some(&job()), Some(QUICK))
            .await;
        assert!(sent.unwrap_err().is(StatusCode::BAD_REQUEST), "{id}");
        let sent = jobs
            .bytes(Method::DELETE, &path, None::<&()>, Some(QUICK))
            .await;
        assert!(sent.unwrap_err().is(StatusCode::BAD_REQUEST), "{id}");
    }
    // A wrong body isn't quoted: it can hold a secret.
    let mut body = serde_json::to_value(job()).unwrap();
    body["env"] = json!("hunter2");
    assert!(
        !put(&jobs, &body)
            .await
            .unwrap_err()
            .message
            .contains("hunter2")
    );
    assert!(docker.with(|w| w.changes.is_empty()));
}

#[tokio::test]
async fn names_that_exist_are_refused() {
    let (docker, jobs) = ready().await;
    let volume = format!("driftwatch-job-{ID}-mount-1");
    docker.with(|w| {
        w.volumes
            .insert(volume.clone(), json!({"Name": volume, "Labels": null}))
    });
    assert!(
        put(&jobs, &job())
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );
    // Nothing was made, and what isn't a job's stays.
    call(&jobs, Method::DELETE, "").await.unwrap();
    docker.with(|w| {
        assert!(w.volumes.contains_key(&volume));
        w.volumes.clear();
    });
    put(&jobs, &job()).await.unwrap();
    assert!(
        put(&jobs, &job())
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );
}

#[test]
fn which_containers_belong_to_a_job() {
    let labels = |id: &str| HashMap::from([("driftwatch.job".to_string(), id.to_string())]);
    let job = |name: &str, labels| job_of(name, &labels).map(String::from);
    let name = format!("driftwatch-job-{ID}");
    assert_eq!(job(&name, labels(ID)).as_deref(), Some(ID));
    let keeper = format!("{name}-keeper");
    assert_eq!(job(&keeper, labels(ID)).as_deref(), Some(ID));
    // Only the name, only the label, or the label of another job.
    assert_eq!(job(&name, HashMap::new()), None);
    assert_eq!(job("web", labels(ID)), None);
    assert_eq!(job(&name, labels("another0123456789")), None);
    assert_eq!(job("driftwatch-job-x", labels("x")), None);
}

#[tokio::test]
async fn containers_of_others_are_left_alone() {
    let (docker, jobs) = ready().await;
    let name = format!("driftwatch-job-{ID}");
    for labels in [json!({}), json!({"driftwatch.job": "another0123456789"})] {
        let other = crate::jobs::fake_docker::Container {
            request: json!({"Labels": labels}),
            state: "running",
            exit_code: 0,
            started: crate::jobs::fake_docker::STARTED,
        };
        docker.with(|w| w.containers.insert(name.clone(), other));
        for (method, path) in [
            (Method::POST, "/kill"),
            (Method::POST, "/start"),
            (Method::GET, "/wait"),
            (Method::POST, "/sync"),
            (Method::DELETE, ""),
        ] {
            assert!(call(&jobs, method, path).await.is_err(), "{path}");
        }
        assert!(put(&jobs, &job()).await.is_err());
        docker.with(|w| assert_eq!(w.containers[&name].state, "running"));
    }
    assert!(docker.with(|w| w.changes.is_empty()));
}

#[tokio::test]
async fn from_start_to_removal() {
    let (docker, jobs) = ready().await;
    put(&jobs, &job()).await.unwrap();
    // Neither can be asked for before the job has run: Docker would say "ended with 0".
    assert!(
        call(&jobs, Method::GET, "/wait")
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );
    assert!(
        call(&jobs, Method::POST, "/sync")
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );
    call(&jobs, Method::POST, "/start").await.unwrap();
    assert!(
        call(&jobs, Method::POST, "/start")
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );
    assert!(
        call(&jobs, Method::POST, "/sync")
            .await
            .unwrap_err()
            .is(StatusCode::CONFLICT)
    );

    let overview: Overview = jobs.get("/jobs").await.unwrap();
    assert!(overview.ready, "{:?}", overview.problem);
    assert_eq!((overview.arch.as_str(), overview.cpus), ("amd64", 8));
    assert_eq!(overview.jobs.len(), 1);
    let container = overview.jobs[0].container.clone().unwrap();
    assert_eq!(container.state, "running");
    assert_eq!(
        (container.started_at, container.finished_at),
        (Some(1_798_761_600_000_000), None)
    );

    let waiting = jobs.clone();
    let wait = tokio::spawn(async move { call(&waiting, Method::GET, "/wait").await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!wait.is_finished());
    docker.end(&format!("driftwatch-job-{ID}"), 7);
    let ended: Container = serde_json::from_slice(&wait.await.unwrap().unwrap()).unwrap();
    assert_eq!(ended.exit_code, 7);

    for _ in 0..2 {
        // Asking again, as after an agent's restart, gives the same answer.
        let synced = call(&jobs, Method::POST, "/sync").await.unwrap();
        let synced: Synced = serde_json::from_slice(&synced).unwrap();
        assert_eq!(
            synced,
            Synced {
                confirmed: true,
                message: None
            }
        );
    }
    for _ in 0..2 {
        call(&jobs, Method::DELETE, "").await.unwrap();
        docker.with(|w| {
            assert_eq!(w.containers.keys().collect::<Vec<_>>(), [OWN_ID]);
            assert!(w.volumes.is_empty());
        });
    }
    // With the volumes that an image asks for.
    let removed = docker.with(|w| {
        w.changes
            .iter()
            .filter(|c| c.0 == Method::DELETE)
            .map(|c| c.1.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        removed[0],
        format!("/containers/driftwatch-job-{ID}?force=1&v=1")
    );
}

#[tokio::test]
async fn lost_writes_are_not_confirmed() {
    for (code, says) in [
        (3, "mount 1: Input/output error"),
        (137, "ready"),
        (4, "ready"),
    ] {
        let (docker, jobs) = ready().await;
        put(&jobs, &job()).await.unwrap();
        call(&jobs, Method::POST, "/start").await.unwrap();
        docker.end(&format!("driftwatch-job-{ID}"), 0);
        docker.with(|w| (w.keeper_ends, w.keeper_says) = (Some(code), says));
        let synced = call(&jobs, Method::POST, "/sync").await.unwrap();
        let synced: Synced = serde_json::from_slice(&synced).unwrap();
        assert!(!synced.confirmed);
        let message = synced.message.unwrap();
        assert!(
            message == says || message.contains(&code.to_string()),
            "{message}"
        );
    }
}

#[tokio::test]
async fn a_mount_that_fails_says_so() {
    let (docker, jobs) = ready().await;
    docker.with(|w| w.keeper_says = "mount 0: Input/output error");
    let refused = put(&jobs, &job()).await.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::MountFailed));
    assert!(refused.message.contains("mount 0"), "{refused}");
    // The port may still be live, so nothing is removed yet.
    docker.with(|w| assert_eq!(w.volumes.len(), 3));
    call(&jobs, Method::DELETE, "").await.unwrap();
    docker.with(|w| assert!(w.volumes.is_empty()));
}

#[tokio::test]
async fn a_container_that_does_not_start_says_so() {
    let (docker, jobs) = ready().await;
    put(&jobs, &job()).await.unwrap();
    docker.with(|w| w.start_fails = Some(NO_PROGRAM));
    let refused = call(&jobs, Method::POST, "/start").await.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::ContainerFailed));
    assert!(refused.message.contains("not found"));
    // Nor does one whose keeper has died.
    docker.with(|w| w.start_fails = None);
    docker.end(&format!("driftwatch-job-{ID}-keeper"), 137);
    let refused = call(&jobs, Method::POST, "/start").await.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::MountFailed));
}

async fn pull(jobs: &Client, image: &str) -> Result<Pulled, Refused> {
    pull_as(jobs, image, None).await
}

async fn pull_as(jobs: &Client, image: &str, login: Option<Login>) -> Result<Pulled, Refused> {
    let body = Pull {
        image: image.into(),
        login,
    };
    jobs.json(Method::POST, "/images/pull", Some(&body), Some(QUICK))
        .await
}

#[tokio::test]
async fn pulls() {
    let docker = FakeDocker::start();
    let jobs = serve(&docker);
    let pulls = || docker.with(|w| w.changes.iter().map(|c| c.1.clone()).collect::<Vec<_>>());
    let pulled = pull(&jobs, "ghcr.io/a/b").await.unwrap();
    assert_eq!(
        pulled,
        Pulled {
            image_id: image_id('a'),
            note: None
        }
    );
    // Without a tag, Docker would pull all of them.
    assert_eq!(
        pulls(),
        ["/images/create?fromImage=ghcr.io%2Fa%2Fb%3Alatest"]
    );

    // A tag is always pulled. If that fails, the image that is there will do.
    docker.with(|w| w.pull = Err("pull access denied"));
    let pulled = pull(&jobs, "ghcr.io/a/b").await.unwrap();
    assert!(pulled.note.unwrap().contains("access denied"));
    assert_eq!(pulls().len(), 2);
    let refused = pull(&jobs, "ghcr.io/a/c").await.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::ImageNotFound));

    // A digest that is there isn't.
    let pinned = format!("ghcr.io/a/b@{}", image_id('b'));
    docker.with(|w| w.images.insert(pinned.clone(), "amd64"));
    assert_eq!(pull(&jobs, &pinned).await.unwrap().note, None);
    assert_eq!(pulls().len(), 3);

    for bad in ["a&fromSrc=x", "../../info", &image_id('a'), ""] {
        let refused = pull(&jobs, bad).await.unwrap_err();
        assert_eq!(refused.reason, Some(Reason::BadRequest), "{bad}");
    }
    assert_eq!(pulls().len(), 3);
}

#[tokio::test]
async fn pulls_with_a_login() {
    let docker = FakeDocker::start();
    let jobs = serve(&docker);
    docker.with(|w| w.private = true);
    let login = |scope| Some(registry::tests::login(scope));
    let refused = pull(&jobs, "ghcr.io/a/b").await.unwrap_err();
    assert!(refused.message.contains("denied"), "Docker's own words");
    let pulled = pull_as(&jobs, "ghcr.io/a/b", login("ghcr.io/a")).await;
    assert_eq!(pulled.unwrap().note, None);
    docker.with(|w| {
        assert_eq!(w.logins[0], None);
        assert_eq!(
            registry::tests::read(w.logins[1].as_deref().unwrap()),
            json!({"username": "made-up-user", "password": "made-up-password", "serveraddress": "ghcr.io"})
        );
    });

    // It never gets to Docker with an image that it isn't for.
    for image in ["ghcr.io/ab/c", "a/b", "example.com/a/b"] {
        let refused = pull_as(&jobs, image, login("ghcr.io/a")).await.unwrap_err();
        assert_eq!(refused.reason, Some(Reason::BadRequest), "{image}");
    }
    assert_eq!(docker.with(|w| w.logins.len()), 2);

    // A wrong one, which Docker quotes here.
    let mut wrong = registry::tests::login("ghcr.io/a");
    wrong.password = Secret("hunter2".into());
    let refused = pull_as(&jobs, "ghcr.io/a/c", Some(wrong.clone())).await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::ImageNotFound));
    assert!(refused.message.contains("didn't take the login"));
    // The image that is there still does.
    let note = pull_as(&jobs, "ghcr.io/a/b", Some(wrong)).await.unwrap();
    let note = note.note.unwrap();
    assert!(note.starts_with("using the image that is already here: the registry"));
    docker.with(|w| w.private = false);
    for (docker_says, reason, we_say) in [
        (
            "no matching manifest for linux/amd64 hunter2",
            Reason::ImageArchitecture,
            "architecture",
        ),
        (
            "unauthorized: hunter2",
            Reason::ImageNotFound,
            "didn't take the login",
        ),
        (
            "dial tcp: hunter2",
            Reason::ImageNotFound,
            "Docker's own log",
        ),
    ] {
        docker.with(|w| w.pull = Err(docker_says));
        let refused = pull_as(&jobs, "ghcr.io/a/c", login("ghcr.io/a")).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.reason, Some(reason));
        assert!(refused.message.contains(we_say), "{refused}");
        assert!(!refused.message.contains("hunter2"), "{refused}");
    }
}

#[tokio::test]
async fn images_for_another_architecture_are_refused() {
    let docker = FakeDocker::start();
    let jobs = serve(&docker);
    docker.with(|w| w.pull = Ok("arm64"));
    let refused = pull(&jobs, "a:1").await.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::ImageArchitecture));
    assert_eq!(
        refused.message,
        "a:1 is for linux/arm64, and this machine is linux/amd64"
    );
    // Also by who skips the pull.
    let refused = put(&jobs, &job()).await.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::ImageArchitecture));
    docker.with(|w| {
        w.pull = Err("no matching manifest for linux/amd64 in the manifest list entries")
    });
    let refused = pull(&jobs, "b:1").await.unwrap_err();
    assert_eq!(refused.reason, Some(Reason::ImageArchitecture));
}

#[tokio::test]
async fn a_machine_that_is_not_set_up_says_why() {
    let (docker, jobs) = ready().await;
    for (change, why) in [
        (
            (|w| w.network = false) as fn(&mut crate::jobs::fake_docker::World),
            "driftwatch-jobs",
        ),
        (|w| w.rootless = true, "rootless"),
        (|w| drop(w.containers.remove(OWN_ID)), "its own container"),
    ] {
        docker.with(change);
        let overview: Overview = jobs.get("/jobs").await.unwrap();
        assert!(!overview.ready && overview.problem.unwrap().contains(why));
        assert!(put(&jobs, &job()).await.is_err());
        docker.with(|w| (w.network, w.rootless) = (true, false));
    }
    assert!(docker.with(|w| w.changes.is_empty()));
}

#[tokio::test]
async fn it_ends_only_when_dockers_socket_stays_dead() {
    let docker = FakeDocker::start();
    let socket = docker.dir.0.join("replaced.sock");
    let (every, limit) = (Duration::from_millis(5), Duration::from_millis(200));
    let listener = UnixListener::bind(&socket).unwrap();
    let watch = tokio::spawn({
        let socket = socket.clone();
        async move { cut_off(&socket, every, limit).await }
    });

    // As long as somebody listens, and through an outage that is shorter than the limit.
    tokio::time::sleep(2 * limit).await;
    drop(listener);
    tokio::time::sleep(limit / 4).await;
    std::fs::remove_file(&socket).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::time::sleep(2 * limit).await;
    assert!(!watch.is_finished());

    // The file is still there, but nobody listens, like the old socket in a container's mount.
    drop(listener);
    assert!(socket.exists());
    tokio::time::timeout(Duration::from_secs(10), watch)
        .await
        .expect("it has to end")
        .unwrap();
}

#[test]
fn a_mount_that_fails_is_not_quoted() {
    // As Docker 29.10.2 says it.
    let said = "error while mounting volume '/var/lib/docker/volumes/v/_data': failed to mount local volume: mount \
                :/hunter2/0:/var/lib/docker/volumes/v/_data, flags: 0x6, data: addr=172.30.0.10,port=20492: connection refused";
    assert_eq!(
        brief(said),
        "Docker couldn't mount the files: connection refused"
    );
    let other = "exec: \"process\": executable file not found in $PATH";
    assert_eq!(brief(other), other);
}
