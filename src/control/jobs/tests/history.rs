//! What stays of a job: its stored log, the lists in the web UI, and the cleanup.

use axum::extract::Query;

use super::super::logs::{JobLog, MAX_LOG};
use super::super::web::{self, ListQuery, LogQuery};
use super::*;

fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

impl Rig {
    pub(super) async fn list(&self, before: Option<&str>, limit: u32) -> Value {
        let query = match before {
            Some(before) => format!("/?limit={limit}&before={before}"),
            None => format!("/?limit={limit}"),
        };
        let query = Query::<ListQuery>::try_from_uri(&query.parse().unwrap()).unwrap();
        let list = web::list(Extract(self.app().clone()), query).await;
        body(list.expect("no list")).await
    }

    /// One that has ended, as the web UI sees it.
    async fn ended(&self, job: &str) -> Value {
        let list = self.list(None, 200).await;
        let mut ended = list["ended"].as_array().unwrap().iter();
        ended.find(|j| j["id"] == job).expect("not listed").clone()
    }

    /// One job by its own address.
    pub(super) async fn one(&self, job: &str) -> Value {
        let job = web::one(Extract(self.app().clone()), Path(job.to_string())).await;
        body(job.expect("no such job")).await
    }

    async fn cancel(&self, job: &str) -> u16 {
        let job = job.to_string();
        self.there(async |app| {
            let answer = web::cancel(Extract(app), Path(job)).await;
            answer.into_response().status().as_u16()
        })
        .await
    }

    /// Everything that the log viewer gets until the stream says `end`.
    async fn log(&self, job: &str) -> Vec<Value> {
        let path = Path(job.to_string());
        let query = Query(LogQuery::default());
        let log = web::log(Extract(self.app().clone()), path, query).await;
        let answer = log.expect("no such job").into_response();
        let whole = timeout(LONG, answer.into_body().collect()).await;
        let whole = whole.expect("the log never ended").unwrap().to_bytes();
        let whole = String::from_utf8(whole.to_vec()).unwrap();
        assert!(whole.ends_with("event: end\ndata: end\n\n"), "{whole}");
        let batches = whole.lines().filter_map(|l| l.strip_prefix("data: ["));
        batches
            .flat_map(|b| serde_json::from_str::<Vec<Value>>(&format!("[{b}")).unwrap())
            .collect()
    }
}

fn lines(events: &[Value]) -> Vec<&str> {
    let lines = events.iter().filter(|e| e["k"] == "l");
    lines.map(|e| e["m"].as_str().unwrap()).collect()
}

/// The states in a log, such as `startCut`.
fn notes(events: &[Value]) -> Vec<&str> {
    let states = events.iter().filter(|e| e["k"] == "s");
    states.map(|e| e["state"].as_str().unwrap()).collect()
}

const WHOLE: [(&str, bool); 3] = [
    ("startCut", false),
    ("endMissing", false),
    ("dropped", false),
];

fn is_whole(job: &Value) -> bool {
    WHOLE
        .iter()
        .all(|(field, value)| job["log"][field] == *value)
}

