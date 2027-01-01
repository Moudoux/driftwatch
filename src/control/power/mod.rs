//! Power control: turning a machine on and off from the UI, behind the
//! session. Each kind of control is a variant of [`Control`] with a module of
//! its own; what it needs is set per machine:
//!
//! - `GET /machines/{id}/power`: the settings, without the password.
//!   `PUT`: checks and stores them. `DELETE`: no more power control.
//! - `POST /machines/{id}/power/action {action: on|off|forceOff}`.
//!
//! Whether a machine is on is what its agent says, asked again right before
//! acting: a power button does the same thing for "on" and "off". After an
//! action the machine is in a [`Phase`] until a poll shows it worked, or for
//! [`LIMIT`]; a machine in a phase is expected to be away, so nothing alerts.
//!
//! Jobs turn machines on too (`for_job`), by stricter rules: nobody looks at
//! the machine before such a press. What a job does is stored before the press,
//! so that a restart can't lead to a second one. They can turn it off again too
//! (`after_jobs`), but only a machine that a job turned on and nobody uses.
//!
//! MCP has none of this: it is read only.

mod button;

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::App;
use super::api::ApiError;
use super::db::now;
use super::machines::{HostReading, LOCAL_ID, Machine, Presence};
use super::notify::host::STILL_SECS;
use super::outbound::HttpClient;
use crate::hostwatch::HostReport;
use crate::jobs::JobId;

#[cfg(test)]
pub use button::tests as fake_button;

type ApiResult<T> = Result<T, ApiError>;

/// How long a machine may take to start or shut down before it counts as
/// failed. Servers can spend minutes in their firmware.
pub const LIMIT: i64 = 10 * 60;
/// How long a machine that wasn't turned off from here has to be away before a
/// job turns it on: it may be on, without its network.
const AWAY: Duration = Duration::from_secs(10 * 60);
/// The agent is gone before the power is: a press in between would be lost.
const SETTLE: i64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    On,
    /// Asks the operating system to shut down.
    Off,
    /// Cuts the power.
    ForceOff,
}

/// What Driftwatch did to a machine and waits for, or saw happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Starting,
    Stopping,
    /// Turned off from here, and away since.
    Off,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Starting => "starting",
            Phase::Stopping => "stopping",
            Phase::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Phase::Starting, Phase::Stopping, Phase::Off]
            .into_iter()
            .find(|p| p.name() == s)
    }

    /// The phase, and since when, after a poll at `now`.
    pub fn after_poll(self, since: i64, seen: Presence, now: i64) -> Option<(Phase, i64)> {
        let recent = (now - since < LIMIT).then_some((self, since));
        match (self, seen) {
            (Phase::Starting | Phase::Off, Presence::Online) => None,
            (Phase::Off, Presence::Away) => Some((self, since)),
            // While it shuts down, its agent is gone first. Later, somebody
            // has turned it on by hand.
            (Phase::Off, Presence::AgentAway) => recent,
            (Phase::Stopping, Presence::AgentAway | Presence::Away) => Some((Phase::Off, now)),
            (Phase::Starting, _) | (Phase::Stopping, Presence::Online) => recent,
        }
    }
}

/// What the machine list says about a machine's power control.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PowerView {
    pub kind: &'static str,
    pub phase: Option<Phase>,
    /// Unix seconds: when the phase began.
    pub since: Option<i64>,
}

/// A machine's power control with its credentials, as stored. Not `Debug`,
/// so it can't end up in a log.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Control {
    PowerButton(button::PowerButton),
}

/// The settings as the UI sends them.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Input {
    PowerButton(button::Input),
}

impl Input {
    fn complete(self, old: Option<Control>) -> Result<Control, String> {
        match self {
            Input::PowerButton(i) => {
                let old = old.map(|Control::PowerButton(b)| b);
                i.complete(old).map(Control::PowerButton)
            }
        }
    }
}

