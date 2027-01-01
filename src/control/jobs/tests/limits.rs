//! How much a job may use: what is refused, and what one that doesn't ask gets. The fake Docker has 8 CPUs and 10 GB.

use super::*;

/// 80% of the worker's memory, as the control server counts it and as `docker-jobs` tells Docker.
const USUAL_MEMORY: (u64, u64) = (7628, 8_000_000_000);
const DAY: u64 = 86_400;

fn with(fields: &Value) -> Value {
    let mut submit = by_hand();
    let fields = fields.as_object().unwrap().clone();
    submit.as_object_mut().unwrap().extend(fields);
    submit
}

impl Rig {
    pub(super) async fn save(&self, body: Value) -> u16 {
        self.there(async |app| {
            let body = Json(serde_json::from_value(body).unwrap());
            let saved = settings::save(Extract(app), Path(MACHINE.into()), body).await;
            saved.into_response().status().as_u16()
        })
        .await
    }

    /// Limits of the machine, and a new key with these.
    async fn limit(&mut self, machine: &Value, key: &Value) -> i64 {
        assert_eq!(self.save(json!({ "limits": machine })).await, 200);
        let permissions = json!({"machines": null, "limits": key});
        let (id, key) = self
            .key_with(serde_json::from_value(permissions).unwrap())
            .await;
        self.key = key;
        id
    }

    pub(super) async fn change_key(&self, id: i64, permissions: Value) -> u16 {
        let body = json!({"name": "tests", "permissions": permissions});
        let body = Json(serde_json::from_value(body).unwrap());
        let changed = keys::update(Extract(self.app().clone()), Path(id), body).await;
        changed.into_response().status().as_u16()
    }

    /// Why a job is refused, or nothing. One that is accepted is cancelled.
    pub(super) async fn refusal(&self, fields: &Value) -> Option<String> {
        let mut it = ByHand::attach(self, None, with(fields)).await;
        let mut first = it.next().await.unwrap();
        if first["type"] == "accepted" {
            it.say(json!({"type": "cancel"})).await;
            it.hear("exit").await.unwrap();
            return None;
        }
        assert_eq!(
            (&first["type"], &first["reason"]),
            (&json!("exit"), &json!("notAllowed"))
        );
        Some(first["message"].take().as_str().unwrap().into())
    }

    pub(super) async fn submit_by_hand(&self, fields: &Value) -> (ByHand, String) {
        let mut it = ByHand::attach(self, None, with(fields)).await;
        let accepted = it.hear("accepted").await.unwrap();
        let id = accepted["job"].as_str().unwrap().to_string();
        (it, id)
    }

    /// The CPUs (in billionths) and bytes that Docker was told.
    fn told_docker(&self, job: &str) -> (u64, u64) {
        self.docker.with(|w| {
            let host = &w.containers[&container(job)].request["HostConfig"];
            let of = |k: &str| host[k].as_u64().unwrap();
            assert_eq!(of("Memory"), of("MemorySwap"));
            (of("NanoCpus"), of("Memory"))
        })
    }

    /// Starts a job, and returns what the web UI says it got, and what Docker was told.
    async fn run(&self, fields: &Value) -> (Value, (u64, u64)) {
        let (mut it, id) = self.submit_by_hand(fields).await;
        it.hear("sendEnv").await.unwrap();
        it.say(json!({"type": "env", "variables": {}})).await;
        self.until(&id, State::Running).await;
        let (job, docker) = (self.one(&id).await, self.told_docker(&id));
        it.say(json!({"type": "cancel"})).await;
        it.hear("exit").await.unwrap();
        // It stays known after the end.
        assert_eq!(shown(&self.one(&id).await), shown(&job));
        (shown(&job), docker)
    }
}

fn shown(job: &Value) -> Value {
    json!([job["cpus"], job["memoryMb"], job["timeout"]])
}

