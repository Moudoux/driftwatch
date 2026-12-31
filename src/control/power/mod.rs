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
use super::machines::{LOCAL_ID, Presence};
use super::outbound::HttpClient;

type ApiResult<T> = Result<T, ApiError>;

/// How long a machine may take to start or shut down before it counts as
/// failed. Servers can spend minutes in their firmware.
const LIMIT: i64 = 10 * 60;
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
    pub fn after_poll(self, since: i64, online: bool, now: i64) -> Option<(Phase, i64)> {
        match (self, online) {
            (Phase::Starting | Phase::Off, true) => None,
            (Phase::Off, false) => Some((self, since)),
            (Phase::Stopping, false) => Some((Phase::Off, now)),
            (Phase::Starting, false) | (Phase::Stopping, true) => {
                (now - since < LIMIT).then_some((self, since))
            }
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

    async fn run(&self, http: &HttpClient, action: Action) -> anyhow::Result<()> {
        match self {
            Control::PowerButton(b) => b.run(http, action).await,
        }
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
            if updates.changed().await.is_err() {
                return;
            }
        }
    });
}

/// Why `action` shouldn't be done now, if so.
fn refusal(
    action: Action,
    presence: Presence,
    phase: Option<(Phase, i64)>,
    now: i64,
) -> Option<&'static str> {
    use Presence::*;
    let phase_is = |p: Phase| phase.is_some_and(|(q, _)| q == p);
    match (action, presence) {
        (Action::ForceOff, _) => None,
        (Action::On, Online) => Some("it is already on"),
        (Action::On, AgentAway) => Some(
            "it answers on the network, but its agent doesn't. It is on or still starting, so this could shut it down",
        ),
        (Action::On, Away) if phase_is(Phase::Starting) => Some("it is already starting"),
        (Action::On, Away)
            if phase_is(Phase::Stopping)
                || phase.is_some_and(|(p, at)| p == Phase::Off && now - at < SETTLE) =>
        {
            Some("it is still shutting down; try again in half a minute")
        }
        (Action::On, Away) => None,
        (Action::Off, Away) => {
            Some("it doesn't answer, so it may be off already, and this could turn it on")
        }
        (Action::Off, _) if phase_is(Phase::Stopping) => Some("it is already shutting down"),
        (Action::Off, AgentAway) if phase_is(Phase::Starting) => Some("it is still starting"),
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
            format!("{}: {why}", machine.name),
        ));
    }
    control
        .run(&app.power.http, action)
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    let phase = match action {
        Action::On => Phase::Starting,
        Action::Off | Action::ForceOff => Phase::Stopping,
    };
    app.registry.set_phase(id, phase, now());
    tracing::info!("power: {action:?} for {id}");
    Ok(())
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
        for (phase, online, after, want) in [
            (Starting, false, 60, Some((Starting, 1000))),
            (Starting, true, 60, None),
            // It never came: offline is news again.
            (Starting, false, LIMIT, None),
            (Stopping, true, 60, Some((Stopping, 1000))),
            (Stopping, false, 60, Some((Off, 1060))),
            // It never went down.
            (Stopping, true, LIMIT, None),
            (Off, false, 90 * 86_400, Some((Off, 1000))),
            // Someone turned it on by hand.
            (Off, true, 60, None),
        ] {
            assert_eq!(
                phase.after_poll(1000, online, 1000 + after),
                want,
                "{phase:?} {online} {after}"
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
        t.app.registry.set_phase("nas", Phase::Off, 1234);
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