impl Control {
    pub fn kind(&self) -> &'static str {
        match self {
            Control::PowerButton(_) => "powerButton",
        }
    }

    /// For the browser: without credentials.
    fn public(&self) -> Value {
        match self {
            Control::PowerButton(b) => json!({
                "kind": self.kind(),
                "address": b.address,
                "username": b.username,
            }),
        }
    }

    /// That it answers and takes the credentials, without doing anything.
    async fn check(&self, http: &HttpClient) -> anyhow::Result<()> {
        match self {
            Control::PowerButton(b) => b.check(http).await,
        }
    }

    async fn run(&self, http: &HttpClient, action: Action) -> Result<(), NotDone> {
        match self {
            Control::PowerButton(b) => b.run(http, action).await,
        }
    }
}

/// Why an action failed, and whether it can be tried again.
#[derive(Debug)]
pub enum NotDone {
    /// Surely nothing happened.
    Nothing(anyhow::Error),
    /// It may have happened. Doing it again could do the opposite.
    Unknown(anyhow::Error),
}

impl NotDone {
    fn error(self) -> anyhow::Error {
        let (NotDone::Nothing(e) | NotDone::Unknown(e)) = self;
        e
    }
}

pub struct Power {
    http: HttpClient,
    /// One action at a time: the next one looks at the state again.
    busy: tokio::sync::Mutex<()>,
}

impl Power {
    pub fn new(tls: std::sync::Arc<rustls::ClientConfig>) -> Self {
        Power {
            // Small devices on the LAN have no https.
            http: HttpClient::new(tls, |_| true, Duration::from_secs(8)),
            busy: Default::default(),
        }
    }
}

/// Keeps the phases in the database, so a machine that was turned off isn't
/// reported as offline after a restart of the control server.
pub fn spawn(app: App) {
    let mut updates = app.registry.updates();
    tokio::spawn(async move {
        loop {
            for (id, phase) in app.registry.phases() {
                if let Err(e) = app.db.save_power_phase(&id, phase) {
                    tracing::error!("couldn't store the power state of {id}: {e:#}");
                }
            }
            if let Err(e) = starts_that_worked(&app).await {
                tracing::error!("couldn't store that a machine has started: {e:#}");
            }
            if updates.changed().await.is_err() {
                return;
            }
        }
    });
}

/// Jobs may turn a machine on again once it has been seen online.
async fn starts_that_worked(app: &App) -> anyhow::Result<()> {
    for id in app.db.job_starts()? {
        if app.registry.status(&id).await.online {
            app.db.end_job_start(&id)?;
        }
    }
    Ok(())
}

/// Why an action shouldn't be done now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    AlreadyOn,
    /// Its agent doesn't answer, but it does.
    AgentAway,
    AlreadyStarting,
    StillStopping,
    MaybeOff,
    AlreadyStopping,
    StillStarting,
}

impl Refusal {
    fn text(self) -> &'static str {
        match self {
            Refusal::AlreadyOn => "it is already on",
            Refusal::AgentAway => {
                "it answers on the network, but its agent doesn't. It is on or still starting, so this could shut it down"
            }
            Refusal::AlreadyStarting => "it is already starting",
            Refusal::StillStopping => "it is still shutting down; try again in half a minute",
            Refusal::MaybeOff => {
                "it doesn't answer, so it may be off already, and this could turn it on"
            }
            Refusal::AlreadyStopping => "it is already shutting down",
            Refusal::StillStarting => "it is still starting",
        }
    }
}

fn refusal(
    action: Action,
    presence: Presence,
    phase: Option<(Phase, i64)>,
    now: i64,
) -> Option<Refusal> {
    use Presence::*;
    let phase_is = |p: Phase| phase.is_some_and(|(q, _)| q == p);
    match (action, presence) {
        (Action::ForceOff, _) => None,
        (Action::On, Online) => Some(Refusal::AlreadyOn),
        (Action::On, AgentAway) => Some(Refusal::AgentAway),
        (Action::On, Away) if phase_is(Phase::Starting) => Some(Refusal::AlreadyStarting),
        (Action::On, Away)
            if phase_is(Phase::Stopping)
                || phase.is_some_and(|(p, at)| p == Phase::Off && now - at < SETTLE) =>
        {
            Some(Refusal::StillStopping)
        }
        (Action::On, Away) => None,
        (Action::Off, Away) => Some(Refusal::MaybeOff),
        (Action::Off, _) if phase_is(Phase::Stopping) => Some(Refusal::AlreadyStopping),
        (Action::Off, AgentAway) if phase_is(Phase::Starting) => Some(Refusal::StillStarting),
        (Action::Off, _) => None,
    }
}

