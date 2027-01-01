//! Logins for private registries: which keys may use them, where they go, and where they never are.

use std::io::Write;
use std::sync::{Mutex, OnceLock};

use super::*;
use crate::control::jobs::logins;
use crate::jobs::registry::tests::{login, read};

const IMAGE: &str = "ghcr.io/example/worker:1";

/// What is logged and has to do with these tests: every test of this process writes here.
static LOGGED: Mutex<String> = Mutex::new(String::new());

struct Logged;

impl Write for Logged {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(line);
        if text.contains("made-up") || text.contains("registry login") {
            LOGGED.lock().unwrap().push_str(&text);
        }
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The logs of everything from now on, as verbose as they get.
fn listen_to_logs() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("driftwatch=trace")
            .with_writer(|| Logged)
            .try_init();
    });
}

/// The status, and the answer as it is sent.
async fn answer(answer: impl IntoResponse) -> (u16, String) {
    let answer = answer.into_response();
    let status = answer.status().as_u16();
    let text = answer.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(text.to_vec()).unwrap())
}

impl Rig {
    async fn post_login(&self, body: Value) -> (u16, String) {
        let app = Extract(self.app().clone());
        answer(logins::create(app, body.to_string().into()).await).await
    }

    /// The one that the fake registry takes.
    async fn add_login(&self, scope: &str) -> i64 {
        let it = login(scope);
        let body = json!({"scope": scope, "username": it.username, "password": it.password});
        let (status, text) = self.post_login(body).await;
        assert_eq!(status, 200, "{text}");
        let made: Value = serde_json::from_str(&text).unwrap();
        made["id"].as_i64().unwrap()
    }

    async fn delete_login(&self, id: i64) -> u16 {
        let app = Extract(self.app().clone());
        answer(logins::delete(app, Path(id)).await).await.0
    }

    async fn logins(&self) -> (Value, String) {
        let (status, text) = answer(logins::list(Extract(self.app().clone())).await).await;
        assert_eq!(status, 200);
        (serde_json::from_str(&text).unwrap(), text)
    }

    /// Uses a new key with these logins from now on.
    async fn use_key(&mut self, logins: &[i64]) -> i64 {
        let permissions = json!({"machines": null, "logins": logins});
        let (id, key) = self
            .key_with(serde_json::from_value(permissions).unwrap())
            .await;
        self.key = key;
        id
    }

    fn permissions(&self, key: i64) -> String {
        self.app().db.job_key(key).unwrap().unwrap().permissions
    }

    /// Runs a job with this image from its beginning to its end.
    async fn whole(&self, image: &str) {
        let job = self.client().job(image).on(MACHINE);
        let job = job.submit().await.unwrap();
        let id = job.id().to_string();
        self.until(&id, State::Running).await;
        self.docker.end(&container(&id), 0);
        assert!(finish(job).await.1.success());
    }

    /// The logins of all pulls since the last time.
    fn sent(&self) -> Vec<Option<Value>> {
        let sent = self.docker.with(|w| std::mem::take(&mut w.logins));
        sent.iter().map(|l| l.as_deref().map(read)).collect()
    }
}

fn image(name: &str) -> Value {
    json!({ "image": name })
}

