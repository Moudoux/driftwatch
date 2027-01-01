//! Turning the machine off after the jobs that turned it on. As in `turn_on.rs`, every test counts the presses: one too many would
//! turn a real machine on again, or shut it down under somebody.
//!
//! The agent says when this machine here has started. So the time when a job turned it on is moved to right before that.

use super::turn_on::{OFF, a_while, pressed, runs_and_ends};
use super::*;
use crate::control::db::host::{LoginRow, Position};
use crate::control::power::fake_button::{FakeButton, PASSWORD};
use crate::control::power::{Action, LIMIT, Phase};

const TEN: Duration = Duration::from_secs(600);
const ALMOST: Duration = Duration::from_secs(580);

fn booted() -> i64 {
    crate::host::booted_at().unwrap()
}

/// A machine that is on, without a job. A job has turned it on.
pub(super) async fn ours() -> (Rig, FakeButton) {
    let (rig, button) = with_times(times()).await;
    rig.turned_on_by_a_job();
    rig.says_when().await;
    (rig, button)
}

async fn with_times(times: Times) -> (Rig, FakeButton) {
    let rig = Rig::with(times).await;
    let button = FakeButton::start().await;
    assert_eq!(rig.save(json!({"turnOff": true})).await, 400, "no button");
    rig.set_up_power(&button, PASSWORD).await;
    assert_eq!(
        rig.save(json!({"turnOn": true, "turnOff": true})).await,
        200
    );
    rig.poll().await;
    (rig, button)
}

impl Rig {
    fn turned_on_by_a_job(&self) {
        self.app().db.set_turned_on_at(MACHINE, booted() - 20);
        self.wake();
    }

    fn quiet_for(&self, time: Duration) {
        // A plan that was made while the start was stored comes before the time that it counts from.
        let start = Instant::now();
        while !self.app().jobs.quiet.age(MACHINE, time) {
            assert!(start.elapsed() < LONG, "it has a job");
            self.wake();
            std::thread::sleep(Duration::from_millis(5));
        }
        self.wake();
    }

    /// What the web UI says about it, if anything.
    pub(super) async fn plan(&self) -> Value {
        let app = self.app().clone();
        let all = crate::control::jobs::turn_off::list(Extract(app)).await;
        body(all.ok().unwrap()).await[0].clone()
    }

    async fn plan_is(&self, what: &str, is: impl Fn(&Value) -> bool) {
        let mut last = Value::Null;
        let start = Instant::now();
        while !is(&last) {
            assert!(start.elapsed() < LONG, "never '{what}': {last}");
            sleep(Duration::from_millis(10)).await;
            last = self.plan().await;
        }
    }

    async fn stays_on(&self, why: &str) {
        let has = |p: &Value| p["staysOn"].as_str().is_some_and(|s| s.contains(why));
        self.plan_is(why, has).await;
    }

    /// It is going to be turned off. Returns in how many seconds.
    pub(super) async fn says_when(&self) -> i64 {
        self.plan_is("a time", |p| p["at"].is_i64()).await;
        self.plan().await["at"].as_i64().unwrap() - now()
    }

    /// The collector of the worker writes this, from the agent's next start on.
    fn host_says(&mut self, events: &Value) {
        let dir = self.folder.0.join("host");
        std::fs::create_dir_all(&dir).unwrap();
        let last = events.as_array().unwrap().len();
        let state = json!({"version": 1, "log": "abc", "lastSeq": last, "events": events});
        std::fs::write(dir.join("state.json"), state.to_string()).unwrap();
        std::fs::write(dir.join("beat"), "1").unwrap();
        self.host_state = Some(dir);
    }

    async fn restart_agent(&mut self) {
        self.kill_agent().await;
        self.start_agent().await;
        self.poll().await;
        self.wake();
    }