fn not_set_up() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "power control isn't set up for this machine",
    )
}

fn check_agent(app: &App, id: &str) -> ApiResult<()> {
    if id == LOCAL_ID {
        return Err(ApiError::bad_request(
            "Driftwatch runs on this machine, so it can't turn it off and on",
        ));
    }
    match app.db.agent(id)? {
        Some(_) => Ok(()),
        None => Err(ApiError::new(StatusCode::NOT_FOUND, "machine not found")),
    }
}

pub async fn show(State(app): State<App>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    Ok(Json(app.db.power_control(&id)?.map(|c| c.public())))
}

pub async fn save(
    State(app): State<App>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<impl IntoResponse> {
    check_agent(&app, &id)?;
    // No serde message: it could quote the password.
    let input: Input = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("these aren't power control settings"))?;
    let control = input
        .complete(app.db.power_control(&id)?)
        .map_err(ApiError::bad_request)?;
    control
        .check(&app.power.http)
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    app.db.set_power_control(&id, &control)?;
    app.reload_machines().await?;
    tracing::info!("set up power control for {id}");
    Ok(Json(control.public()))
}

pub async fn remove(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    if !app.db.delete_power_control(&id)? {
        return Err(not_set_up());
    }
    app.reload_machines().await?;
    tracing::info!("removed power control for {id}");
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionBody {
    action: Action,
}

pub async fn act(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(b): Json<ActionBody>,
) -> ApiResult<impl IntoResponse> {
    // In a task of its own, so a browser that goes away can't stop it between
    // the press and remembering it.
    tokio::spawn(async move { run(&app, &id, b.action).await })
        .await
        .map_err(ApiError::internal)??;
    Ok(Json(json!({ "ok": true })))
}

async fn run(app: &App, id: &str, action: Action) -> ApiResult<()> {
    let _one = app.power.busy.lock().await;
    let control = app.db.power_control(id)?.ok_or_else(not_set_up)?;
    let machine = app.registry.get(id).await.ok_or_else(not_set_up)?;
    let presence = machine.presence().await;
    if let Some(why) = refusal(action, presence, app.registry.phase(id), now()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("{}: {}", machine.name, why.text()),
        ));
    }
    let done = control.run(&app.power.http, action).await;
    let phase = match action {
        Action::On => Phase::Starting,
        Action::Off | Action::ForceOff => Phase::Stopping,
    };
    let at = now();
    // Whoever presses here takes over from jobs.
    let stored = match &done {
        Ok(()) => {
            app.registry.set_phase(id, Some((phase, at)));
            app.db.turned_by_hand(id, Some((phase, at)), at)
        }
        Err(NotDone::Unknown(_)) => app.db.turned_by_hand(id, None, at),
        Err(NotDone::Nothing(_)) => Ok(()),
    };
    if let Err(e) = stored {
        tracing::error!("couldn't store the power state of {id}: {e:#}");
    }
    app.jobs.wake(id);
    done.map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{:#}", e.error())))?;
    tracing::info!("power: {action:?} for {id}");
    Ok(())
}

/// Why a job doesn't turn its machine on now.
#[derive(Debug)]
pub enum Wait {
    /// It answers after all.
    Online,
    AgentAway,
    Starting,
    Stopping,
    /// It wasn't there in time after the last press.
    DidNotStart,
    /// It may be on: Driftwatch didn't turn it off, and it isn't away for long.
    MaybeOn,
    /// Nobody waits for it any more, or it was switched off.
    NotWanted,
    /// Surely nothing was pressed.
    Failed(anyhow::Error),
}

