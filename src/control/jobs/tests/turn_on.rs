//! Turning the machine on for a job, with a fake power button. A wrong press would shut a real machine down, so every test counts
//! them.

use super::*;
use crate::control::power::fake_button::{FakeButton, PASSWORD};
use crate::control::power::{self, Action, LIMIT, Phase};

pub(super) const OFF: Option<(Phase, i64)> = Some((Phase::Off, 1000));
const AWAY: Duration = Duration::from_secs(600);

/// A machine with a power button that jobs may press. It is off, and nobody knows why.
async fn off() -> (Rig, FakeButton) {
    with_times(times()).await
}

async fn with_times(times: Times) -> (Rig, FakeButton) {
    let mut rig = Rig::with(times).await;
    let button = FakeButton::start().await;
    assert_eq!(rig.save(json!({"turnOn": true})).await, 400, "no button");
    rig.set_up_power(&button, PASSWORD).await;
    assert_eq!(rig.save(json!({"turnOn": true})).await, 200);
    rig.machine_goes_off().await;
    (rig, button)
}

impl Rig {
    pub(super) async fn set_up_power(&self, button: &FakeButton, password: &str) {
        let control = json!({"kind": "powerButton", "address": button.address, "username": "power", "password": password});
        let control = serde_json::from_value(control).unwrap();
        self.app().db.set_power_control(MACHINE, &control).unwrap();
        self.there(async |app| app.reload_machines().await.unwrap())
            .await;
    }

    pub(super) async fn move_machine(&self, address: &str) {
        let mut row = self.app().db.agent(MACHINE).unwrap().unwrap();
        row.address = address.into();
        self.app()
            .db
            .update_agent(&row.id, &row.name, &row.address, row.port)
            .unwrap();
        self.there(async |app| app.reload_machines().await.unwrap())
            .await;
        self.poll().await;
    }

    /// Nothing answers any more, not even with a refusal. The kernel says so at once for this address.
    pub(super) async fn machine_goes_off(&mut self) {
        self.kill_agent().await;
        self.move_machine("255.255.255.255").await;
    }

    pub(super) async fn machine_comes_on(&mut self) {
        self.start_agent().await;
        self.move_machine(&self.agent_at.ip().to_string()).await;
    }

    /// It is on, but only its network answers.
    pub(super) async fn only_its_agent_is_away(&self) {
        self.move_machine(&self.agent_at.ip().to_string()).await;
    }

    pub(super) async fn phase(&self, phase: Option<(Phase, i64)>) {
        self.there(async move |app| app.registry.set_phase(MACHINE, phase))
            .await;
        self.wake();
    }

    pub(super) fn away(&self, time: Duration) {
        self.app().registry.set_away(MACHINE, time);
        self.wake();
    }

    /// The last press is so long ago.
    pub(super) fn pressed_ago(&self, seconds: i64) {
        self.app().db.age_job_start(MACHINE, seconds);
        self.wake();
    }

    pub(super) fn wake(&self) {
        self.app().jobs.wake(MACHINE);
    }

    pub(super) async fn says(&self, job: &str, what: &str) {
        let mut last = Value::Null;
        let start = Instant::now();
        while !last["detail"].as_str().is_some_and(|d| d.contains(what)) {
            assert!(start.elapsed() < LONG, "never '{what}': {last}");
            sleep(Duration::from_millis(10)).await;
            last = self.one(job).await;
        }
    }

    pub(super) async fn act(&self, action: Action) -> u16 {
        self.there(async move |app| {
            let body: power::ActionBody = serde_json::from_value(json!({ "action": match action {
                Action::On => "on", Action::Off => "off", Action::ForceOff => "forceOff",
            }}))
            .unwrap();
            let done = power::act(Extract(app), Path(MACHINE.into()), Json(body)).await;
            done.into_response().status().as_u16()
        })
        .await
    }

    pub(super) fn start_is_stored(&self) -> bool {
        self.app().db.job_start(MACHINE).unwrap().is_some()
    }
}

/// Long enough for some more looks at the machine.
pub(super) async fn a_while() {
    sleep(Duration::from_millis(600)).await;
}