#[tokio::test]
async fn the_log_stays_when_the_job_is_gone() {
    let rig = Rig::new().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    let open = &rig.list(None, 50).await["open"][0];
    assert_eq!(
        (&open["id"], &open["state"]),
        (&json!(id), &json!("running"))
    );
    assert_eq!(
        (&open["log"], &open["ending"]),
        (&Value::Null, &json!(false))
    );

    // Whoever watches gets what comes, until the job is over.
    let watching = rig.log(&id);
    let working = async {
        sleep(Duration::from_millis(200)).await;
        rig.docker.with(|w| w.log.push((3, "three")));
        sleep(Duration::from_millis(200)).await;
        rig.docker.end(&container(&id), 7);
        finish(job).await.1
    };
    let (watched, exit) = tokio::join!(watching, working);
    assert_eq!(lines(&watched), ["one", "two", "three"]);
    assert!(watched.iter().all(|e| e["c"] == *id), "{watched:?}");
    assert!(!exit.log_incomplete && rig.is_clean());

    let ended = rig.ended(&id).await;
    assert!(is_whole(&ended), "{ended}");
    assert_eq!(ended["outcome"], json!({"state": "done", "code": 7}));
    assert_eq!(
        (&ended["removed"], &ended["keyName"]),
        (&json!(true), &json!("tests"))
    );
    let stored = rig.log(&id).await;
    assert_eq!(lines(&stored), ["one", "two", "three"]);
    assert!(notes(&stored).is_empty());
    // In microseconds: a millisecond after its start.
    let at = stored[0]["t"].as_i64().unwrap();
    assert_eq!(at % 1_000_000, 1000);
    let first = json!({"k": "l", "c": id, "s": "o", "t": at, "m": "one"});
    assert_eq!(stored[0], first);
    // Nothing of what it was given.
    let all = rig.list(None, 50).await.to_string();
    assert!(
        !all.contains("argument-1") && !all.contains("hunter2"),
        "{all}"
    );
}

/// A job with so many lines of so many characters, which are more than what is stored.
async fn too_long(count: u32, width: usize) {
    // As long as in production. A slow computer needs more than the other tests' 5 seconds to read this many lines, and then
    // the shorter log from the first try is stored.
    let rig = Rig::with(Times {
        answer: Times::default().answer,
        ..times()
    })
    .await;
    let log: Vec<_> = (0..count)
        .map(|n| (n / 2000, leak(format!("{n:0width$}"))))
        .collect();
    rig.docker.with(|w| w.log.clone_from(&log));
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.docker.end(&container(&id), 0);
    let (_, exit) = finish(job).await;
    // The submitter got all of it.
    assert!(exit.success() && !exit.log_incomplete);

    let ended = rig.ended(&id).await;
    assert_eq!(ended["log"]["startCut"], true, "{ended}");
    assert_eq!(ended["log"]["endMissing"], false, "{ended}");
    let size = ended["log"]["bytes"].as_u64().unwrap() as usize;
    assert!(size <= MAX_LOG && size > MAX_LOG - 600, "{size}");
    let stored = rig.log(&id).await;
    assert_eq!(notes(&stored), ["startCut"]);
    // The last ones, each of them once.
    let lines = lines(&stored);
    let last = log[log.len() - lines.len()..].iter().map(|(_, text)| *text);
    assert!(last.eq(lines.iter().copied()));
}

#[tokio::test]
async fn a_log_that_is_too_long() {
    too_long(3_000, 500).await;
}

/// The agent has to be asked for more lines than at first.
#[tokio::test]
async fn a_log_with_too_many_lines() {
    too_long(12_000, 100).await;
}

/// And then for as many as there can be.
#[tokio::test]
async fn a_log_with_too_many_short_lines() {
    too_long(45_000, 6).await;
}

#[tokio::test]
async fn the_agent_is_away_at_the_end() {
    let mut rig = Rig::new().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.kill_agent().await;
    rig.docker.with(|w| w.log.push((3, "three")));
    rig.docker.end(&container(&id), 0);
    sleep(Duration::from_millis(200)).await;
    rig.start_agent().await;
    let (events, exit) = finish(job).await;
    assert!(exit.success() && !exit.log_incomplete, "{exit:?}");
    assert_eq!(log(&events), ["one", "two", "three"]);
    assert!(is_whole(&rig.ended(&id).await));
    assert_eq!(lines(&rig.log(&id).await), ["one", "two", "three"]);
}