#[tokio::test]
async fn more_than_a_limit_is_refused() {
    let mut rig = Rig::new().await;
    let none = json!({});
    for (field, low, high, below, above) in [
        ("cpus", json!(1.5), json!(4), json!(1), json!(1.51)),
        ("memoryMb", json!(512), json!(1024), json!(6), json!(513)),
        ("timeout", json!(60), json!(3600), json!(1), json!(61)),
    ] {
        let limit = |v: &Value| json!({ field: v });
        let (low_, high_) = (limit(&low), limit(&high));
        for (machine, key, whose) in [
            (&low_, &none, "machine"),
            (&none, &low_, "key"),
            (&low_, &high_, "machine"),
            (&high_, &low_, "key"),
            (&low_, &low_, "machine"),
        ] {
            rig.limit(machine, key).await;
            let what = format!("{field}, {machine} and {key}");
            assert_eq!(rig.refusal(&none).await, None, "{what}: asks for nothing");
            for good in [&below, &low] {
                assert_eq!(rig.refusal(&limit(good)).await, None, "{what}: {good}");
            }
            for bad in [&above, &high] {
                let why = rig.refusal(&limit(bad)).await.expect(&what);
                let says = format!("the {whose} allows at most {low}");
                assert!(why.contains(&says), "{what}: {why}");
                assert!(why.contains(&format!("asks for {bad} ")), "{what}: {why}");
            }
        }
    }
    // Nothing of those that were refused is listed.
    let list = rig.list(None, 200).await;
    let mut all = list["ended"].as_array().unwrap().iter();
    assert!(all.all(|j| j["outcome"]["state"] == "cancelled"));
}

#[tokio::test]
async fn a_job_that_asks_for_nothing_gets_the_lower_one() {
    let mut rig = Rig::new().await;
    let none = json!({});
    let usual = json!([8.0, USUAL_MEMORY.0, DAY]);
    let all = (8_000_000_000, USUAL_MEMORY.1);
    assert_eq!(rig.run(&none).await, (usual.clone(), all));

    let low = json!({"cpus": 1.5, "memoryMb": 512, "timeout": 60});
    let high = json!({"cpus": 4, "memoryMb": 1024, "timeout": 3600});
    let limited = (json!([1.5, 512, 60]), (1_500_000_000, 512 << 20));
    for (machine, key) in [(&low, &none), (&none, &low), (&low, &high), (&high, &low)] {
        rig.limit(machine, key).await;
        assert_eq!(rig.run(&none).await, limited, "{machine} and {key}");
    }
    // Each one by itself, from both sides.
    rig.limit(&json!({"cpus": 2}), &json!({"timeout": 60}))
        .await;
    let (got, docker) = rig.run(&none).await;
    assert_eq!(got, json!([2.0, USUAL_MEMORY.0, 60]));
    assert_eq!(docker, (2_000_000_000, USUAL_MEMORY.1));
    // What was asked for stays as it is, below a limit and at it.
    rig.limit(&high, &high).await;
    let asks = json!({"cpus": 0.5, "memoryMb": 1024, "timeout": 7200 / 2});
    let (got, docker) = rig.run(&asks).await;
    assert_eq!(got, json!([0.5, 1024, 3600]));
    assert_eq!(docker, (500_000_000, 1 << 30));
}

/// It isn't what somebody asked for, and Docker would refuse the CPUs.
#[tokio::test]
async fn a_limit_above_what_the_machine_has() {
    let mut rig = Rig::new().await;
    let usual = json!([8.0, USUAL_MEMORY.0, DAY]);
    let all = (8_000_000_000, USUAL_MEMORY.1);
    for (cpus, memory) in [(8, USUAL_MEMORY.0), (9, 9000), (512, 1 << 30)] {
        let limits = json!({"cpus": cpus, "memoryMb": memory, "timeout": 10 * DAY});
        rig.limit(&limits, &limits).await;
        assert_eq!(rig.run(&json!({})).await, (usual.clone(), all), "{limits}");
    }
    // But a run time above the usual one can be asked for.
    assert_eq!(rig.run(&json!({"timeout": 2 * DAY})).await.0[2], 2 * DAY);
}