/// What a job has to wait for before it may turn its machine on, if anything.
/// `away`: how long it has been without a break. `start`: when a job pressed,
/// if the machine wasn't seen since.
fn wait(
    presence: Presence,
    phase: Option<(Phase, i64)>,
    away: Option<Duration>,
    start: Option<i64>,
    now: i64,
) -> Option<Wait> {
    if let Some(at) = start {
        let recent = now - at < LIMIT;
        return Some(if recent {
            Wait::Starting
        } else {
            Wait::DidNotStart
        });
    }
    match refusal(Action::On, presence, phase, now) {
        None => {}
        Some(Refusal::AlreadyOn) => return Some(Wait::Online),
        Some(Refusal::AlreadyStarting) => return Some(Wait::Starting),
        Some(Refusal::StillStopping) => return Some(Wait::Stopping),
        // The others aren't about turning on.
        Some(_) => return Some(Wait::AgentAway),
    }
    let ours = phase.is_some_and(|(p, _)| p == Phase::Off);
    (!ours && away.is_none_or(|a| a < AWAY)).then_some(Wait::MaybeOn)
}

/// Whether somebody has turned it on a moment ago, and it isn't there yet.
pub fn is_starting(app: &App, id: &str) -> anyhow::Result<bool> {
    let start = app.db.job_start(id)?.map(|s| s.at);
    let why = wait(Presence::Away, app.registry.phase(id), None, start, now());
    Ok(matches!(why, Some(Wait::Starting)))
}

/// Turns a machine on for a job that waits for it, or says why not. `wanted`:
/// whether it still does, asked right before the press. Whatever happens, this
/// job never presses again, unless this one surely did nothing.
pub async fn for_job(
    app: &App,
    id: &str,
    job: &JobId,
    wanted: impl Fn() -> bool,
) -> Result<(), Wait> {
    let failed = Wait::Failed;
    let look = |presence| {
        let start = app.db.job_start(id).map_err(failed)?;
        let (phase, away) = (app.registry.phase(id), app.registry.away_for(id));
        match wait(presence, phase, away, start.map(|s| s.at), now()) {
            Some(why) => Err(why),
            None => Ok(phase),
        }
    };
    // Asking the machine takes long while it is off, so first whatever else is in the way.
    look(Presence::Away)?;
    let _one = app.power.busy.lock().await;
    let machine = app.registry.get(id).await.ok_or(Wait::NotWanted)?;
    let phase = look(machine.presence().await)?;
    let control = app.db.power_control(id).map_err(failed)?;
    let control = control.ok_or(Wait::NotWanted)?;
    if !wanted() || !app.db.job_machine(id).map_err(failed)?.turn_on {
        return Err(Wait::NotWanted);
    }

    let at = now();
    app.registry.set_phase(id, Some((Phase::Starting, at)));
    let before = match app.db.begin_job_start(id, job, at) {
        Ok(Some(before)) => before,
        other => {
            app.registry.set_phase(id, phase);
            return Err(other.map_or_else(failed, |_| Wait::NotWanted));
        }
    };
    match control.run(&app.power.http, Action::On).await {
        Ok(()) => tracing::info!("power: turned on {id} for job {job}"),
        // It counts as a press.
        Err(NotDone::Unknown(e)) => tracing::warn!("power: turning on {id} for job {job}: {e:#}"),
        Err(NotDone::Nothing(e)) => {
            app.registry.set_phase(id, phase);
            app.db
                .undo_job_start(id, job, before, phase)
                .map_err(failed)?;
            return Err(Wait::Failed(e));
        }
    }
    Ok(())
}

/// What is known about logins since a job turned the machine on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Logins {
    /// It has no host data, so nobody can know.
    NotWatched,
    Nobody,
    Somebody,
    /// It should have host data, but that can't be read, or is old.
    Unknown,
}

