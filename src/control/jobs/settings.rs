//! Which machines accept jobs, how much a job may use there, and Driftwatch's LAN address, for the web UI.

use std::net::SocketAddr;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::json;

use super::limits::Limits;
use super::{MachineSettings, lan, run};
use crate::control::App;
use crate::control::api::ApiError;
use crate::control::machines::{Machine, Target};

type ApiResult<T> = Result<T, ApiError>;

async fn machine(app: &App, id: &str) -> ApiResult<std::sync::Arc<Machine>> {
    let machine = app.registry.get(id).await;
    machine.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "machine not found"))
}

/// `GET /api/machines/{id}/jobs`: whether it accepts jobs, and what its agent says about that.
pub async fn show(State(app): State<App>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    let machine = machine(&app, &id).await?;
    let (worker, problem) = match &machine.target {
        Target::Local(_) => (
            None,
            Some("only machines with an agent can run jobs".into()),
        ),
        Target::Remote(agent) => match run::overview(agent, app.jobs.times.agent).await {
            Ok(worker) => (
                Some(json!({
                    "arch": worker.arch, "cpus": worker.cpus, "memoryMb": worker.memory_mb,
                    "tests": worker.tests,
                })),
                worker.problem,
            ),
            Err(e) => (None, Some(e.to_string())),
        },
    };
    let MachineSettings {
        accepts,
        turn_on,
        turn_off,
        limits,
    } = app.db.job_machine(&id)?;
    Ok(Json(json!({
        "accepts": accepts,
        // Only means something with power control.
        "power": app.registry.power(&id).is_some(),
        "turnOn": turn_on,
        "turnOff": turn_off,
        // Otherwise a login doesn't keep it on.
        "hostData": app.db.expects_host(&id)?,
        "limits": limits,
        "worker": worker,
        "problem": problem,
    })))
}

/// What is left out stays as it is.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SaveBody {
    pub accepts: Option<bool>,
    pub turn_on: Option<bool>,
    pub turn_off: Option<bool>,
    /// All of them: one that isn't there is no limit.
    pub limits: Option<Limits>,
}

/// `PUT /api/machines/{id}/jobs`. Jobs that were accepted before go on, with what they asked for.
pub async fn save(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(b): Json<SaveBody>,
) -> ApiResult<impl IntoResponse> {
    if !matches!(machine(&app, &id).await?.target, Target::Remote(_)) {
        return Err(ApiError::bad_request(
            "only machines with an agent can run jobs",
        ));
    }
    let mut settings = app.db.job_machine(&id)?;
    if let Some(limits) = b.limits {
        limits.validate().map_err(ApiError::bad_request)?;
        settings.limits = limits;
    }
    settings.accepts = b.accepts.unwrap_or(settings.accepts);
    if (b.turn_on == Some(true) || b.turn_off == Some(true)) && app.registry.power(&id).is_none() {
        return Err(ApiError::bad_request(
            "set up power control for this machine first",
        ));
    }
    settings.turn_on = b.turn_on.unwrap_or(settings.turn_on);
    settings.turn_off = b.turn_off.unwrap_or(settings.turn_off);
    app.db.set_job_machine(&id, &settings)?;
    run::ensure(&app, &id);
    if let Some(accepts) = b.accepts {
        let does = if accepts {
            "accepts"
        } else {
            "no longer accepts"
        };
        tracing::info!("'{id}' {does} jobs");
    }
    if let Some(turn_on) = b.turn_on {
        let may = if turn_on { "may" } else { "may not" };
        tracing::info!("jobs {may} turn on '{id}'");
    }
    if let Some(turn_off) = b.turn_off {
        let is = if turn_off { "is" } else { "isn't" };
        tracing::info!("'{id}' {is} turned off after jobs that turned it on");
    }
    if b.limits.is_some() {
        tracing::info!("changed the limits for jobs on '{id}'");
    }
    let MachineSettings {
        accepts,
        turn_on,
        turn_off,
        limits,
    } = settings;
    Ok(Json(
        json!({ "accepts": accepts, "turnOn": turn_on, "turnOff": turn_off, "limits": limits }),
    ))
}

/// `GET /api/jobs/lan`: where agents reach Driftwatch on the LAN, checked now.
pub async fn lan(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    let set = lan::set_by_hand(&app)?;
    let (found, problem) = match lan::find(&app).await {
        Ok(way) => (Some(way.address), None),
        Err(e) => (None, Some(e)),
    };
    Ok(Json(
        json!({ "set": set, "address": found, "problem": problem }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanBody {
    /// `null`: find it in Docker's list again.
    pub address: Option<SocketAddr>,
}

/// `PUT /api/jobs/lan`: sets it by hand, if it works.
pub async fn set_lan(
    State(app): State<App>,
    Json(b): Json<LanBody>,
) -> ApiResult<impl IntoResponse> {
    if let Some(address) = b.address {
        lan::check(&app, address)
            .await
            .map_err(|e| ApiError::new(StatusCode::CONFLICT, e))?;
    }
    lan::set(&app, b.address)?;
    Ok(Json(json!({ "ok": true })))
}