    /// As the notifications do after the first host state.
    fn has_had_host_data(&self) {
        let position = Position {
            log: "abc".into(),
            seq: 0,
            failed_total: 0,
        };
        let db = &self.app().db;
        db.host_tx(|tx| tx.set_position(MACHINE, &position))
            .unwrap();
    }
}

fn login(seq: u64, at: i64) -> Value {
    json!({"seq": seq, "at": at, "type": "login", "user": "alice", "source": "203.0.113.7", "key": "SHA256:abc"})
}

/// From a machine that is off to one that is off again, and once more for a job that came too late.
#[tokio::test]
async fn off_again_after_the_last_job() {
    let (mut rig, button) = with_times(times()).await;
    rig.machine_goes_off().await;
    rig.phase(OFF).await;
    let (job, second) = (rig.submit().await, rig.submit().await);
    pressed(&button, 1).await;
    rig.machine_comes_on().await;
    rig.turned_on_by_a_job();
    runs_and_ends(&rig, job).await;
    runs_and_ends(&rig, second).await;
    let seconds = rig.says_when().await;
    assert!((570..=601).contains(&seconds), "{seconds}");
    assert_eq!(rig.plan().await["ours"], true);
    // The last job has ended just now, whatever else is known.
    rig.quiet_for(TEN);
    a_while().await;
    assert_eq!(button.presses().len(), 1);
    for job in rig.list(None, 9).await["ended"].as_array().unwrap() {
        let id = JobId::try_from(job["id"].as_str().unwrap().to_string()).unwrap();
        rig.app().db.age_job(&id, 590);
    }
    rig.wake();
    a_while().await;
    assert_eq!(button.presses().len(), 1);
    assert!((1..=11).contains(&rig.says_when().await));
    for job in rig.list(None, 9).await["ended"].as_array().unwrap() {
        let id = JobId::try_from(job["id"].as_str().unwrap().to_string()).unwrap();
        rig.app().db.age_job(&id, 10);
    }
    rig.wake();
    pressed(&button, 2).await;
    assert_eq!(
        rig.app().registry.phase(MACHINE).unwrap().0,
        Phase::Stopping
    );
    assert_eq!(rig.plan().await, Value::Null, "the machine's page says it");

    // Its agent still answers, but a job that started now would be lost.
    let late = rig.submit().await;
    let id = late.id().to_string();
    rig.says(&id, "is shutting down, and is turned on after that")
        .await;
    a_while().await;
    assert_eq!((rig.starts(&id), rig.row(&id).state), (0, State::Queued));
    rig.machine_goes_off().await;
    assert_eq!(rig.app().registry.phase(MACHINE).unwrap().0, Phase::Off);
    a_while().await;
    assert_eq!(button.presses().len(), 2);
    rig.phase(Some((Phase::Off, now() - 31))).await;
    pressed(&button, 3).await;
    rig.machine_comes_on().await;
    rig.turned_on_by_a_job();
    runs_and_ends(&rig, late).await;
}

