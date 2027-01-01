//! A Docker for tests, on a Unix socket. It answers as Docker 29.10.2 does where `docker-jobs` depends on it: a volume
//! that exists is returned as if it were new, pulls fail inside a 200, and waiting for a container that was never started
//! ends at once.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use futures_util::{Stream, StreamExt};
use http_body_util::BodyExt;
use serde_json::{Value, json};

pub const OWN_ID: &str = "0123456789ab";

pub struct Container {
    pub request: Value,
    pub state: &'static str,
    pub exit_code: i64,
    /// Unix seconds. The times of its log lines follow it.
    pub started: i64,
}

/// When its containers start, unless `World::real_time` is set: 2027-01-01.
/// How Docker says that a program isn't in the image.
pub const NO_PROGRAM: &str = "exec: \"process\": not found";

pub const STARTED: i64 = 1_798_761_600;

pub struct World {
    /// Containers start when they do, for tests in which a job's run time counts.
    pub real_time: bool,
    /// Method, path with query, and body of every request that changes something.
    pub changes: Vec<(Method, String, Value)>,
    pub containers: BTreeMap<String, Container>,
    /// By name, as `/volumes/create` got them.
    pub volumes: BTreeMap<String, Value>,
    /// By reference and id: the architecture.
    pub images: BTreeMap<String, &'static str>,
    /// What a pull makes available, or how it fails.
    pub pull: Result<&'static str, &'static str>,
    pub network: bool,
    pub rootless: bool,
    /// What the keeper prints at its start. Without "ready" it ends after it.
    pub keeper_says: &'static str,
    /// How the keeper ends when it is asked to sync. `None`: it doesn't.
    pub keeper_ends: Option<i64>,
    /// The job's own log: milliseconds after its start, and the line.
    pub log: Vec<(u32, &'static str)>,
    /// The header with the login of each pull.
    pub logins: Vec<Option<String>>,
    /// A pull without the login of `registry::tests::login` fails. As bad as it gets, Docker's answer then quotes the login.
    pub private: bool,
    /// Nothing is pulled while this is set.
    pub pull_waits: bool,
    /// Starting the job's container fails, with this message.
    pub start_fails: Option<&'static str>,
    /// The container of each request for a log.
    pub logs_read: Vec<String>,
    /// Docker can't read the log of a job's own container.
    pub log_fails: bool,
    /// The kernel waits for an answer to the keeper's mount. Until then, Docker says nothing about that container. Ends with an
    /// error, as when the port goes dead.
    pub mount_hangs: bool,
    /// The mount that hung got its answer: once `mount_hangs` is over, it ends well.
    pub mounted: bool,
    mounting: bool,
    /// `docker-jobs` is from before tests of a machine.
    pub before_tests: bool,
    /// And from before logins for registries.
    pub before_logins: bool,
}

#[derive(Clone)]
pub struct FakeDocker {
    world: Arc<Mutex<World>>,
    pub dir: Arc<Dir>,
}

pub struct Dir(pub PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn image_id(c: char) -> String {
    format!("sha256:{}", c.to_string().repeat(64))
}

impl FakeDocker {
    pub fn start() -> Self {
        let dir = std::env::temp_dir().join(format!("dwjobs-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let own = Container {
            request: json!({"Image": image_id('0'), "Labels": {}}),
            state: "running",
            exit_code: 0,
            started: STARTED,
        };
        let world = World {
            real_time: false,
            changes: vec![],
            containers: [(OWN_ID.to_string(), own)].into(),
            volumes: BTreeMap::new(),
            images: BTreeMap::new(),
            pull: Ok("amd64"),
            network: true,
            rootless: false,
            keeper_says: "ready",
            keeper_ends: Some(0),
            log: vec![],
            logins: vec![],
            private: false,
            pull_waits: false,
            start_fails: None,
            logs_read: vec![],
            log_fails: false,
            mount_hangs: false,
            mounted: false,
            mounting: false,
            before_tests: false,
            before_logins: false,
        };
        let fake = Self {
            world: Arc::new(Mutex::new(world)),
            dir: Arc::new(Dir(dir)),
        };
        let listener = tokio::net::UnixListener::bind(fake.socket()).unwrap();
        let router = Router::new()
            .fallback(answer)
            .with_state(Arc::clone(&fake.world));
        tokio::spawn(async move { axum::serve(listener, router).await });
        fake
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.0.join("docker.sock")
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut World) -> T) -> T {
        f(&mut self.world.lock().unwrap())
    }

    /// One that runs and that somebody else started.
    pub fn add(&self, name: &str, labels: Value) {
        let other = Container {
            request: json!({"Image": "ghcr.io/example/app:1", "Labels": labels}),
            state: "running",
            exit_code: 0,
            started: STARTED,
        };
        self.with(|w| w.containers.insert(name.into(), other));
    }

    pub fn end(&self, container: &str, exit_code: i64) {
        self.with(|w| {
            let c = w.containers.get_mut(container).unwrap();
            (c.state, c.exit_code) = ("exited", exit_code);
        });
    }

    /// The bodies of requests to one path, without its query.
    pub fn bodies(&self, path: &str) -> Vec<Value> {
        self.with(|w| {
            w.changes
                .iter()
                .filter(|(_, p, _)| p.split('?').next() == Some(path))
                .map(|(_, _, b)| b.clone())
                .collect()
        })
    }
}

fn no(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"message": message}))).into_response()
}