#[tokio::test]
async fn a_lost_machine_still_has_the_log_when_it_is_back() {
    let mut rig = Rig::with(Times {
        machine_lost: Duration::from_millis(500),
        ..times()
    })
    .await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.kill_agent().await;
    rig.docker.with(|w| w.log.push((3, "three")));
    let (_, exit) = finish(job).await;
    assert_eq!(exit.reason, Some(Reason::MachineLost));
    assert!(exit.log_incomplete);
    let ended = rig.ended(&id).await;
    assert_eq!(
        (&ended["log"], &ended["removed"]),
        (&Value::Null, &json!(false))
    );
    assert_eq!(notes(&rig.log(&id).await), ["noLog"]);

    // Driftwatch restarts too: then the agent is told at once which jobs to remove.
    rig.restart_control().await;
    rig.start_agent().await;
    eventually("it was never removed", async || rig.is_clean()).await;
    eventually("it isn't stored as removed", async || {
        rig.ended(&id).await["removed"] == true
    })
    .await;
    assert!(is_whole(&rig.ended(&id).await));
    assert_eq!(lines(&rig.log(&id).await), ["one", "two", "three"]);
}

#[tokio::test]
async fn cancelled_in_the_web_ui() {
    let rig = Rig::new().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    let waits = rig.submit().await;
    let waiting = waits.id().to_string();
    // The one that waits still has its arguments, which nobody sees.
    let list = rig.list(None, 50).await;
    let open = list["open"].as_array().unwrap();
    assert_eq!((open.len(), &open[1]["id"]), (2, &json!(waiting)));
    assert_eq!(open[1]["state"], "queued");
    assert!(!list.to_string().contains("argument-1"));

    assert_eq!(rig.cancel(&waiting).await, 200);
    let (_, exit) = finish(waits).await;
    assert_eq!((exit.state, exit.log_incomplete), (State::Cancelled, false));
    assert_eq!(rig.ended(&waiting).await["log"], Value::Null);
    assert_eq!(notes(&rig.log(&waiting).await), ["noLog"]);

    // Its container still runs while its log is read, and goes on writing.
    rig.docker
        .with(|w| w.log.extend([(3, "three"), (3, "and"), (3, "four")]));
    let start = Instant::now();
    assert_eq!(rig.cancel(&id).await, 200);
    let (_, exit) = finish(job).await;
    assert!(start.elapsed() < times().last_look, "{:?}", start.elapsed());
    assert_eq!((exit.state, exit.log_incomplete), (State::Cancelled, false));
    assert_eq!(exit.message.as_deref(), Some("in the web UI"));
    assert!(rig.is_clean() && is_whole(&rig.ended(&id).await));
    let stored = rig.log(&id).await;
    assert_eq!(lines(&stored), ["one", "two", "three", "and", "four"]);

    assert_eq!(rig.cancel(&id).await, 409);
    assert_eq!(rig.cancel("0123456789abcdef").await, 404);
    assert_eq!(rig.cancel("../keys").await, 404);
}

#[tokio::test]
async fn why_a_job_waits() {
    let mut rig = Rig::new().await;
    let first = rig.submit().await;
    let first_id = first.id().to_string();
    rig.until(&first_id, State::Running).await;
    // Its submitter goes away at once, so nobody waits for it.
    let mut away = ByHand::attach(&rig, None, by_hand()).await;
    let accepted = away.hear("accepted").await.unwrap();
    let away_id = accepted["job"].as_str().unwrap().to_string();
    drop(away);
    eventually("its submitter is still there", async || {
        rig.one(&away_id).await["submitterAway"] == true
    })
    .await;
    let second = rig.submit().await;
    let third = rig.submit().await;
    let (second_id, third_id) = (second.id().to_string(), third.id().to_string());
    for (id, ahead) in [
        (&first_id, Value::Null),
        (&second_id, json!(1)),
        (&third_id, json!(2)),
    ] {
        let job = rig.one(id).await;
        assert_eq!(job["ahead"], ahead, "{job}");
        assert_eq!(
            (&job["submitterAway"], &job["detail"]),
            (&json!(false), &Value::Null)
        );
        assert!(job.get("args").is_none() && !job.to_string().contains("argument-1"));
        let list = rig.list(None, 50).await;
        let mut open = list["open"].as_array().unwrap().iter();
        assert_eq!(
            open.find(|j| j["id"] == **id),
            Some(&job),
            "the list says the same"
        );
    }
    rig.docker.end(&container(&first_id), 0);
    assert!(finish(first).await.1.success());
    assert_eq!(rig.one(&first_id).await, rig.ended(&first_id).await);
    rig.until(&second_id, State::Running).await;
    assert_eq!(rig.one(&third_id).await["ahead"], 1);
    assert_eq!(rig.cancel(&third_id).await, 200);
    assert_eq!(rig.cancel(&second_id).await, 200);
    assert_eq!(finish(third).await.1.state, State::Cancelled);
    assert_eq!(finish(second).await.1.state, State::Cancelled);

    // The machine is away. Also the job that comes later is told so, and neither once it is back.
    rig.kill_agent().await;
    let fourth = rig.submit().await;
    let fourth_id = fourth.id().to_string();
    let says_why = async |id: &str| rig.one(id).await["detail"].is_string();
    eventually("the first isn't told", async || says_why(&fourth_id).await).await;
    let fifth = rig.submit().await;
    let fifth_id = fifth.id().to_string();
    eventually("the one after it isn't told", async || {
        says_why(&fifth_id).await
    })
    .await;
    rig.start_agent().await;
    rig.until(&fourth_id, State::Running).await;
    let job = rig.one(&fifth_id).await;
    assert_eq!((&job["ahead"], &job["detail"]), (&json!(1), &Value::Null));
    for (job, id) in [(fifth, &fifth_id), (fourth, &fourth_id)] {
        assert_eq!(rig.cancel(id).await, 200);
        finish(job).await;
    }
}