pub(super) async fn pressed(button: &FakeButton, times: usize) {
    let what = format!("not pressed {times} times");
    eventually(&what, async || button.presses().len() >= times).await;
    a_while().await;
    assert_eq!(button.presses(), vec!["/press"; times]);
}

pub(super) async fn runs_and_ends(rig: &Rig, job: Job) -> Vec<Event> {
    let id = job.id().to_string();
    rig.until(&id, State::Running).await;
    rig.docker.end(&container(&id), 0);
    let (events, exit) = finish(job).await;
    assert!(exit.success(), "{exit:?}");
    events
}

#[tokio::test]
async fn a_machine_that_was_turned_off_from_here() {
    let (mut rig, button) = off().await;
    rig.phase(OFF).await;
    let (job, second) = (rig.submit().await, rig.submit().await);
    let (id, second_id) = (job.id().to_string(), second.id().to_string());
    rig.says(&id, "turned on for a job").await;
    pressed(&button, 1).await;
    let list = rig.list(None, 200).await;
    let (first, next) = (&list["open"][0], &list["open"][1]);
    assert_eq!(first["state"], "startingMachine");
    assert_eq!(
        (&next["state"], &next["ahead"]),
        (&json!("queued"), &json!(1))
    );
    assert_eq!(next["detail"], "the machine is starting");
    // Only shown: the agent can't have it.
    assert_eq!(rig.row(&id).state, State::Queued);
    assert!(rig.row(&id).pressed && !rig.row(&second_id).pressed);
    assert_eq!(
        rig.app().registry.phase(MACHINE).unwrap().0,
        Phase::Starting
    );
    let on = rig
        .app()
        .db
        .turned_on_at(MACHINE)
        .unwrap()
        .expect("not stored");
    assert!((now() - on).abs() < 20);

    rig.machine_comes_on().await;
    let events = runs_and_ends(&rig, job).await;
    assert!(states(&events).contains(&State::StartingMachine));
    runs_and_ends(&rig, second).await;
    assert!(!rig.start_is_stored());
    // For turning it off again.
    assert_eq!(rig.app().db.turned_on_at(MACHINE).unwrap(), Some(on));
    assert_eq!(button.presses().len(), 1);
}

#[tokio::test]
async fn a_machine_that_is_just_away() {
    let (mut rig, button) = off().await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.says(&id, "once it has been away for 10 minutes").await;
    assert_eq!(rig.one(&id).await["state"], "queued");
    rig.away(AWAY - Duration::from_secs(20));
    a_while().await;
    assert!(button.presses().is_empty());

    // It answers on the network in between, so the time starts over.
    rig.only_its_agent_is_away().await;
    assert_eq!(rig.app().registry.away_for(MACHINE), None);
    rig.move_machine("255.255.255.255").await;
    assert!(rig.app().registry.away_for(MACHINE).unwrap() < LONG);
    // So it does with a new process.
    rig.away(AWAY - Duration::from_secs(20));
    rig.restart_control().await;
    rig.poll().await;
    rig.says(&id, "once it has been away for 10 minutes").await;
    assert!(button.presses().is_empty());

    rig.away(AWAY);
    pressed(&button, 1).await;
    rig.machine_comes_on().await;
    runs_and_ends(&rig, job).await;
}

/// Whatever else is known: then it is on.
#[tokio::test]
async fn never_while_it_answers_on_the_network() {
    let (rig, button) = off().await;
    rig.only_its_agent_is_away().await;
    rig.phase(Some((Phase::Off, now() - 60))).await;
    let job = rig.submit().await;
    rig.says(job.id(), "its agent doesn't").await;
    rig.phase(None).await;
    rig.away(AWAY * 2);
    a_while().await;
    rig.says(job.id(), "its agent doesn't").await;
    assert!(button.presses().is_empty());
}

#[tokio::test]
async fn a_machine_that_is_still_shutting_down() {
    let (rig, button) = off().await;
    rig.phase(Some((Phase::Off, now() - 2))).await;
    let job = rig.submit().await;
    rig.says(job.id(), "is shutting down").await;
    assert!(button.presses().is_empty());
    rig.phase(Some((Phase::Off, now() - 31))).await;
    pressed(&button, 1).await;
}