/// Why a machine isn't turned off after its jobs.
#[derive(Debug)]
pub enum Keep {
    /// No job has turned it on this time, or somebody has pressed in the UI since.
    NotOurs,
    /// It was asked to shut down after its jobs already. Another press could turn it on again.
    DidNotStop,
    /// Nobody knows when it started, so somebody else may have done that.
    StartUnknown,
    Login,
    LoginsUnknown,
    /// Only for so long.
    Wait(Duration),
    /// It doesn't answer.
    Away,
    /// A job has come, somebody was faster, or it was switched off.
    NotWanted,
    /// Surely nothing was pressed.
    Failed(anyhow::Error),
}

/// What keeps a machine on that has no job, if anything. `on`: when a job turned it on. `stopped`: it was turned off after that
/// once. `booted`: when it started. `quiet`: how long it has been there without a job, which has to be `wait`.
fn keep(
    on: Option<i64>,
    stopped: bool,
    booted: Option<i64>,
    logins: Logins,
    quiet: Duration,
    wait: Duration,
) -> Option<Keep> {
    let Some(on) = on else {
        return Some(Keep::NotOurs);
    };
    let Some(booted) = booted else {
        return Some(Keep::StartUnknown);
    };
    if !(on..=on + LIMIT).contains(&booted) {
        return Some(Keep::NotOurs);
    }
    if stopped {
        return Some(Keep::DidNotStop);
    }
    match logins {
        Logins::NotWatched | Logins::Nobody => {}
        Logins::Somebody => return Some(Keep::Login),
        Logins::Unknown => return Some(Keep::LoginsUnknown),
    }
    (quiet < wait).then(|| Keep::Wait(wait - quiet))
}

/// Asks the machine now. What it says is never logged: MCP can read that.
async fn logins(app: &App, machine: &Machine, since: i64) -> anyhow::Result<Logins> {
    let id = &machine.id;
    let reading = machine.host(None).await;
    // After the question: a poll may have stored some meanwhile.
    if app.db.login_since(id, since)? {
        return Ok(Logins::Somebody);
    }
    let expected = app.db.expects_host(id)?;
    Ok(match reading {
        HostReading::Report(HostReport::Ok(data)) => {
            let is_login = |kind: &str| matches!(kind, "login" | "console_login");
            // Without a time, it may be from now.
            let recent = |at: i64| at <= 0 || at >= since;
            let moves = app
                .registry
                .host(id)
                .is_some_and(|h| h.still.as_secs() < STILL_SECS);
            if data
                .events
                .iter()
                .any(|e| is_login(&e.kind) && recent(e.at))
            {
                Logins::Somebody
            } else if moves {
                Logins::Nobody
            } else {
                // The file is there, but nobody writes it any more.
                Logins::Unknown
            }
        }
        HostReading::OldAgent | HostReading::Report(HostReport::NotSetUp) if !expected => {
            Logins::NotWatched
        }
        _ => Logins::Unknown,
    })
}