/// Docker doesn't give the log of a job that is cancelled. It is gone soon all the same.
#[tokio::test]
async fn a_log_that_cannot_be_read_keeps_no_job() {
    let rig = Rig::with(Times {
        last_look: Duration::from_millis(300),
        ..times()
    })
    .await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.docker.with(|w| w.log_fails = true);
    let start = Instant::now();
    job.cancel();
    finish(job).await;
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(rig.is_clean());
    let ended = rig.ended(&id).await;
    assert_eq!(
        (&ended["log"]["bytes"], &ended["log"]["endMissing"]),
        (&json!(0), &json!(true))
    );
    assert_eq!(notes(&rig.log(&id).await), ["endMissing"]);
}

#[tokio::test]
async fn the_submitter_hears_that_the_end_is_missing() {
    let rig = Rig::with(Times {
        answer: Duration::from_secs(1),
        last_look: Duration::from_millis(300),
        ..times()
    })
    .await;
    rig.docker.with(|w| w.log_fails = true);
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.docker.end(&container(&id), 0);
    let (_, exit) = finish(job).await;
    // All its writes are there, and that is what counts.
    assert!(exit.success() && exit.log_incomplete, "{exit:?}");
}

#[tokio::test]
async fn a_restart_before_the_log_is_stored() {
    let mut rig = Rig::new().await;
    rig.docker.with(|w| w.keeper_ends = None);
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.docker.end(&container(&id), 3);
    rig.until(&id, State::Finishing).await;
    // The submitter has its log by then.
    sleep(Duration::from_millis(300)).await;
    rig.docker.with(|w| w.log_fails = true);
    rig.docker.end(&format!("{}-keeper", container(&id)), 0);
    eventually("nothing was decided", async || {
        rig.row(&id).outcome.is_some()
    })
    .await;
    rig.kill_control().await;
    assert!(!rig.is_clean());
    rig.docker.with(|w| w.log_fails = false);
    // The agent is told again which jobs exist, and this one isn't among them.
    rig.start_control().await;
    let (events, exit) = finish(job).await;
    assert_eq!((exit.state, exit.code), (State::Done, Some(3)));
    assert!(!exit.log_incomplete);
    assert_eq!(log(&events), ["one", "two"]);
    assert!(rig.is_clean() && is_whole(&rig.ended(&id).await));
    assert_eq!(lines(&rig.log(&id).await), ["one", "two"]);
}

