//! The Test button. The fake Docker starts no program, so the test is the kernel of the worker and what runs in the container: it
//! changes the files and says what that one would print.

use super::turn_off::ours;
use super::turn_on::{OFF, a_while};
use super::*;
use crate::control::jobs::probe;
use crate::control::power::{Action, Phase};

const ALL: &str = concat!(
    r#"{"done":{"step":"read","count":33554432,"micros":500000}}"#,
    "\n",
    r#"{"done":{"step":"write","count":33554432,"micros":1000000}}"#,
    "\n",
    r#"{"done":{"step":"smallRead","count":500,"micros":250000}}"#,
    "\n",
    r#"{"done":{"step":"smallWrite","count":500,"micros":1000000}}"#
);

impl Rig {
    async fn press_test(&self) -> (u16, String) {
        self.there(async |app| {
            let answer = probe::start(Extract(app), Path(MACHINE.into())).await;
            let answer = answer.into_response();
            let status = answer.status().as_u16();
            (status, body(answer).await["error"].to_string())
        })
        .await
    }

    async fn report(&self) -> Value {
        body(probe::show(Extract(self.app().clone()), Path(MACHINE.into())).await).await
    }

    /// Waits until the result is there, and with `all`, until nothing of the test is left.
    async fn result(&self, all: bool) -> Value {
        let mut last = Value::Null;
        eventually("the test never ended", async || {
            last = self.report().await;
            last["decided"] == true && !(all && last["running"] == true)
        })
        .await;
        last
    }

    async fn failed_at(&self, part: &str, why: &str) {
        let failed = self.result(true).await["failed"].clone();
        assert_eq!(failed["part"], part, "{failed}");
        let message = failed["message"].as_str().unwrap();
        assert!(message.contains(why), "{message}");
        self.is_gone();
    }

    /// The id of the test, once its container runs.
    async fn test_runs(&self) -> String {
        let mut id = String::new();
        eventually("the test never ran", async || {
            let rows = self.app().db.open_jobs().unwrap();
            let test = rows.iter().find(|r| r.test && r.state == State::Running);
            id = test.map(|r| r.id.to_string()).unwrap_or_default();
            !id.is_empty()
        })
        .await;
        id
    }

    /// The folders of tests in memory.
    fn folders(&self) -> Vec<PathBuf> {
        let all = std::fs::read_dir(&self.shm.0).unwrap();
        all.map(|e| e.unwrap().path()).collect()
    }

    /// What the container does with the large file.
    fn write_large(&self) {
        let large = self.folders()[0].join("large");
        let data: Vec<u8> = std::fs::read(&large).unwrap().iter().map(|b| !b).collect();
        assert_eq!(data.len(), 32 << 20);
        std::fs::write(large, data).unwrap();
    }

    fn prints(&self, lines: &'static str) {
        self.docker.with(|w| {
            let lines = lines.lines().enumerate();
            w.log = lines.map(|(n, l)| (n as u32 + 1, l)).collect();
        });
    }

    /// Nothing is left: on the worker, in the database, in memory.
    fn is_gone(&self) {
        assert!(self.is_clean(), "left on the worker");
        assert!(self.app().db.open_jobs().unwrap().is_empty());
        assert_eq!(self.app().db.last_job_end(MACHINE).unwrap(), None);
        assert_eq!(self.folders(), Vec::<PathBuf>::new());
    }
}