/// Turns a machine off that a job has turned on, or says why not. `quiet`: how long it has been there without a job. `None`: it
/// was pressed, or may have been. That happens once at most for each time that a job turned the machine on.
pub async fn after_jobs(
    app: &App,
    id: &str,
    wait: Duration,
    quiet: impl Fn() -> anyhow::Result<Duration>,
) -> anyhow::Result<Option<Keep>> {
    let Some(machine) = app.registry.get(id).await else {
        return Ok(Some(Keep::NotWanted));
    };
    let look = async || {
        let on = app.db.turned_on_at(id)?;
        let Some(since) = on else {
            return Ok((0, Some(Keep::NotOurs)));
        };
        let Ok(sample) = machine.host_sample().await else {
            return Ok((since, Some(Keep::Away)));
        };
        let logins = logins(app, &machine, since).await?;
        let stopped = app.db.job_stopped(id, since)?;
        let keep = keep(on, stopped, sample.host.booted_at, logins, quiet()?, wait);
        anyhow::Ok((since, keep))
    };
    if let (_, Some(keep)) = look().await? {
        return Ok(Some(keep));
    }
    let _one = app.power.busy.lock().await;
    let presence = machine.presence().await;
    let phase = app.registry.phase(id);
    // Stricter than the UI: without its agent, nobody knows what it does.
    if presence != Presence::Online {
        return Ok(Some(Keep::Away));
    }
    if refusal(Action::Off, presence, phase, now()).is_some() {
        return Ok(Some(Keep::NotWanted));
    }
    // Again, and last: everything can have changed while another action ran.
    let (on, keep) = look().await?;
    if keep.is_some() {
        return Ok(keep);
    }
    let Some(control) = app.db.power_control(id)? else {
        return Ok(Some(Keep::NotWanted));
    };
    if !app.db.job_machine(id)?.turn_off {
        return Ok(Some(Keep::NotWanted));
    }

    let at = now();
    app.registry.set_phase(id, Some((Phase::Stopping, at)));
    match app.db.begin_job_stop(id, on, at) {
        Ok(true) => {}
        other => {
            app.registry.set_phase(id, phase);
            return other.map(|_| Some(Keep::NotWanted));
        }
    }
    match control.run(&app.power.http, Action::Off).await {
        Ok(()) => tracing::info!("power: turned off {id} after its jobs"),
        // It counts as a press.
        Err(NotDone::Unknown(e)) => {
            tracing::warn!("power: turning off {id} after its jobs: {e:#}");
        }
        Err(NotDone::Nothing(e)) => {
            app.registry.set_phase(id, phase);
            app.db.undo_job_stop(id, phase)?;
            return Ok(Some(Keep::Failed(e)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::button::tests::{FakeButton, PASSWORD};
    use super::*;
    use crate::control::testing;

    #[test]
    fn phases() {
        use Phase::*;
        use Presence::{AgentAway, Away, Online};
        for (phase, seen, after, want) in [
            (Starting, Away, 60, Some((Starting, 1000))),
            (Starting, AgentAway, 60, Some((Starting, 1000))),
            (Starting, Online, 60, None),
            // It never came: offline is news again.
            (Starting, Away, LIMIT, None),
            (Stopping, Online, 60, Some((Stopping, 1000))),
            (Stopping, Away, 60, Some((Off, 1060))),
            (Stopping, AgentAway, 60, Some((Off, 1060))),
            // It never went down.
            (Stopping, Online, LIMIT, None),
            (Off, Away, 90 * 86_400, Some((Off, 1000))),
            // Its agent is gone before the rest is.
            (Off, AgentAway, 60, Some((Off, 1000))),
            // Someone turned it on by hand.
            (Off, AgentAway, LIMIT, None),
            (Off, Online, 60, None),
        ] {
            assert_eq!(
                phase.after_poll(1000, seen, 1000 + after),
                want,
                "{phase:?} {seen:?} {after}"
            );
            assert_eq!(Phase::parse(phase.name()), Some(phase));
        }
    }

    /// A press must never do the opposite of what was asked.
    #[test]
    fn refusals() {
        use Presence::*;
        let no = |a, p, phase: Option<(Phase, i64)>| refusal(a, p, phase, 1000).is_some();
        assert!(no(Action::On, Online, None));
        assert!(no(Action::On, AgentAway, None));
        assert!(!no(Action::On, Away, None));
        assert!(no(Action::On, Away, Some((Phase::Starting, 900))));
        assert!(no(Action::On, Away, Some((Phase::Stopping, 900))));
        assert!(no(Action::On, Away, Some((Phase::Off, 990))));
        assert!(!no(Action::On, Away, Some((Phase::Off, 900))));

        assert!(no(Action::Off, Away, None));
        assert!(!no(Action::Off, Online, None));
        assert!(!no(Action::Off, AgentAway, None));
        assert!(no(Action::Off, Online, Some((Phase::Stopping, 900))));
        assert!(no(Action::Off, AgentAway, Some((Phase::Starting, 900))));
        for p in [Online, AgentAway, Away] {
            assert!(!no(Action::ForceOff, p, Some((Phase::Stopping, 900))));
        }
    }

    /// The same for jobs, which are stricter.
    #[test]
    fn what_jobs_wait_for() {
        use Presence::*;
        let long = Some(AWAY);
        let short = Some(AWAY - Duration::from_secs(1));
        let phase = |p, ago| Some((p, 10_000 - ago));
        let says = |presence, phase, away, start: Option<i64>| {
            let start = start.map(|ago| 10_000 - ago);
            match wait(presence, phase, away, start, 10_000) {
                None => "press".to_string(),
                Some(w) => format!("{w:?}"),
            }
        };
        for (presence, phase, away, start, want) in [
            // Turned off from here: at once, but not before it is down.
            (Away, phase(Phase::Off, SETTLE), None, None, "press"),
            (Away, phase(Phase::Off, SETTLE - 1), long, None, "Stopping"),
            (Away, phase(Phase::Stopping, 60), long, None, "Stopping"),
            // By somebody else, or not at all: only after a while.
            (Away, None, None, None, "MaybeOn"),
            (Away, None, short, None, "MaybeOn"),
            (Away, None, long, None, "press"),
            // Somebody has pressed in the UI.
            (Away, phase(Phase::Starting, 60), long, None, "Starting"),
            // It is on, whatever else is known.
            (Online, None, long, None, "Online"),
            (Online, phase(Phase::Off, 900), long, None, "Online"),
            (AgentAway, None, long, None, "AgentAway"),
            (AgentAway, phase(Phase::Off, 900), long, None, "AgentAway"),
            // A job has pressed. Nothing else counts until it is seen.
            (Away, None, long, Some(0), "Starting"),
            (Away, None, long, Some(LIMIT - 1), "Starting"),
            (Away, None, long, Some(LIMIT), "DidNotStart"),
            (
                Away,
                phase(Phase::Off, 900),
                long,
                Some(90 * 86_400),
                "DidNotStart",
            ),
        ] {
            let what = format!("{presence:?} {phase:?} {away:?} {start:?}");
            assert_eq!(says(presence, phase, away, start), want, "{what}");
        }
    }

    /// Everything has to be right at once.
    #[test]
    fn what_keeps_a_machine_on() {
        use Logins::*;
        const ON: i64 = 10_000;
        let wait = Duration::from_secs(600);
        let (long, short) = (wait, wait - Duration::from_secs(1));
        let on = Some(ON);
        let booted = |after: i64| Some(ON + after);
        for (on, stopped, booted, logins, quiet, want) in [
            (on, false, booted(20), Nobody, long, "press"),
            (on, false, booted(20), NotWatched, long, "press"),
            (on, false, booted(20), Nobody, short, "Wait(1s)"),
            (on, false, booted(20), Nobody, Duration::ZERO, "Wait(600s)"),
            // The start has to be the one that the job made.
            (on, false, booted(0), Nobody, long, "press"),
            (on, false, booted(LIMIT), Nobody, long, "press"),
            (on, false, booted(LIMIT + 1), Nobody, long, "NotOurs"),
            (on, false, booted(-1), Nobody, long, "NotOurs"),
            (on, false, None, Nobody, long, "StartUnknown"),
            (None, false, booted(20), Nobody, long, "NotOurs"),
            (None, true, None, Somebody, long, "NotOurs"),
            // Somebody uses it, or may.
            (on, false, booted(20), Somebody, long, "Login"),
            (on, false, booted(20), Unknown, long, "LoginsUnknown"),
            // That is said at once, not after the 10 minutes.
            (on, false, booted(20), Somebody, short, "Login"),
            // It had its press.
            (on, true, booted(20), Nobody, long, "DidNotStop"),
            (on, true, booted(20), Somebody, short, "DidNotStop"),
            (on, true, booted(LIMIT + 1), Nobody, long, "NotOurs"),
        ] {
            let got = keep(on, stopped, booted, logins, quiet, wait);
            let got = got.map_or("press".into(), |k| format!("{k:?}"));
            assert_eq!(
                got, want,
                "{on:?} {stopped} {booted:?} {logins:?} {quiet:?}"
            );
        }
    }

    async fn body(r: ApiResult<impl IntoResponse>) -> (StatusCode, Value) {
        let r = match r {
            Ok(r) => r.into_response(),
            Err(e) => e.into_response(),
        };
        let status = r.status();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    async fn put(app: &App, id: &str, v: Value) -> (StatusCode, Value) {
        body(
            save(
                State(app.clone()),
                Path(id.into()),
                Bytes::from(v.to_string()),
            )
            .await,
        )
        .await
    }

    async fn action(app: &App, id: &str, action: Action) -> (StatusCode, Value) {
        body(
            act(
                State(app.clone()),
                Path(id.into()),
                Json(ActionBody { action }),
            )
            .await,
        )
        .await
    }

    fn settings(address: &str, password: Option<&str>) -> Value {
        json!({ "kind": "powerButton", "address": address, "username": "power", "password": password })
    }

    #[tokio::test]
    async fn setting_up_and_pressing() {
        let button = FakeButton::start().await;
        let t = testing::app(None).await;
        let app = &t.app;
        let on = settings(&button.address, Some(PASSWORD));

        assert_eq!(put(app, LOCAL_ID, on.clone()).await.0, 400);
        assert_eq!(put(app, "nope", on.clone()).await.0, 404);
        assert_eq!(action(app, "nas", Action::On).await.0, 404);
        // A wrong password isn't stored, nor quoted.
        let (status, v) = put(app, "nas", settings(&button.address, Some("wrong-one"))).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(!v.to_string().contains("wrong-one"), "{v}");
        let (status, v) = put(app, "nas", json!({ "kind": "x", "password": PASSWORD })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!v.to_string().contains(PASSWORD), "{v}");
        assert!(app.db.power_control("nas").unwrap().is_none());

        let (status, v) = put(app, "nas", on).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert!(button.presses().is_empty(), "the check pressed");
        let shown = body(show(State(app.clone()), Path("nas".into())).await).await;
        assert_eq!(shown.1, v);
        let list = serde_json::to_string(&app.registry.views().await).unwrap();
        assert!(list.contains("powerButton"));
        for s in [v.to_string(), list] {
            assert!(!s.contains(PASSWORD) && !s.contains("password"), "{s}");
        }

        // The password is kept, but only for the same address.
        assert_eq!(
            put(app, "nas", settings(&button.address, None)).await.0,
            200
        );
        let other = FakeButton::start().await;
        assert_eq!(put(app, "nas", settings(&other.address, None)).await.0, 400);

        // Nothing listens at the test machines' address, so the host refuses
        // the connection: it is on, but its agent is away.
        let (status, v) = action(app, "nas", Action::On).await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert!(button.presses().is_empty());
        assert_eq!(action(app, "nas", Action::Off).await.0, 200);
        assert_eq!(button.presses(), ["/press"]);
        assert_eq!(app.registry.phase("nas").unwrap().0, Phase::Stopping);
        assert_eq!(action(app, "nas", Action::Off).await.0, 409);
        assert_eq!(action(app, "nas", Action::ForceOff).await.0, 200);
        assert_eq!(button.presses(), ["/press", "/force-off"]);

        assert!(remove(State(app.clone()), Path("nas".into())).await.is_ok());
        assert!(app.registry.phase("nas").is_none());
        assert_eq!(action(app, "nas", Action::ForceOff).await.0, 404);
    }

    #[tokio::test]
    async fn phases_survive_a_restart() {
        let button = FakeButton::start().await;
        let t = testing::app(None).await;
        let on = settings(&button.address, Some(PASSWORD));
        assert_eq!(put(&t.app, "nas", on).await.0, 200);
        t.app.registry.set_phase("nas", Some((Phase::Off, 1234)));
        // A reload of the list keeps what is newer than the database.
        t.app.reload_machines().await.unwrap();
        assert_eq!(t.app.registry.phase("nas"), Some((Phase::Off, 1234)));
        for (id, phase) in t.app.registry.phases() {
            t.app.db.save_power_phase(&id, phase).unwrap();
        }
        let t2 = testing::restarted(&t, None).await;
        assert_eq!(t2.app.registry.phase("nas"), Some((Phase::Off, 1234)));
        assert!(t2.app.db.delete_agent("nas").unwrap());
        assert!(t2.app.db.power_control("nas").unwrap().is_none());
    }
}