/// A job that failed doesn't wait for a submitter that is away. It gets the rest of the log from what is stored.
#[tokio::test]
async fn a_submitter_that_was_away_gets_the_rest() {
    let rig = Rig::new().await;
    rig.docker.with(|w| w.keeper_ends = Some(3));
    let mut it = ByHand::attach(&rig, None, by_hand()).await;
    let accepted = it.hear("accepted").await.unwrap();
    let (id, token) = (accepted["job"].as_str().unwrap(), &accepted["token"]);
    it.hear("sendEnv").await.unwrap();
    it.say(json!({"type": "env", "variables": {}})).await;
    it.hear("log").await.unwrap();
    let two = it.hear("log").await.unwrap();
    drop(it);
    rig.docker.with(|w| w.log.push((3, "three")));
    rig.docker.end(&container(id), 0);
    rig.until(id, State::Failed).await;

    let again = async |after: Option<&Value>| {
        let mut resume = json!({"type": "resume", "version": 1, "job": id});
        if let Some(after) = after {
            resume["logsAfter"] = after.clone();
        }
        let mut it = ByHand::attach(&rig, token.as_str(), resume).await;
        let (mut lines, mut exit) = (vec![], Value::Null);
        while let Some(message) = it.next().await {
            match message["type"].as_str().unwrap() {
                "log" => lines.push(message["text"].as_str().unwrap().to_string()),
                "exit" => exit = message,
                _ => {}
            }
        }
        assert_eq!(exit["reason"], "writesUnconfirmed");
        (lines, exit["logIncomplete"] == true)
    };
    assert_eq!(again(Some(&two["at"])).await, (vec!["three".into()], false));
    assert_eq!(again(None).await.0, ["one", "two", "three"]);

    // What was cut off before the first line that is stored.
    let job = JobId::try_from(id.to_string()).unwrap();
    let stored = rig.app().db.job_log(&job).unwrap().unwrap();
    let three = stored.text.lines().last().unwrap();
    rig.app().db.replace_job_log(
        &job,
        &JobLog {
            text: format!("{three}\n"),
            start_cut: true,
            end_missing: false,
        },
    );
    assert_eq!(again(Some(&two["at"])).await, (vec!["three".into()], true));
    let three = json!(two["at"].as_str().unwrap().replace(".002Z", ".003Z"));
    assert_ne!(three, two["at"]);
    assert_eq!(again(Some(&three)).await, (vec![], false));
}

#[tokio::test]
async fn old_logs_make_room() {
    let rig = Rig::new().await;
    let db = &rig.app().db;
    // 100 jobs with full logs. The database is in /tmp.
    let id = |n: usize| JobId::try_from(format!("{n:032}")).unwrap();
    let full = JobLog {
        text: format!("o1 {}\n", "x".repeat(MAX_LOG - 4)),
        ..JobLog::default()
    };
    let spec = serde_json::from_value(by_hand()).unwrap();
    for n in 0..100 {
        db.insert_job(&id(n), (1, "old"), MACHINE, &spec, b"r")
            .unwrap();
        db.store_job_log(&id(n), &full).unwrap();
        db.end_job(&id(n), State::Done, true).unwrap();
    }
    assert!(db.job_log(&id(0)).unwrap().is_some(), "all of them fit");

    let job = rig.submit().await;
    let new = job.id().to_string();
    rig.until(&new, State::Running).await;
    rig.docker.end(&container(&new), 0);
    assert!(finish(job).await.1.success());
    assert_eq!(lines(&rig.log(&new).await), ["one", "two"]);
    let list = rig.list(None, 200).await;
    let ended = list["ended"].as_array().unwrap();
    assert_eq!(ended.len(), 101, "every job is still listed");
    let bytes = ended.iter().map(|j| j["log"]["bytes"].as_u64().unwrap());
    assert!(bytes.sum::<u64>() <= 100 << 20);
    let dropped: Vec<_> = ended
        .iter()
        .filter(|j| j["log"]["dropped"] == true)
        .collect();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0]["id"], json!(id(0)));
    let first = rig.log(&id(0).to_string()).await;
    assert_eq!(notes(&first), ["noLog"]);
    assert!(first[0]["msg"].as_str().unwrap().contains("make room"));
}