#[tokio::test]
async fn only_keys_with_the_login_may_use_the_image() {
    let mut rig = Rig::new().await;
    // Without a stored login, every key may use every image, as before.
    rig.whole(IMAGE).await;
    assert_eq!(rig.sent(), [None]);

    rig.docker.with(|w| w.private = true);
    let id = rig.add_login("ghcr.io/example").await;
    // It is on the worker already, which doesn't matter.
    for private in [IMAGE, "ghcr.io/example/other@sha256:", "ghcr.io/example"] {
        let private = match private.strip_suffix(':') {
            Some(start) => format!("{start}:{}", "a".repeat(64)),
            None => private.to_string(),
        };
        let why = rig.refusal(&image(&private)).await.expect(&private);
        assert!(why.contains("needs a login"), "{why}");
        assert!(
            !why.contains("ghcr.io") && !why.contains("made-up"),
            "{why}"
        );
    }
    assert!(rig.sent().is_empty());
    for other in ["ghcr.io/example2/worker:1", "example/worker", "debian"] {
        assert_eq!(rig.refusal(&image(other)).await, None, "{other}");
    }

    rig.use_key(&[id]).await;
    rig.sent();
    rig.whole(IMAGE).await;
    let it = login("");
    let right =
        json!({"username": it.username, "password": it.password, "serveraddress": "ghcr.io"});
    assert_eq!(rig.sent(), [Some(right)]);
    // Nothing that it isn't for gets it.
    rig.docker.with(|w| w.private = false);
    rig.whole("ghcr.io/example2/worker:1").await;
    assert_eq!(rig.sent(), [None]);
}

#[tokio::test]
async fn only_the_longest_path_counts() {
    let mut rig = Rig::new().await;
    let wide = rig.add_login("ghcr.io/example").await;
    let narrow = rig.add_login("ghcr.io/example/worker").await;
    let (worker, other) = (image(IMAGE), image("ghcr.io/example/other:1"));
    for (logins, may_worker, may_other) in [
        (&[wide][..], false, true),
        (&[narrow], true, false),
        (&[wide, narrow], true, true),
        (&[], false, false),
    ] {
        rig.use_key(logins).await;
        let may = (
            rig.refusal(&worker).await.is_none(),
            rig.refusal(&other).await.is_none(),
        );
        assert_eq!(may, (may_worker, may_other), "{logins:?}");
    }
}

/// What a job that waits gets is decided when it starts.
#[tokio::test]
async fn what_changes_while_a_job_waits() {
    let mut rig = Rig::new().await;
    let other = image("ghcr.io/other/app:1");
    let first = rig.submit().await;
    let first_id = first.id().to_string();
    rig.until(&first_id, State::Running).await;
    let id = rig.add_login("ghcr.io/example").await;
    let key = rig.use_key(&[id]).await;
    // Its key loses the login.
    let (mut loses, _) = rig.submit_by_hand(&image(IMAGE)).await;
    // There is a login for its image only now.
    let (mut needs, _) = rig.submit_by_hand(&other).await;
    // Its login is replaced.
    let keeps = rig.add_login("ghcr.io/third").await;
    rig.use_key(&[keeps]).await;
    let (mut replaced, replaced_id) = rig.submit_by_hand(&image("ghcr.io/third/app:1")).await;
    // Its login is deleted: its image is like any other then.
    let goes = rig.add_login("ghcr.io/fourth").await;
    rig.use_key(&[goes]).await;
    let (mut deleted, deleted_id) = rig.submit_by_hand(&image("ghcr.io/fourth/app:1")).await;

    assert_eq!(rig.change_key(key, json!({"machines": null})).await, 200);
    rig.add_login("ghcr.io/other").await;
    let body = json!({"username": "made-up-user", "password": "made-up-and-new"});
    let app = Extract(rig.app().clone());
    let new = logins::replace(app, Path(keeps), body.to_string().into()).await;
    assert_eq!(answer(new).await.0, 200);
    assert_eq!(rig.delete_login(goes).await, 200);
    rig.sent();

    rig.docker.end(&container(&first_id), 0);
    assert!(finish(first).await.1.success());
    for it in [&mut loses, &mut needs] {
        it.hear("sendEnv").await.unwrap();
        it.say(json!({"type": "env", "variables": {}})).await;
        let exit = it.hear("exit").await.unwrap();
        assert_eq!(exit["reason"], "notAllowed");
        assert!(exit["message"].as_str().unwrap().contains("needs a login"));
    }
    assert!(rig.sent().is_empty(), "nothing got to the agent");
    for (it, id, password) in [
        (&mut replaced, &replaced_id, Some("made-up-and-new")),
        (&mut deleted, &deleted_id, None),
    ] {
        it.hear("sendEnv").await.unwrap();
        it.say(json!({"type": "env", "variables": {}})).await;
        rig.until(id, State::Running).await;
        let sent = rig.sent();
        assert_eq!(sent.len(), 1);
        let sent = sent[0].as_ref().map(|l| l["password"].as_str().unwrap());
        assert_eq!(sent, password);
        it.say(json!({"type": "cancel"})).await;
        it.hear("exit").await.unwrap();
    }
    assert!(rig.is_clean());
}

