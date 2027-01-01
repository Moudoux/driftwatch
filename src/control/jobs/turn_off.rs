//! Turning a machine off again after its jobs. Whether that is allowed is in `power::after_jobs`. This knows since when the machine
//! has had no job, and tells the web UI what comes of that.
//!
//! It is only known in memory: after a restart of Driftwatch the time starts over, as it does for a machine that is away.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use axum::Json;
use axum::extract::State;
use axum::response::IntoResponse;
use serde::Serialize;
use tokio::time::Instant;

use crate::control::App;
use crate::control::api::ApiError;
use crate::control::db::now;
use crate::control::power::{self, Keep};

/// What happens to a machine that has no job. In none of the lists that MCP reads: a login is host data.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    machine: String,
    /// Unix seconds: it is turned off then.
    at: Option<i64>,
    /// Why it isn't.
    stays_on: Option<String>,
    /// A job turned it on.
    ours: bool,
}

#[derive(Default)]
pub struct Quiet {
    /// Since when each machine has been there without a job, after the start at this `turned_on_at`.
    since: Mutex<HashMap<String, (i64, Instant)>>,
    plans: Mutex<HashMap<String, Plan>>,
}

impl Quiet {
    /// It has a job, or isn't to be turned off.
    pub fn forget(&self, machine: &str) {
        self.since.lock().unwrap().remove(machine);
        self.plans.lock().unwrap().remove(machine);
    }

    fn since(&self, machine: &str, turned_on_at: i64) -> Instant {
        let mut all = self.since.lock().unwrap();
        let new = (turned_on_at, Instant::now());
        let known = all.entry(machine.into()).or_insert(new);
        if known.0 != turned_on_at {
            *known = new;
        }
        known.1
    }

    /// Returns whether it is another one than before.
    fn plan(&self, machine: &str, plan: Option<Plan>) -> bool {
        let mut all = self.plans.lock().unwrap();
        let before = match plan.clone() {
            Some(plan) => all.insert(machine.into(), plan),
            None => all.remove(machine),
        };
        before != plan
    }

    /// As if it had been without a job for so much longer. `false`: that isn't known yet.
    #[cfg(test)]
    pub fn age(&self, machine: &str, time: Duration) -> bool {
        let mut all = self.since.lock().unwrap();
        let known = all.get_mut(machine);
        known.is_some_and(|(_, since)| {
            *since = since.checked_sub(time).unwrap();
            true
        })
    }
}

/// Whether there is anything to look at, for a machine without a job.
pub(super) fn may(app: &App, machine: &str) -> Result<bool> {
    let may = app.db.job_machine(machine)?.turn_off && app.registry.power(machine).is_some();
    if !may {
        app.jobs.quiet.forget(machine);
    }
    Ok(may)
}

/// The machine has no job. `online`: it answers. Returns when to look again, if that is known.
pub(super) async fn look(app: &App, machine: &str, online: bool) -> Result<Option<Duration>> {
    if !may(app, machine)? {
        return Ok(None);
    }
    let quiet = &app.jobs.quiet;
    if !online {
        quiet.plan(machine, None);
        return Ok(None);
    }
    let since = match app.db.turned_on_at(machine)? {
        Some(on) => quiet.since(machine, on),
        None => Instant::now(),
    };
    // A job can come and end between two looks.
    let without_job = || {
        let end = app.db.last_job_end(machine)?.unwrap_or(0);
        let after = Duration::from_secs(now().saturating_sub(end).max(0) as u64);
        Ok(since.elapsed().min(after))
    };
    let keep = power::after_jobs(app, machine, app.jobs.times.turn_off, without_job).await?;
    let stays = |why: &str| (None, Some(why.to_string()));
    let mut failed = false;
    let (at, stays_on) = match &keep {
        None | Some(Keep::Away | Keep::NotWanted) => {
            quiet.plan(machine, None);
            return Ok(None);
        }
        Some(Keep::Wait(time)) => (Some(now() + time.as_secs() as i64), None),
        Some(Keep::NotOurs) => stays(
            "no job has turned it on this time, or somebody has used its power button here since",
        ),
        Some(Keep::DidNotStop) => stays(
            "it was asked to shut down after its jobs, but is still on. It isn't asked again, since that could turn it on",
        ),
        Some(Keep::StartUnknown) => stays("its agent doesn't say when it started"),
        Some(Keep::Login) => stays("somebody has logged in since a job turned it on"),
        Some(Keep::LoginsUnknown) => {
            stays("its host data can't be read, so somebody may have logged in")
        }
        Some(Keep::Failed(e)) => {
            failed = true;
            stays(&format!("it can't be turned off: {e:#}"))
        }
    };
    let plan = Plan {
        machine: machine.into(),
        at,
        stays_on,
        ours: !matches!(keep, Some(Keep::NotOurs)),
    };
    let new = quiet.plan(machine, Some(plan));
    // Only this is logged, without the reason, which has the button's address. MCP can read Driftwatch's log, and the other plans
    // can say that somebody has logged in.
    if failed && new {
        tracing::warn!("power: can't turn off {machine} after its jobs, see its page");
    }
    Ok(match keep {
        Some(Keep::Wait(time)) => Some(time),
        _ => None,
    })
}

/// `GET /api/jobs/turn-off`: the machines that are turned off soon, or stay on, and why.
pub async fn list(State(app): State<App>) -> Result<impl IntoResponse, ApiError> {
    let mut plans: Vec<Plan> = {
        let all = app.jobs.quiet.plans.lock().unwrap();
        all.values().cloned().collect()
    };
    // Something may have happened since the last look.
    plans.retain(|p| !app.jobs.has_open(&p.machine) && app.registry.phase(&p.machine).is_none());
    plans.sort_by(|a, b| a.machine.cmp(&b.machine));
    Ok(Json(plans))
}