#[tokio::test]
async fn limits_that_change_while_a_job_waits() {
    let mut rig = Rig::new().await;
    let first = rig.submit().await;
    let first_id = first.id().to_string();
    rig.until(&first_id, State::Running).await;
    let key = rig.limit(&json!({"cpus": 4}), &json!({})).await;
    let (mut asks, asks_id) = rig.submit_by_hand(&json!({"cpus": 4})).await;
    let (mut silent, silent_id) = rig.submit_by_hand(&json!({})).await;
    assert_eq!(shown(&rig.one(&asks_id).await), json!([4.0, null, null]));
    assert_eq!(
        shown(&rig.one(&silent_id).await),
        json!([null, null, null]),
        "nobody knows yet"
    );
    assert_eq!(rig.save(json!({"limits": {"cpus": 2}})).await, 200);
    let limits = json!({"machines": null, "limits": {"memoryMb": 512}});
    assert_eq!(rig.change_key(key, limits).await, 200);

    rig.docker.end(&container(&first_id), 0);
    assert!(finish(first).await.1.success());
    for (it, id, cpus) in [(&mut asks, &asks_id, 4), (&mut silent, &silent_id, 2)] {
        it.hear("sendEnv").await.unwrap();
        it.say(json!({"type": "env", "variables": {}})).await;
        rig.until(id, State::Running).await;
        let told = (cpus * 1_000_000_000, 512 << 20);
        assert_eq!(rig.told_docker(id), told, "{id}");
        it.say(json!({"type": "cancel"})).await;
        it.hear("exit").await.unwrap();
    }
}

/// The agent is told the run time again, and it must be the one that the job started with.
async fn restart_with_a_limit(both: bool) {
    let mut rig = Rig::new().await;
    rig.limit(&json!({"timeout": 3}), &json!({})).await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    // The arguments are removed from the same place where that is stored.
    eventually("the arguments are still stored", async || {
        rig.row(&id).spec.args.is_empty()
    })
    .await;
    assert_eq!(rig.save(json!({"limits": {}})).await, 200);
    if both {
        rig.kill_agent().await;
    }
    rig.restart_control().await;
    if both {
        rig.start_agent().await;
    }
    let (_, exit) = finish(job).await;
    assert_eq!(exit.reason, Some(Reason::Timeout));
    assert_eq!(rig.one(&id).await["timeout"], 3);
    assert!(rig.is_clean());
}

#[tokio::test]
async fn a_restart_keeps_the_run_time() {
    restart_with_a_limit(false).await;
}

#[tokio::test]
async fn a_restart_of_both_keeps_the_run_time() {
    restart_with_a_limit(true).await;
}

#[tokio::test]
async fn how_many_open_jobs_a_key_may_have() {
    let mut rig = Rig::new().await;
    let other = rig.key.clone();
    let permissions = json!({"machines": null, "maxOpen": 2});
    let (id, key) = rig
        .key_with(serde_json::from_value(permissions).unwrap())
        .await;
    rig.key = key;
    let (mut first, _) = rig.submit_by_hand(&json!({})).await;
    let (_second, _) = rig.submit_by_hand(&json!({})).await;
    let why = rig.refusal(&json!({})).await.unwrap();
    assert!(why.contains("has 2 jobs") && why.contains("may have 2"));
    // Each key has its own, and one that is over makes room.
    let own = std::mem::replace(&mut rig.key, other);
    assert_eq!(rig.refusal(&json!({})).await, None);
    rig.key = own;
    first.say(json!({"type": "cancel"})).await;
    first.hear("exit").await.unwrap();
    let (_third, _) = rig.submit_by_hand(&json!({})).await;
    assert!(rig.refusal(&json!({})).await.is_some());

    // A lower number ends nothing, and a higher one counts at once.
    for (most, refused) in [(1, true), (3, false)] {
        let permissions = json!({"machines": null, "maxOpen": most});
        assert_eq!(rig.change_key(id, permissions).await, 200);
        assert_eq!(rig.refusal(&json!({})).await.is_some(), refused, "{most}");
    }
}