#[tokio::test]
async fn old_jobs_go_without_a_new_one() {
    let mut rig = Rig::with(Times {
        machine_lost: Duration::from_millis(300),
        cleanup: Duration::from_millis(100),
        ..times()
    })
    .await;
    let mut ids = vec![];
    for lost in [false, false, true] {
        let job = rig.submit().await;
        let id = job.id().to_string();
        rig.until(&id, State::Running).await;
        if lost {
            rig.kill_agent().await;
        } else {
            rig.docker.end(&container(&id), 0);
        }
        finish(job).await;
        ids.push(JobId::try_from(id).unwrap());
    }
    let db = &rig.app().db;
    let [old, young, lost] = &ids[..] else {
        panic!()
    };
    db.age_job(old, 31 * 86_400);
    db.age_job(young, 29 * 86_400);
    db.age_job(lost, 31 * 86_400);
    eventually("it is still there", async || db.job(old).unwrap().is_none()).await;
    assert!(db.job_log(old).unwrap().is_none());
    assert!(db.job_log(young).unwrap().is_some());
    // Something of it may be left on the machine, so it isn't forgotten, but nobody sees it any more.
    assert!(db.job(lost).unwrap().is_some());
    let list = rig.list(None, 50).await;
    let ended = list["ended"].as_array().unwrap();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["id"], json!(young));
    assert_eq!(rig.cancel(&lost.to_string()).await, 404);
}

#[tokio::test]
async fn pages_of_jobs_for_people_who_are_signed_in() {
    let rig = Rig::new().await;
    let db = &rig.app().db;
    let spec = serde_json::from_value(by_hand()).unwrap();
    // All in one second, or nearly.
    for n in 0..5 {
        let id = JobId::try_from(format!("{n:032}")).unwrap();
        db.insert_job(&id, (1, "k"), MACHINE, &spec, b"r").unwrap();
        db.end_job(&id, State::Cancelled, true).unwrap();
    }
    let (mut before, mut seen, mut pages) = (None::<String>, vec![], 0);
    loop {
        let page = rig.list(before.as_deref(), 2).await;
        assert_eq!(page["open"].is_null(), before.is_some());
        let ended = page["ended"].as_array().unwrap();
        seen.extend(ended.iter().map(|j| j["id"].as_str().unwrap().to_string()));
        pages += 1;
        match page["next"].as_str() {
            Some(next) => before = Some(next.into()),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert!(
        seen.iter().eq((0..5)
            .rev()
            .map(|n| format!("{n:032}"))
            .collect::<Vec<_>>()
            .iter())
    );

    rig.app().db.insert_passkey(b"pk", "Laptop", "{}").unwrap();
    let passkey = crate::control::db::Principal::Passkey(b"pk".to_vec());
    let cookie = crate::control::auth::start_session(rig.app(), &passkey).unwrap();
    let cookie = ("Cookie", cookie.split(';').next().unwrap());
    let key = format!("Bearer {}", rig.key);
    let log = format!("/api/jobs/{}/log", seen[0]);
    let one = format!("/api/jobs/{}", seen[0]);
    for path in ["/api/jobs", &one, &log] {
        assert_eq!(status(&rig, path, &[]).await, 401, "{path}");
        assert_eq!(
            status(&rig, path, &[("Authorization", &key)]).await,
            401,
            "{path}"
        );
        assert_eq!(status(&rig, path, &[cookie]).await, 200, "{path}");
    }
    assert_eq!(status(&rig, "/api/jobs?before=x", &[cookie]).await, 400);
    for nobody in ["0123456789abcdef", "0123456789abcdef/log", "x"] {
        let nobody = format!("/api/jobs/{nobody}");
        assert_eq!(status(&rig, &nobody, &[cookie]).await, 404, "{nobody}");
    }
    // These aren't jobs.
    assert_eq!(status(&rig, "/api/jobs/keys", &[cookie]).await, 200);
    // Only the page itself may cancel, and not with a link.
    let cancel = format!("/api/jobs/{}/cancel", seen[0]);
    assert_eq!(status(&rig, &cancel, &[cookie]).await, 405);
}