fn frame(line: &str) -> Bytes {
    let mut out = vec![1, 0, 0, 0];
    out.extend(u32::try_from(line.len() + 1).unwrap().to_be_bytes());
    out.extend(line.as_bytes());
    out.push(b'\n');
    out.into()
}

/// With the times that `timestamps=1` asks for, also those before `since`, which isn't exact in Docker either. `tail`: only so
/// many of the lines so far.
fn job_log(
    world: Arc<Mutex<World>>,
    name: String,
    follow: bool,
    tail: Option<usize>,
) -> impl Stream<Item = Result<Bytes, std::convert::Infallible>> {
    async_stream::stream! {
        let so_far = world.lock().unwrap().log.len();
        let mut sent = tail.map_or(0, |tail| so_far.saturating_sub(tail));
        loop {
            let (new, runs, started) = {
                let w = world.lock().unwrap();
                let its = w.containers.get(&name);
                let runs = its.is_some_and(|c| c.state == "running");
                let started = its.map_or(STARTED, |c| c.started);
                (w.log[sent.min(w.log.len())..].to_vec(), runs, started)
            };
            sent += new.len();
            for (ms, text) in new {
                let (s, ms) = (ms / 1000, ms % 1000);
                let at = rfc3339(started + i64::from(s)).replace('Z', "");
                yield Ok(frame(&format!("{at}.{ms:03}000000Z {text}")));
            }
            if !follow || !runs {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn is_right(login: Option<&str>) -> bool {
    let right = super::registry::tests::login("");
    login.is_some_and(|l| {
        let l = super::registry::tests::read(l);
        l["username"] == right.username.0 && l["password"] == right.password.0
    })
}

fn rfc3339(seconds: i64) -> String {
    let time = time::OffsetDateTime::from_unix_timestamp(seconds).unwrap();
    let format = &time::format_description::well_known::Rfc3339;
    time.format(format).unwrap()
}

fn inspect(c: &Container) -> Value {
    let started = if c.state == "created" {
        "0001-01-01T00:00:00Z".into()
    } else {
        rfc3339(c.started)
    };
    json!({
        "Image": c.request["Image"],
        "Config": {"Labels": c.request["Labels"], "Env": ["SECRET=hunter2"]},
        "State": {"Status": c.state, "ExitCode": c.exit_code, "OOMKilled": false,
                  "StartedAt": started, "FinishedAt": "0001-01-01T00:00:00Z"},
    })
}

async fn answer(State(world): State<Arc<Mutex<World>>>, request: Request) -> Response {
    let (head, body) = request.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let path = head.uri.path().to_string();
    let query: BTreeMap<String, String> =
        url::form_urlencoded::parse(head.uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();

    if head.method == Method::POST && parts.len() == 3 && parts[2] == "wait" {
        loop {
            match world.lock().unwrap().containers.get(parts[1]) {
                Some(c) if c.state == "running" => {}
                Some(c) => return Json(json!({"StatusCode": c.exit_code})).into_response(),
                None => return no(StatusCode::NOT_FOUND, "No such container"),
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    if head.method != Method::GET {
        let whole = head.uri.path_and_query().unwrap().to_string();
        let change = (head.method.clone(), whole, body.clone());
        world.lock().unwrap().changes.push(change);
    }
    let starts = {
        let mut w = world.lock().unwrap();
        let starts = w.mount_hangs && path.ends_with("-keeper/start");
        w.mounting |= starts;
        starts
    };
    let waits = |w: &World| w.mounting && w.mount_hangs;
    while (starts || path.ends_with("-keeper/json")) && waits(&world.lock().unwrap()) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    if starts && !world.lock().unwrap().mounted {
        let why = "failed to mount local volume: mount :/hunter2/0:/var/lib/x, flags: 0x6, data: addr=1: input/output error";
        return no(StatusCode::INTERNAL_SERVER_ERROR, why);
    }
    while path == "/images/create" && world.lock().unwrap().pull_waits {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let mut w = world.lock().unwrap();
    if path == "/images/create" {
        let login = head.headers.get(super::registry::HEADER);
        w.logins
            .push(login.map(|l| l.to_str().unwrap().to_string()));
    }
    let gone = || no(StatusCode::NOT_FOUND, "No such thing");
    match (head.method.as_str(), &parts[..]) {
        ("GET", ["info"]) => {
            let security = if w.rootless {
                "name=rootless"
            } else {
                "name=userns"
            };
            Json(json!({"MemTotal": 10_000_000_000u64, "NCPU": 8, "SecurityOptions": [security]}))
                .into_response()
        }
        ("GET", ["version"]) => Json(json!({"Arch": "amd64"})).into_response(),
        ("GET", ["networks", "driftwatch-jobs"]) if w.network => Json(json!({
            "Driver": "bridge", "Options": {"com.docker.network.bridge.enable_icc": "false"},
        }))
        .into_response(),
        ("GET", ["containers", "json"]) => {
            let list: Vec<Value> = w
                .containers
                .iter()
                // `docker-jobs` asks for its label only, and the agent for everything.
                .filter(|(_, c)| {
                    !query.contains_key("filters")
                        || c.request["Labels"]["driftwatch.job"].is_string()
                })
                .filter(|(_, c)| query.contains_key("all") || c.state == "running")
                .map(|(name, c)| {
                    // The name does as an id here.
                    json!({"Id": name, "Names": [format!("/{name}")], "Image": c.request["Image"],
                           "Labels": c.request["Labels"], "State": c.state, "Status": c.state,
                           "Created": 1_798_761_600, "SizeRw": 10, "SizeRootFs": 30})
                })
                .collect();
            Json(list).into_response()
        }
        ("GET", ["containers", name, "json"]) => match w.containers.get(*name) {
            Some(c) => Json(inspect(c)).into_response(),
            None => gone(),
        },
        ("GET", ["containers", name, "stats"]) if w.containers.contains_key(*name) => {
            Json(json!({"cpu_stats": {"cpu_usage": {"total_usage": 1_000}}})).into_response()
        }
        ("GET", ["containers", name, "logs"]) => {
            w.logs_read.push(name.to_string());
            let Some(c) = w.containers.get(*name) else {
                return gone();
            };
            let runs = c.state == "running"
                && query.get("follow").is_some_and(|f| f == "1" || f == "true");
            if !name.ends_with("-keeper") {
                if w.log_fails {
                    return no(StatusCode::INTERNAL_SERVER_ERROR, "can't read the log");
                }
                drop(w);
                // `all` isn't a number.
                let tail = query.get("tail").and_then(|t| t.parse().ok());
                let log = job_log(world, name.to_string(), runs, tail);
                return Body::from_stream(log).into_response();
            }
            let said = [Ok::<_, std::convert::Infallible>(frame(w.keeper_says))];
            let said = futures_util::stream::iter(said);
            if runs {
                // It ends with the container.
                let (world, name) = (Arc::clone(&world), name.to_string());
                let ends = futures_util::stream::once(async move {
                    let runs = || {
                        let w = world.lock().unwrap();
                        w.containers
                            .get(&name)
                            .is_some_and(|c| c.state == "running")
                    };
                    while runs() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(Bytes::new())
                });
                Body::from_stream(said.chain(ends)).into_response()
            } else {
                Body::from_stream(said).into_response()
            }
        }
        ("GET", ["volumes"]) => {
            let filters: Value = serde_json::from_str(&query["filters"]).unwrap();
            let label = filters["label"][0].as_str().unwrap().to_string();
            let id = label.split_once('=').map(|(_, id)| id.to_string());
            let list: Vec<&Value> = w
                .volumes
                .values()
                .filter(|v| {
                    let its = v["Labels"]["driftwatch.job"].as_str();
                    its.is_some() && (id.is_none() || its == id.as_deref())
                })
                .collect();
            Json(json!({"Volumes": list})).into_response()
        }
        ("GET", ["volumes", name]) => match w.volumes.get(*name) {
            Some(v) => Json(v.clone()).into_response(),
            None => gone(),
        },
        ("POST", ["volumes", "create"]) => {
            let name = body["Name"].as_str().unwrap().to_string();
            let made = w.volumes.entry(name.clone()).or_insert_with(
                || json!({"Name": name, "Labels": body["Labels"], "Options": body["DriverOpts"]}),
            );
            (StatusCode::CREATED, Json(made.clone())).into_response()
        }
        ("GET", ["images", .., "json"]) => {
            let name = path
                .trim_start_matches("/images/")
                .trim_end_matches("/json");
            match w.images.get(name) {
                Some(arch) => {
                    Json(json!({"Id": image_id('a'), "Architecture": arch, "Os": "linux"}))
                        .into_response()
                }
                None => gone(),
            }
        }
        ("POST", ["images", "create"]) => match w.pull {
            _ if w.private && !is_right(w.logins.last().and_then(Option::as_deref)) => {
                let quotes = format!("denied: {:?}", w.logins.last());
                format!(
                    "{}\n",
                    json!({"errorDetail": {"message": quotes}, "error": quotes})
                )
                .into_response()
            }
            Ok(arch) => {
                w.images.insert(query["fromImage"].clone(), arch);
                w.images.insert(image_id('a'), arch);
                "{\"status\":\"Pulling\"}\n{\"status\":\"Done\"}\n".into_response()
            }
            Err(e) => format!(
                "{{\"status\":\"Pulling\"}}\n{}\n",
                json!({"errorDetail": {"message": e}, "error": e})
            )
            .into_response(),
        },
        ("POST", ["containers", "create"]) => {
            let name = query["name"].clone();
            if w.containers.contains_key(&name) {
                return no(StatusCode::CONFLICT, "name in use");
            }
            let made = Container {
                request: body,
                state: "created",
                exit_code: 0,
                started: STARTED,
            };
            w.containers.insert(name, made);
            (StatusCode::CREATED, Json(json!({"Id": "x"}))).into_response()
        }
        ("POST", ["containers", name, "start"]) => {
            let keeper = name.ends_with("-keeper");
            let real_time = w.real_time;
            let (fails, ready) = (w.start_fails, w.keeper_says == "ready");
            let Some(c) = w.containers.get_mut(*name) else {
                return gone();
            };
            if let Some(why) = fails.filter(|_| !keeper) {
                return no(StatusCode::BAD_REQUEST, why);
            }
            if keeper && !ready {
                (c.state, c.exit_code) = ("exited", 1);
            } else {
                c.state = "running";
            }
            if real_time {
                c.started = time::OffsetDateTime::now_utc().unix_timestamp();
            }
            StatusCode::NO_CONTENT.into_response()
        }
        ("POST", ["containers", name, "kill"]) => {
            let ends = match query.get("signal").map(String::as_str) {
                Some("SIGUSR1") => w.keeper_ends,
                _ => Some(137),
            };
            match w.containers.get_mut(*name) {
                None => gone(),
                Some(c) if c.state != "running" => no(StatusCode::CONFLICT, "is not running"),
                Some(c) => {
                    if let Some(code) = ends {
                        (c.state, c.exit_code) = ("exited", code);
                    }
                    StatusCode::NO_CONTENT.into_response()
                }
            }
        }
        ("DELETE", ["containers", name]) => match w.containers.remove(*name) {
            Some(_) => StatusCode::NO_CONTENT.into_response(),
            None => gone(),
        },
        ("DELETE", ["volumes", name]) => {
            let used = w.containers.values().any(|c| {
                let mounts = c.request["HostConfig"]["Mounts"].as_array();
                mounts.is_some_and(|m| m.iter().any(|m| m["Source"] == **name))
            });
            if used {
                return no(StatusCode::CONFLICT, "volume is in use");
            }
            match w.volumes.remove(*name) {
                Some(_) => StatusCode::NO_CONTENT.into_response(),
                None => gone(),
            }
        }
        _ => gone(),
    }
}