#[tokio::test]
async fn an_older_docker_jobs_never_gets_a_login() {
    let mut rig = Rig::new().await;
    rig.docker.with(|w| w.before_logins = true);
    let id = rig.add_login("ghcr.io/example").await;
    rig.use_key(&[id]).await;
    let job = rig.submit().await;
    let (_, exit) = finish(job).await;
    assert_eq!(exit.reason, Some(Reason::MachineNotAccepting));
    assert!(exit.message.unwrap().contains("too old"));
    assert!(rig.sent().is_empty());
    // It doesn't stand in the way of others.
    rig.whole("ghcr.io/other/app:1").await;
    assert_eq!(rig.sent(), [None]);
}

#[tokio::test]
async fn a_login_is_nowhere_else() {
    listen_to_logs();
    let mut rig = Rig::new().await;
    let id = rig.add_login("ghcr.io/example").await;
    let key = rig.use_key(&[id]).await;
    rig.docker.with(|w| w.private = true);
    rig.whole(IMAGE).await;
    // And one that fails, where Docker quotes the login.
    let body = json!({"username": "made-up-user", "password": "made-up-and-wrong"});
    let app = Extract(rig.app().clone());
    let new = logins::replace(app, Path(id), body.to_string().into()).await;
    assert_eq!(answer(new).await.0, 200);
    let job = rig.client().job("ghcr.io/example/new:1").on(MACHINE);
    let (events, exit) = finish(job.submit().await.unwrap()).await;
    assert_eq!(exit.reason, Some(Reason::ImageNotFound));
    assert_eq!(rig.sent().len(), 2);

    let (list, text) = rig.logins().await;
    let one = &list["logins"][0];
    assert_eq!(
        (&one["scope"], &one["keys"]),
        (&json!("ghcr.io/example"), &json!(1))
    );
    let keys = keys::list(Extract(rig.app().clone())).await;
    let about = rig.client().key().await.unwrap();
    let mut seen = vec![
        text,
        answer(keys).await.1,
        rig.list(None, 200).await.to_string(),
        format!("{events:?} {exit:?} {about:?}"),
        rig.app().db.all_but_logins(),
        rig.permissions(key),
    ];
    for tool in ["list_machines", "list_containers", "list_notifications"] {
        seen.push(rig.mcp(tool, json!({"machine": MACHINE})).await.1);
    }
    for seen in seen {
        assert!(!seen.is_empty() && !seen.contains("made-up"), "{seen}");
    }
    // What would have found it.
    let logged = LOGGED.lock().unwrap().clone();
    assert!(logged.contains(&format!("stored registry login {id}")));
    assert!(!logged.contains("made-up"), "{logged}");
    assert!(
        rig.app()
            .db
            .all_but_logins()
            .contains("ghcr.io/example/new:1")
    );
}