/// It looks again when the time is over, not only when something happens.
#[tokio::test]
async fn by_itself() {
    let (rig, button) = with_times(Times {
        turn_off: Duration::from_secs(2),
        ..times()
    })
    .await;
    rig.turned_on_by_a_job();
    let start = Instant::now();
    pressed(&button, 1).await;
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn a_new_job_during_the_ten_minutes() {
    let (rig, button) = ours().await;
    rig.quiet_for(ALMOST);
    let soon = |p: &Value| p["at"].as_i64().is_some_and(|at| at - now() <= 21);
    rig.plan_is("in less than half a minute", soon).await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    assert_eq!(rig.plan().await, Value::Null);
    rig.docker.end(&container(&id), 0);
    finish(job).await;
    assert!(rig.says_when().await > 500, "the time didn't start over");
    assert!(button.presses().is_empty());
}

/// It waits, and its submitter may come back.
#[tokio::test]
async fn a_job_that_waits_without_its_submitter() {
    let (rig, button) = ours().await;
    rig.front.close();
    let job = by_hand();
    let spec = serde_json::from_value(job).unwrap();
    let id = JobId::try_from("a".repeat(32)).unwrap();
    rig.app()
        .db
        .insert_job(&id, (1, "tests"), MACHINE, &spec, b"r")
        .unwrap();
    rig.quiet_for(TEN);
    a_while().await;
    assert!(button.presses().is_empty());
}

/// Nothing of it has to have run.
#[tokio::test]
async fn a_job_that_never_ran() {
    let (mut rig, button) = with_times(times()).await;
    rig.machine_goes_off().await;
    rig.phase(OFF).await;
    let job = rig.submit().await;
    pressed(&button, 1).await;
    job.cancel();
    assert_eq!(finish(job).await.1.state, State::Cancelled);
    // No machine, no plan. And its time begins once it is there.
    a_while().await;
    assert_eq!(rig.plan().await, Value::Null);
    rig.machine_comes_on().await;
    rig.turned_on_by_a_job();
    assert!(rig.says_when().await > 500);
    let ended = rig.list(None, 9).await["ended"][0]["id"].clone();
    let id = JobId::try_from(ended.as_str().unwrap().to_string()).unwrap();
    rig.app().db.age_job(&id, 9999);
    rig.quiet_for(ALMOST);
    a_while().await;
    assert_eq!(button.presses().len(), 1);
    rig.quiet_for(TEN - ALMOST);
    pressed(&button, 2).await;
}

#[tokio::test]
async fn a_machine_that_somebody_else_has_started() {
    let (rig, button) = with_times(times()).await;
    rig.stays_on("no job has turned it on this time").await;
    assert_eq!(rig.plan().await["ours"], false);
    // A job did that once, but this start is another one.
    for on in [booted() - LIMIT - 1, booted() + 1] {
        rig.app().db.set_turned_on_at(MACHINE, on);
        rig.wake();
        a_while().await;
        rig.stays_on("no job has turned it on this time").await;
        rig.quiet_for(TEN);
        a_while().await;
    }
    assert!(button.presses().is_empty());
}

#[tokio::test]
async fn somebody_presses_in_the_ui_meanwhile() {
    let (rig, button) = ours().await;
    assert_eq!(rig.act(Action::Off).await, 200);
    assert_eq!(rig.app().db.turned_on_at(MACHINE).unwrap(), None);
    assert_eq!(rig.plan().await, Value::Null);
    // It didn't shut down, but that is theirs to solve.
    rig.phase(None).await;
    rig.stays_on("somebody has used its power button").await;
    pressed(&button, 1).await;

    // Without an answer too: it may have worked.
    let (rig, button) = ours().await;
    button.hang(true);
    assert_eq!(rig.act(Action::Off).await, 502);
    button.hang(false);
    rig.stays_on("somebody has used its power button").await;
    pressed(&button, 1).await;
}

/// The two share one lock, and whoever is second looks again.
#[tokio::test]
async fn somebody_presses_in_the_ui_at_the_same_time() {
    let (rig, button) = ours().await;
    rig.quiet_for(TEN);
    let status = rig.act(Action::Off).await;
    assert!(status == 200 || status == 409, "{status}");
    pressed(&button, 1).await;
}

#[tokio::test]
async fn somebody_logs_in_meanwhile() {
    let (mut rig, button) = ours().await;
    // Before this start, and something else.
    let old = json!([login(1, booted() - 9999), {"seq": 2, "at": now(), "type": "sudo"}]);
    rig.host_says(&old);
    rig.restart_agent().await;
    rig.has_had_host_data();
    rig.says_when().await;
    // Nobody has polled it since.
    rig.host_says(&json!([login(1, booted() - 9999), login(2, now())]));
    rig.quiet_for(TEN);
    rig.stays_on("somebody has logged in").await;
    assert!(button.presses().is_empty());
    // Who it was is nobody's business here, nor MCP's.
    assert!(!rig.plan().await.to_string().contains("alice"));
    let (_, machines) = rig.mcp("list_machines", json!({})).await;
    assert!(!machines.contains("logged in") && !machines.contains("staysOn"));

    // It is in the database, and not in the file any more.
    let row = LoginRow {
        id: 0,
        machine: MACHINE.into(),
        kind: "ssh".into(),
        user: "alice".into(),
        key: String::new(),
        source: String::new(),
        method: String::new(),
        first_at: now(),
        last_at: now(),
        count: 0,
    };
    rig.app().db.host_tx(|tx| tx.record_login(&row)).unwrap();
    rig.host_says(&json!([]));
    rig.restart_control().await;
    rig.poll().await;
    rig.stays_on("somebody has logged in").await;
    rig.quiet_for(TEN);
    a_while().await;
    assert!(button.presses().is_empty());
}

#[tokio::test]
async fn a_login_without_a_time() {
    let (mut rig, button) = ours().await;
    rig.host_says(&json!([{"seq": 1, "type": "console_login"}]));
    rig.restart_agent().await;
    rig.stays_on("somebody has logged in").await;
    rig.quiet_for(TEN);
    a_while().await;
    assert!(button.presses().is_empty());
}

/// It is on unless that is known to be safe.
#[tokio::test]
async fn host_data_that_cannot_be_read() {
    let (mut rig, button) = ours().await;
    rig.has_had_host_data();
    rig.wake();
    rig.stays_on("host data can't be read").await;
    rig.quiet_for(TEN);
    a_while().await;
    // The file is broken, then gone.
    rig.host_says(&json!([]));
    rig.restart_agent().await;
    let file = rig.host_state.clone().unwrap().join("state.json");
    for broken in [true, false] {
        if broken {
            std::fs::write(&file, "{").unwrap();
        } else {
            std::fs::remove_file(&file).unwrap();
        }
        rig.poll().await;
        rig.wake();
        a_while().await;
        rig.stays_on("host data can't be read").await;
    }
    // It is there again, but its collector doesn't run.
    rig.host_says(&json!([]));
    rig.app()
        .registry
        .set_still(MACHINE, Duration::from_secs(120));
    rig.poll().await;
    rig.wake();
    a_while().await;
    rig.stays_on("host data can't be read").await;
    assert!(button.presses().is_empty());
    std::fs::write(file.with_file_name("beat"), "2").unwrap();
    rig.poll().await;
    rig.wake();
    pressed(&button, 1).await;
}

/// The time starts over, but who turned the machine on isn't forgotten.
#[tokio::test]
async fn a_restart_during_the_ten_minutes() {
    let (mut rig, button) = ours().await;
    rig.quiet_for(ALMOST);
    rig.restart_control().await;
    rig.poll().await;
    assert!(rig.says_when().await > 500);
    rig.quiet_for(ALMOST);
    a_while().await;
    assert!(button.presses().is_empty());
    rig.quiet_for(TEN - ALMOST);
    pressed(&button, 1).await;
}

/// With the answer lost, it may have pressed. A second one would turn the machine on again.
#[tokio::test]
async fn a_restart_right_after_the_press() {
    let (mut rig, button) = ours().await;
    button.hang(true);
    rig.quiet_for(TEN);
    eventually("not pressed", async || !button.presses().is_empty()).await;
    rig.restart_control().await;
    button.hang(false);
    rig.poll().await;
    assert_eq!(
        rig.app().registry.phase(MACHINE).unwrap().0,
        Phase::Stopping
    );
    pressed(&button, 1).await;
    // It never went down.
    rig.phase(None).await;
    rig.stays_on("is still on").await;
    rig.quiet_for(TEN);
    pressed(&button, 1).await;
    // A job can use it then, and it stays on after that.
    let job = rig.submit().await;
    runs_and_ends(&rig, job).await;
    rig.stays_on("is still on").await;
    rig.restart_control().await;
    rig.poll().await;
    rig.stays_on("is still on").await;
    pressed(&button, 1).await;
}

#[tokio::test]
async fn a_restart_while_it_shuts_down() {
    let (mut rig, button) = ours().await;
    rig.quiet_for(TEN);
    pressed(&button, 1).await;
    rig.restart_control().await;
    rig.poll().await;
    let job = rig.submit().await;
    rig.says(job.id(), "is shutting down").await;
    rig.machine_goes_off().await;
    rig.restart_control().await;
    rig.poll().await;
    assert_eq!(rig.app().registry.phase(MACHINE).unwrap().0, Phase::Off);
    rig.phase(Some((Phase::Off, now() - 31))).await;
    pressed(&button, 2).await;
}

#[tokio::test]
async fn a_press_without_an_answer() {
    let (rig, button) = ours().await;
    button.hang(true);
    rig.quiet_for(TEN);
    eventually("not pressed", async || !button.presses().is_empty()).await;
    // The button has 8 seconds to answer.
    sleep(Duration::from_secs(9)).await;
    button.hang(false);
    rig.phase(None).await;
    rig.stays_on("is still on").await;
    pressed(&button, 1).await;
}

/// Then surely nothing was pressed, and it tries again.
#[tokio::test]
async fn a_button_that_refuses_the_login() {
    let (mut rig, button) = ours().await;
    rig.set_up_power(&button, "wrong").await;
    rig.quiet_for(TEN);
    rig.stays_on("user name and password").await;
    assert_eq!(rig.app().registry.phase(MACHINE), None);
    rig.restart_control().await;
    rig.poll().await;
    rig.says_when().await;
    assert!(button.presses().is_empty());
    rig.set_up_power(&button, PASSWORD).await;
    rig.quiet_for(TEN);
    pressed(&button, 1).await;
}

#[tokio::test]
async fn only_if_it_is_switched_on() {
    let (rig, button) = ours().await;
    assert_eq!(rig.save(json!({"turnOff": false})).await, 200);
    eventually("it still has a plan", async || rig.plan().await.is_null()).await;
    let settings = rig.app().db.job_machine(MACHINE).unwrap();
    assert!(settings.turn_on && settings.accepts && !settings.turn_off);
    // The time starts with the switch, so nothing goes off right after a click.
    assert_eq!(rig.save(json!({"turnOff": true})).await, 200);
    assert!(rig.says_when().await > 500);
    // It accepts no jobs any more, and still is the jobs' machine.
    assert_eq!(
        rig.save(json!({"accepts": false, "turnOn": false})).await,
        200
    );
    rig.quiet_for(TEN);
    pressed(&button, 1).await;
    // A new button has to be allowed again.
    assert!(rig.app().db.delete_power_control(MACHINE).unwrap());
    assert!(!rig.app().db.job_machine(MACHINE).unwrap().turn_off);
}

#[test]
fn settings_from_before_this_switch() {
    let old: super::super::MachineSettings =
        serde_json::from_str(r#"{"accepts":true,"turnOn":true}"#).unwrap();
    assert!(old.turn_on && !old.turn_off);
    let same = serde_json::to_string(&old).unwrap();
    assert_eq!(same, r#"{"accepts":true,"turnOn":true}"#);
}

/// Such as with an agent that lost its settings: no job can run there, but it is on for nothing.
#[tokio::test]
async fn a_machine_that_cannot_run_jobs_any_more() {
    let (mut rig, button) = ours().await;
    rig.runs_jobs = false;
    rig.restart_agent().await;
    rig.quiet_for(TEN);
    pressed(&button, 1).await;
}

/// Nobody knows what such a machine does.
#[tokio::test]
async fn never_while_its_agent_is_away() {
    let (mut rig, button) = ours().await;
    rig.kill_agent().await;
    rig.poll().await;
    rig.quiet_for(TEN);
    a_while().await;
    assert_eq!(rig.plan().await, Value::Null);
    assert!(button.presses().is_empty());
}