#[tokio::test]
async fn twenty_open_jobs_by_default() {
    let rig = Rig::new().await;
    let tries = (0..30).map(|_| ByHand::attach(&rig, None, by_hand()));
    let mut tries = futures_util::future::join_all(tries).await;
    let mut accepted = 0;
    for it in &mut tries {
        accepted += usize::from(it.next().await.unwrap()["type"] == "accepted");
    }
    assert_eq!(accepted, 20);
}

/// What is in the database since before limits, and what an older version can read again.
#[tokio::test]
async fn keys_and_machines_from_before_limits() {
    let mut rig = Rig::new().await;
    let (id, key) = rig.new_key(None).await;
    rig.key = key;
    let app = rig.app().clone();
    let db = &app.db;
    let stored = || db.job_key(id).unwrap().unwrap().permissions;
    assert_eq!(stored(), r#"{"machines":null}"#, "without any limit");
    let set = |p: &str| assert!(db.update_job_key(id, "old", p).unwrap());
    set(r#"{"machines":["worker"]}"#);
    let settings: super::super::MachineSettings =
        serde_json::from_str(r#"{"accepts":true}"#).unwrap();
    rig.app().db.set_job_machine(MACHINE, &settings).unwrap();
    assert_eq!(
        serde_json::to_string(&settings).unwrap(),
        r#"{"accepts":true}"#
    );
    let usual = json!([8.0, USUAL_MEMORY.0, DAY]);
    assert_eq!(rig.run(&json!({})).await.0, usual);
    let asks = json!({"cpus": 3, "memoryMb": 9000, "timeout": 9 * DAY});
    assert_eq!(rig.run(&asks).await.0, json!([3.0, 9000, 9 * DAY]));

    // Of a later version: allows nothing, and doesn't run what waits without the limits that it can't read.
    let (mut it, _) = rig.submit_by_hand(&json!({})).await;
    it.hear("sendEnv").await.unwrap();
    set(r#"{"machines":["worker"],"limits":{"gpus":1}}"#);
    assert!(rig.refusal(&json!({})).await.is_some());
    it.say(json!({"type": "env", "variables": {}})).await;
    assert_eq!(it.hear("exit").await.unwrap()["reason"], "keyRevoked");
}

#[tokio::test]
async fn settings_of_limits() {
    let rig = Rig::new().await;
    let show = async || {
        let shown = settings::show(Extract(rig.app().clone()), Path(MACHINE.into())).await;
        let shown = body(shown.ok().unwrap()).await;
        (shown["accepts"].clone(), shown["limits"].clone())
    };
    assert_eq!(show().await, (json!(true), json!({})));
    let limits = json!({"cpus": 1.5, "memoryMb": 512, "timeout": 60});
    assert_eq!(rig.save(json!({ "limits": limits })).await, 200);
    assert_eq!(show().await, (json!(true), limits.clone()));
    // The switch keeps them, and they keep the switch.
    for accepts in [false, true, false] {
        assert_eq!(rig.save(json!({ "accepts": accepts })).await, 200);
        assert_eq!(show().await, (json!(accepts), limits.clone()));
    }
    for bad in [
        json!({"cpus": 0}),
        json!({"cpus": -1}),
        json!({"cpus": 1e300}),
        json!({"memoryMb": 5}),
        json!({"memoryMb": u64::MAX}),
        json!({"timeout": 0}),
        json!({"timeout": u64::MAX}),
    ] {
        assert_eq!(rig.save(json!({ "limits": bad })).await, 400, "{bad}");
        let key = json!({"machines": null, "limits": bad});
        assert_eq!(rig.change_key(1, key).await, 400, "{bad}");
    }
    for bad in [0, 201] {
        let key = json!({"machines": null, "maxOpen": bad});
        assert_eq!(rig.change_key(1, key).await, 400, "{bad}");
    }
    assert_eq!(show().await, (json!(false), limits));
    assert_eq!(rig.save(json!({"limits": {"cpus": null}})).await, 200);
    assert_eq!(show().await, (json!(false), json!({})));
}