#[tokio::test]
async fn it_measures_and_leaves_nothing() {
    let rig = Rig::new().await;
    assert_eq!(rig.report().await, Value::Null);
    assert_eq!(rig.press_test().await.0, 202);
    let id = rig.test_runs().await;

    // Its container is the agent's own image, and nothing was pulled.
    rig.docker.with(|w| {
        let request = &w.containers[&container(&id)].request;
        assert_eq!(request["Cmd"], json!(["job-test"]));
        assert_eq!(request["Image"], w.containers[OWN_ID].request["Image"]);
        assert_eq!(request["HostConfig"]["NetworkMode"], "none");
    });
    assert!(rig.docker.bodies("/images/create").is_empty());
    // The worker's kernel gets to the files, also over new streams.
    let mut kernel = rig.kernel(&id).await;
    let file = kernel.create("x").await;
    assert_eq!(kernel.write(&file, 0, "one").await, Some(0));
    rig.front.cut();
    assert_eq!(kernel.write(&file, 3, " two").await, Some(0));
    let x = std::fs::read_to_string(rig.folders()[0].join("x")).unwrap();
    assert_eq!(x, "one two");

    // It is nowhere among the jobs.
    let list = rig.list(None, 9).await;
    assert_eq!((&list["open"], &list["ended"]), (&json!([]), &json!([])));
    let listed = JobId::try_from(id.clone()).unwrap();
    assert!(rig.app().db.listed_job(&listed).unwrap().is_none());
    let (status, why) = rig.press_test().await;
    assert!(
        status == 409 && why.contains("a test runs already"),
        "{why}"
    );

    // A job that comes meanwhile waits, and knows why.
    let job = rig.submit().await;
    let waits = job.id().to_string();
    rig.says(&waits, "is being tested").await;
    a_while().await;
    assert_eq!(
        (rig.starts(&waits), rig.one(&waits).await["ahead"].clone()),
        (0, json!(0))
    );

    rig.write_large();
    rig.prints(ALL);
    let port = rig.app().db.open_jobs().unwrap()[0].port;
    rig.docker.end(&container(&id), 0);
    let result = rig.result(true).await;
    assert_eq!(result["failed"], Value::Null, "{result}");
    assert_eq!(result["lan"], json!(rig.front.at));
    assert!(result["response"].as_u64().unwrap() > 0);
    let numbers = ["read", "write", "smallRead", "smallWrite"].map(|k| result[k].as_f64().unwrap());
    assert_eq!(numbers, [67_108_864.0, 33_554_432.0, 2000.0, 500.0]);
    assert!(rig.folders().is_empty());

    // Now it is the job's turn, on another port.
    rig.until(&waits, State::Running).await;
    assert_ne!(rig.row(&waits).port, port);
    assert_eq!(rig.one(&waits).await["detail"], Value::Null);
    let (status, why) = rig.press_test().await;
    assert!(
        status == 409 && why.contains("a job waits or runs"),
        "{why}"
    );
    rig.docker.end(&container(&waits), 0);
    assert!(finish(job).await.1.success());
    let ended = rig.list(None, 9).await["ended"].clone();
    assert_eq!(ended.as_array().unwrap().len(), 1);
    assert_eq!(rig.app().db.open_jobs().unwrap().len(), 0);
}

#[tokio::test]
async fn what_went_wrong() {
    let rig = Rig::new().await;
    for (lines, large, code, part, why) in [
        (ALL, false, 0, "write", "isn't what the machine wrote"),
        ("", false, 0, "machine", "without a result"),
        (
            r#"{"failed":{"step":"read","message":"Permission denied"}}"#,
            false,
            1,
            "read",
            "Permission denied",
        ),
        (
            r#"{"failed":{"step":"smallWrite","message":"No space left on device"}}"#,
            true,
            1,
            "smallFiles",
            "No space",
        ),
    ] {
        assert_eq!(rig.press_test().await.0, 202);
        let id = rig.test_runs().await;
        if large {
            rig.write_large();
        }
        rig.prints(lines);
        rig.docker.end(&container(&id), code);
        rig.failed_at(part, why).await;
    }
    // The keeper doesn't confirm the writes.
    rig.docker.with(|w| w.keeper_ends = Some(3));
    rig.press_test().await;
    let id = rig.test_runs().await;
    rig.prints(ALL);
    rig.docker.end(&container(&id), 0);
    rig.failed_at("write", "").await;
    // It can't open the mount.
    rig.docker
        .with(|w| w.keeper_says = "mount 0: Input/output error");
    rig.press_test().await;
    rig.failed_at("mount", "Input/output error").await;
    rig.docker.with(|w| w.keeper_says = "ready");
    rig.front.close();
    rig.press_test().await;
    rig.failed_at("lan", "isn't this Driftwatch").await;
}

#[tokio::test]
async fn a_machine_that_cannot_be_tested() {
    let mut rig = Rig::new().await;
    rig.docker.with(|w| w.network = false);
    rig.press_test().await;
    rig.failed_at("machine", "driftwatch-jobs doesn't exist")
        .await;
    rig.docker.with(|w| {
        w.network = true;
        w.before_tests = true;
    });
    rig.press_test().await;
    rig.failed_at("machine", "too old for a test").await;
    assert!(rig.docker.bodies("/volumes/create").is_empty());
    rig.docker.with(|w| w.before_tests = false);

    rig.runs_jobs = false;
    rig.kill_agent().await;
    rig.press_test().await;
    rig.failed_at("machine", "Connection refused").await;
    rig.start_agent().await;
    rig.press_test().await;
    rig.failed_at("machine", "or it is too old").await;
}