#[tokio::test]
async fn adding_replacing_and_deleting() {
    let rig = Rig::new().await;
    let new = |scope: &str, username: &str, password: &str| json!({"scope": scope, "username": username, "password": password});
    for (bad, why) in [
        (new("ghcr.io", "a", "made-up"), "a path"),
        (new("debian", "a", "made-up"), "a path"),
        (new("ghcr.io/a", "", "made-up"), "user name"),
        (new("ghcr.io/a", "made-up:b", "b"), "user name"),
        (new("ghcr.io/a", "a", ""), "password"),
        (new("ghcr.io/a", "a", "made-up\n"), "line break"),
        (
            json!({"scope": "ghcr.io/a", "username": "a", "password": ["made-up"]}),
            "isn't valid",
        ),
        (
            json!({"scope": "ghcr.io/a", "username": "a", "passwort": "made-up"}),
            "isn't valid",
        ),
    ] {
        let (status, text) = rig.post_login(bad).await;
        assert_eq!(status, 400, "{text}");
        assert!(text.contains(why) && !text.contains("made-up"), "{text}");
    }
    let (status, text) = rig.post_login(new("ghcr.io/Some-One/", "a", "b")).await;
    assert_eq!(status, 200);
    let id = serde_json::from_str::<Value>(&text).unwrap()["id"].clone();
    let id = id.as_i64().unwrap();
    assert_eq!(
        rig.logins().await.0["logins"][0]["scope"],
        "ghcr.io/some-one"
    );
    let (status, _) = rig.post_login(new("ghcr.io/some-one", "a", "b")).await;
    assert_eq!(status, 409);

    // Keys only take logins that exist, and lose those that are deleted.
    let other = rig.add_login("ghcr.io/example").await;
    let (key, _) = rig.new_key(None).await;
    let with = |logins: &[i64]| json!({"machines": null, "logins": logins});
    assert_eq!(rig.change_key(key, with(&[id, 999])).await, 400);
    assert_eq!(rig.change_key(key, with(&[other, id, id])).await, 200);
    let stored: Value = serde_json::from_str(&rig.permissions(key)).unwrap();
    assert_eq!(stored, with(&[id, other]), "sorted, and each once");
    let (later, _) = rig.new_key(None).await;
    let unknown = r#"{"logins":[1,2],"machines":null,"ofALaterVersion":1}"#;
    assert!(
        rig.app()
            .db
            .update_job_key(later, "later", unknown)
            .unwrap()
    );
    assert_eq!(rig.delete_login(id).await, 200);
    assert_eq!(rig.delete_login(id).await, 404);
    let left: Value = serde_json::from_str(&rig.permissions(key)).unwrap();
    assert_eq!(left, with(&[other]));
    let left: Value = serde_json::from_str(&rig.permissions(later)).unwrap();
    assert_eq!(
        left,
        json!({"logins": [2], "machines": null, "ofALaterVersion": 1})
    );
    assert_eq!(rig.delete_login(other).await, 200);
    // As a version from before logins reads it.
    assert_eq!(rig.permissions(key), r#"{"machines":null}"#);
    // A new one never gets the keys of an old one.
    assert!(rig.add_login("ghcr.io/example").await > other);

    let app = Extract(rig.app().clone());
    let body = json!({"username": "a", "password": "b"}).to_string();
    assert_eq!(
        answer(logins::replace(app, Path(id), body.into()).await)
            .await
            .0,
        404
    );
}

/// Something of Driftwatch's own fails between the variables and the agent. The job waits again, and isn't forgotten.
#[tokio::test]
async fn a_database_that_fails_at_the_start() {
    let rig = Rig::new().await;
    let first = rig.submit().await;
    let first_id = first.id().to_string();
    rig.until(&first_id, State::Running).await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    let db = &rig.app().db;
    db.execute("ALTER TABLE registry_logins RENAME TO away");
    rig.docker.end(&container(&first_id), 0);
    assert!(finish(first).await.1.success());
    let live = rig.app().jobs.get(&rig.row(&id).id).unwrap();
    let detail = || live.view.borrow().detail.clone();
    eventually("nothing was said about it", async || {
        detail().is_some_and(|d| d.contains("registry_logins"))
    })
    .await;
    db.execute("ALTER TABLE away RENAME TO registry_logins");
    rig.until(&id, State::Running).await;
    rig.docker.end(&container(&id), 0);
    assert!(finish(job).await.1.success());
}