#[tokio::test]
async fn only_if_it_is_switched_on() {
    let (rig, button) = off().await;
    assert_eq!(rig.save(json!({"turnOn": false})).await, 200);
    rig.phase(OFF).await;
    let job = rig.submit().await;
    a_while().await;
    assert!(button.presses().is_empty());
    // Other changes leave it alone, and it wakes up the job that waits.
    assert_eq!(rig.save(json!({"turnOn": true})).await, 200);
    pressed(&button, 1).await;
    assert_eq!(rig.save(json!({"accepts": false})).await, 200);
    let settings = rig.app().db.job_machine(MACHINE).unwrap();
    assert!(settings.turn_on && !settings.accepts);
    // A new button has to be allowed again.
    assert!(rig.app().db.delete_power_control(MACHINE).unwrap());
    let settings = rig.app().db.job_machine(MACHINE).unwrap();
    assert!(!settings.turn_on && !settings.accepts);
    drop(job);
}

#[test]
fn settings_from_before_this_switch() {
    let old: super::super::MachineSettings = serde_json::from_str(r#"{"accepts":true}"#).unwrap();
    assert!(old.accepts && !old.turn_on);
    assert_eq!(serde_json::to_string(&old).unwrap(), r#"{"accepts":true}"#);
}

/// The one that pressed fails. The next one waits, and doesn't press until the machine was there.
#[tokio::test]
async fn a_machine_that_does_not_start() {
    let (mut rig, button) = off().await;
    rig.phase(OFF).await;
    let (job, second) = (rig.submit().await, rig.submit().await);
    pressed(&button, 1).await;
    rig.pressed_ago(LIMIT - 20);
    a_while().await;
    assert_eq!(rig.one(job.id()).await["state"], "startingMachine");
    rig.pressed_ago(20);
    let (_, exit) = finish(job).await;
    assert_eq!(
        (exit.state, exit.reason),
        (State::Failed, Some(Reason::MachineDidNotStart))
    );
    let id = second.id().to_string();
    rig.phase(OFF).await;
    rig.away(AWAY * 100);
    rig.says(&id, "didn't start the last time").await;
    rig.restart_control().await;
    rig.poll().await;
    rig.away(AWAY * 100);
    rig.says(&id, "didn't start the last time").await;
    assert_eq!(button.presses().len(), 1);

    // Once it was online, it may be turned on again. The job that waits starts, so it takes a third one for that.
    rig.machine_comes_on().await;
    runs_and_ends(&rig, second).await;
    eventually("it isn't forgotten", async || !rig.start_is_stored()).await;
    rig.machine_goes_off().await;
    rig.phase(OFF).await;
    let third = rig.submit().await;
    pressed(&button, 2).await;
    rig.machine_comes_on().await;
    runs_and_ends(&rig, third).await;
}

/// Nobody has a job then, and the machine accepts none.
#[tokio::test]
async fn being_seen_online_counts_without_a_job() {
    let (mut rig, button) = off().await;
    rig.phase(OFF).await;
    let job = rig.submit().await;
    pressed(&button, 1).await;
    rig.pressed_ago(LIMIT);
    finish(job).await;
    rig.accept(false).await;
    assert!(rig.start_is_stored());
    rig.machine_comes_on().await;
    eventually("it isn't forgotten", async || !rig.start_is_stored()).await;
}

#[tokio::test]
async fn somebody_presses_in_the_ui_after_a_failed_start() {
    let (rig, button) = off().await;
    rig.phase(OFF).await;
    let job = rig.submit().await;
    pressed(&button, 1).await;
    // The same lock and the same rules: the UI doesn't press now.
    assert_eq!(rig.act(Action::On).await, 409);
    rig.pressed_ago(LIMIT);
    finish(job).await;
    let second = rig.submit().await;
    rig.says(second.id(), "didn't start the last time").await;
    rig.phase(None).await;
    assert!(rig.app().db.turned_on_at(MACHINE).unwrap().is_some());
    assert_eq!(rig.act(Action::On).await, 200);
    // The machine is theirs now, and nothing presses meanwhile.
    assert_eq!(rig.app().db.turned_on_at(MACHINE).unwrap(), None);
    assert!(!rig.start_is_stored());
    rig.away(AWAY * 2);
    rig.says(second.id(), "turned on in the web UI").await;
    pressed(&button, 2).await;
    // It didn't help. Now a job may again.
    rig.phase(None).await;
    pressed(&button, 3).await;
    assert!(rig.row(second.id()).pressed);
}

#[tokio::test]
async fn somebody_cuts_the_power_while_it_starts() {
    let (rig, button) = off().await;
    rig.phase(OFF).await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    pressed(&button, 1).await;
    assert_eq!(rig.act(Action::ForceOff).await, 200);
    assert_eq!(rig.app().db.turned_on_at(MACHINE).unwrap(), None);
    // This job has had its press.
    rig.phase(OFF).await;
    rig.says(&id, "once already").await;
    assert_eq!(rig.one(&id).await["state"], "queued");
    a_while().await;
    assert_eq!(button.presses(), ["/press", "/force-off"]);
    // Another one hasn't, also with this one before it.
    let _second = rig.submit().await;
    eventually("it isn't turned on", async || button.presses().len() == 3).await;
}

/// The machine was there, but it is gone again before the job could start.
#[tokio::test]
async fn one_press_for_each_job() {
    let (rig, button) = off().await;
    rig.phase(OFF).await;
    let job = rig.submit().await;
    pressed(&button, 1).await;
    rig.app().db.end_job_start(MACHINE).unwrap();
    rig.phase(OFF).await;
    rig.says(job.id(), "once already").await;
    // It can still wait for somebody else's.
    pressed(&button, 1).await;
    let second = rig.submit().await;
    pressed(&button, 2).await;
    assert!(rig.row(second.id()).pressed);
}

/// With the answer lost, it may have pressed: that is never repeated, also after a restart.
#[tokio::test]
async fn a_press_without_an_answer() {
    let (mut rig, button) = off().await;
    button.hang(true);
    rig.phase(OFF).await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    eventually("not pressed", async || !button.presses().is_empty()).await;
    // Driftwatch ends right after the press, without knowing of it.
    rig.restart_control().await;
    button.hang(false);
    rig.poll().await;
    rig.says(&id, "turned on for a job").await;
    assert_eq!(
        rig.app().registry.phase(MACHINE).unwrap().0,
        Phase::Starting
    );
    assert!(rig.app().db.turned_on_at(MACHINE).unwrap().is_some());
    rig.away(AWAY * 2);
    pressed(&button, 1).await;
    // Also not by a second job, whatever the phase says.
    let second = rig.submit().await;
    rig.phase(OFF).await;
    pressed(&button, 1).await;
    rig.machine_comes_on().await;
    runs_and_ends(&rig, job).await;
    runs_and_ends(&rig, second).await;
}

#[tokio::test]
async fn a_press_without_an_answer_times_out() {
    let (rig, button) = off().await;
    button.hang(true);
    rig.phase(OFF).await;
    let job = rig.submit().await;
    rig.says(job.id(), "turned on for a job").await;
    pressed(&button, 1).await;
    rig.pressed_ago(LIMIT);
    let (_, exit) = finish(job).await;
    assert_eq!(exit.reason, Some(Reason::MachineDidNotStart));
    assert_eq!(button.presses().len(), 1);

    // In the UI too: then nobody knows, and no job presses after it.
    let (rig, button) = off().await;
    button.hang(true);
    rig.phase(OFF).await;
    assert_eq!(rig.act(Action::On).await, 502);
    button.hang(false);
    let job = rig.submit().await;
    rig.says(job.id(), "turned on in the web UI").await;
    rig.pressed_ago(LIMIT);
    rig.says(job.id(), "didn't start the last time").await;
    pressed(&button, 1).await;
}

/// Then surely nothing was pressed, and it is as if it hadn't tried.
#[tokio::test]
async fn a_button_that_refuses_the_login() {
    let (mut rig, button) = off().await;
    rig.set_up_power(&button, "wrong").await;
    rig.phase(OFF).await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    rig.says(&id, "user name and password").await;
    assert_eq!(rig.one(&id).await["state"], "queued");
    rig.restart_control().await;
    rig.poll().await;
    rig.says(&id, "user name and password").await;
    assert!(button.presses().is_empty());
    rig.set_up_power(&button, PASSWORD).await;
    pressed(&button, 1).await;
    rig.machine_comes_on().await;
    runs_and_ends(&rig, job).await;
}

#[tokio::test]
async fn a_restart_while_the_machine_starts() {
    let (mut rig, button) = off().await;
    rig.phase(OFF).await;
    let job = rig.submit().await;
    let id = job.id().to_string();
    pressed(&button, 1).await;
    let on = rig.app().db.turned_on_at(MACHINE).unwrap();
    rig.restart_control().await;
    rig.poll().await;
    rig.away(AWAY * 2);
    rig.says(&id, "turned on for a job").await;
    assert_eq!(rig.one(&id).await["state"], "startingMachine");
    assert_eq!(rig.app().db.turned_on_at(MACHINE).unwrap(), on);
    // Away until it is too late: it fails all the same.
    rig.kill_control().await;
    rig.control.it.app.app.db.age_job_start(MACHINE, LIMIT);
    rig.start_control().await;
    let (_, exit) = finish(job).await;
    assert_eq!(exit.reason, Some(Reason::MachineDidNotStart));
    assert_eq!(button.presses().len(), 1);
}

/// The machine starts all the same, for whoever comes next.
#[tokio::test]
async fn cancelled_while_the_machine_starts() {
    let (mut rig, button) = off().await;
    rig.phase(OFF).await;
    let job = rig.submit().await;
    pressed(&button, 1).await;
    job.cancel();
    assert_eq!(finish(job).await.1.state, State::Cancelled);
    let second = rig.submit().await;
    rig.says(second.id(), "turned on for a job").await;
    pressed(&button, 1).await;
    assert!(rig.app().db.turned_on_at(MACHINE).unwrap().is_some());
    rig.machine_comes_on().await;
    runs_and_ends(&rig, second).await;
}

#[tokio::test]
async fn a_submitter_that_leaves_while_the_machine_starts() {
    let (mut rig, button) = with_times(Times {
        away: Duration::from_secs(2),
        ..times()
    })
    .await;
    rig.phase(OFF).await;
    let it = ByHand::attach(&rig, None, by_hand()).await;
    pressed(&button, 1).await;
    drop(it);
    eventually("it isn't lost", async || {
        rig.list(None, 200).await["ended"][0]["outcome"]["state"] == "lost"
    })
    .await;
    rig.machine_comes_on().await;
    eventually("it isn't seen", async || !rig.start_is_stored()).await;
    assert!(rig.is_clean() && button.presses().len() == 1);
    assert!(rig.app().db.turned_on_at(MACHINE).unwrap().is_some());
}

/// Nobody would be there for it.
#[tokio::test]
async fn not_for_a_submitter_that_is_away() {
    let (rig, button) = off().await;
    let it = ByHand::attach(&rig, None, by_hand()).await;
    eventually("no job", async || {
        !rig.list(None, 9).await["open"][0].is_null()
    })
    .await;
    drop(it);
    eventually("it isn't away", async || {
        rig.list(None, 9).await["open"][0]["submitterAway"] == true
    })
    .await;
    rig.phase(OFF).await;
    a_while().await;
    assert!(button.presses().is_empty());
}

/// Its time goes on while the machine starts.
#[tokio::test]
async fn a_job_whose_time_is_over_while_the_machine_starts() {
    let (rig, button) = off().await;
    rig.phase(OFF).await;
    let job = rig.job().start_within(Duration::from_secs(2));
    let job = job.submit().await.unwrap();
    let (_, exit) = finish(job).await;
    assert_eq!(exit.reason, Some(Reason::StartTimeout));
    pressed(&button, 1).await;
    assert!(rig.start_is_stored());
}