#[tokio::test]
async fn without_room_for_its_files() {
    let rig = Rig::new().await;
    std::fs::remove_dir_all(&rig.shm.0).unwrap();
    rig.press_test().await;
    let failed = rig.result(true).await["failed"].clone();
    assert_eq!(failed["part"], "driftwatch");
    let message = failed["message"].as_str().unwrap();
    assert!(
        message.starts_with("no room for its files in "),
        "{message}"
    );
    assert!(rig.is_clean() && rig.app().db.open_jobs().unwrap().is_empty());
}

#[tokio::test]
async fn driftwatch_restarts_meanwhile() {
    let mut rig = Rig::new().await;
    rig.press_test().await;
    let id = rig.test_runs().await;
    // As if it had been killed: then nothing removes its files.
    let left = rig.shm.0.join("driftwatch-test-left");
    std::fs::create_dir(&left).unwrap();
    rig.restart_control().await;
    eventually("something is left", async || {
        rig.is_clean() && rig.app().db.open_jobs().unwrap().is_empty() && rig.folders().is_empty()
    })
    .await;
    assert_eq!(rig.starts(&id), 1);
    assert_eq!(rig.report().await, Value::Null);
    // And the next one works.
    assert_eq!(rig.press_test().await.0, 202);
    let id = rig.test_runs().await;
    rig.write_large();
    rig.prints(ALL);
    rig.docker.end(&container(&id), 0);
    assert_eq!(rig.result(true).await["failed"], Value::Null);
    rig.is_gone();
}

#[tokio::test]
async fn the_agent_restarts_meanwhile() {
    let mut rig = Rig::new().await;
    // To try a machine before it accepts jobs.
    rig.accept(false).await;
    rig.press_test().await;
    let id = rig.test_runs().await;
    rig.kill_agent().await;
    rig.start_agent().await;
    let mut kernel = rig.kernel(&id).await;
    kernel.create("after").await;
    rig.write_large();
    rig.prints(ALL);
    rig.docker.end(&container(&id), 0);
    assert_eq!(rig.result(true).await["failed"], Value::Null);
    rig.is_gone();
}

#[tokio::test]
async fn the_agent_goes_away_meanwhile() {
    let mut rig = Rig::with(Times {
        test: Duration::from_secs(8),
        ..times()
    })
    .await;
    rig.press_test().await;
    rig.test_runs().await;
    rig.kill_agent().await;
    // The result doesn't wait for the machine, but another test does.
    let result = rig.result(false).await;
    assert_eq!(
        (&result["running"], &result["failed"]["part"]),
        (&json!(true), &json!("machine"))
    );
    assert!(!rig.is_clean());
    assert_eq!(rig.press_test().await.0, 409);
    rig.start_agent().await;
    rig.result(true).await;
    rig.is_gone();
}

/// It connects, but a mount that gets no stream would hang.
#[tokio::test]
async fn no_stream_arrives() {
    let rig = Rig::with(Times {
        test_stream: Duration::from_millis(300),
        ..times()
    })
    .await;
    // The mount waits, as the kernel would.
    rig.docker.with(|w| w.mount_hangs = true);
    rig.press_test().await;
    assert_eq!(rig.result(false).await["running"], true);
    let id = rig.app().db.open_jobs().unwrap()[0].id.to_string();
    rig.mount_ends_with_port(&id).await;
    rig.failed_at("lan", "none of its streams arrives").await;
}

#[tokio::test]
async fn it_never_presses_the_power_button() {
    let (mut rig, button) = ours().await;
    rig.press_test().await;
    let id = rig.test_runs().await;
    // It isn't turned off under a test.
    assert_eq!(rig.plan().await, Value::Null);
    let on = rig.app().db.turned_on_at(MACHINE).unwrap().unwrap();
    assert!(!rig.app().db.begin_job_stop(MACHINE, on, now()).unwrap());
    rig.write_large();
    rig.prints(ALL);
    rig.docker.end(&container(&id), 0);
    assert_eq!(rig.result(true).await["failed"], Value::Null);
    assert!(rig.says_when().await > 500, "the time didn't start over");
    assert!(button.presses().is_empty());

    // Nor turned on for one, although jobs may.
    rig.machine_goes_off().await;
    rig.phase(OFF).await;
    rig.press_test().await;
    rig.failed_at("machine", "").await;
    a_while().await;
    assert!(button.presses().is_empty());

    // While it shuts down, its agent still answers.
    rig.machine_comes_on().await;
    rig.phase(None).await;
    assert_eq!(rig.act(Action::Off).await, 200);
    assert_eq!(
        rig.app().registry.phase(MACHINE).unwrap().0,
        Phase::Stopping
    );
    let (status, why) = rig.press_test().await;
    assert!(status == 409 && why.contains("shutting down"), "{why}");
}
