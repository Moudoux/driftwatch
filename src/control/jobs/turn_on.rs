//! Turning a machine on for a job that waits for it. When that is allowed is in `power::for_job`. This says which job does it,
//! what the jobs see meanwhile, and when one has failed.

use std::sync::Arc;

use anyhow::Result;
use driftwatch_proto::{Reason, State};

use super::{Live, Outcome, decide};
use crate::control::App;
use crate::control::db::now;
use crate::control::power::{self, LIMIT, Phase, Wait};

/// Why the jobs of a machine wait.
#[derive(Default)]
pub(super) struct Why {
    /// For all of them. `None`: nothing is wrong with the machine.
    pub detail: Option<String>,
    /// The machine is starting, and this is who started it. The first job says so, the others wait for that one too.
    pub starting: Option<&'static str>,
}

impl Why {
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: Some(detail.into()),
            starting: None,
        }
    }
}

/// While it shuts down, its agent may still answer. A job that starts then would be lost.
pub(super) fn shutting_down(app: &App, machine: &str) -> Result<Option<Why>> {
    if !matches!(app.registry.phase(machine), Some((Phase::Stopping, _))) {
        return Ok(None);
    }
    let on_again = app.db.job_machine(machine)?.turn_on;
    Ok(Some(Why::new(if on_again {
        STOPPING
    } else {
        "the machine is shutting down"
    })))
}

const STOPPING: &str = "the machine is shutting down, and is turned on after that";

const ALREADY_ON: &str =
    "it was turned on for this job once already, and that is the most a job may do";

/// The machine doesn't answer, with this error. `waiting`: its jobs that wait, oldest first, and whether each has turned it on
/// before. Returns what they wait for, or `None` if that should be looked at again at once.
pub(super) async fn try_it(
    app: &App,
    machine: &str,
    waiting: &[(Arc<Live>, bool)],
    silent: &str,
) -> Result<Option<Why>> {
    let start = app.db.job_start(machine)?;
    if let Some(start) = start.filter(|s| now() - s.at >= LIMIT) {
        let its = waiting
            .iter()
            .find(|(j, _)| start.job == Some(j.id.to_string()) && j.outcome().is_none());
        if let Some((job, _)) = its {
            let message = format!(
                "the machine didn't answer within {} minutes after it was turned on: {silent}",
                LIMIT / 60
            );
            let failed = Outcome::failed(State::Failed, Reason::MachineDidNotStart, message);
            decide(app, job, failed);
            return Ok(None);
        }
    }
    let there = |j: &Live| j.is_attached() && j.outcome().is_none();
    let there_now: Vec<_> = waiting.iter().filter(|w| there(&w.0)).collect();
    if there_now.is_empty() {
        return Ok(Some(Why::new(silent)));
    }
    let may = app.db.job_machine(machine)?.turn_on && app.registry.power(machine).is_some();
    let wait = match there_now.iter().find(|w| !w.1) {
        Some((job, _)) if may => match power::for_job(app, machine, &job.id, || there(job)).await {
            Ok(()) => Wait::Starting,
            Err(wait) => wait,
        },
        // Somebody else may have turned it on, or this job before.
        next => match power::is_starting(app, machine)? {
            true => Wait::Starting,
            false if may && next.is_none() => return Ok(Some(Why::new(ALREADY_ON))),
            false => return Ok(Some(Why::new(silent))),
        },
    };
    Ok(Some(match wait {
        Wait::Starting => Why {
            detail: Some("the machine is starting".into()),
            starting: Some(match app.db.job_start(machine)?.map(|s| s.job) {
                Some(Some(_)) => "turned on for a job",
                _ => "turned on in the web UI",
            }),
        },
        Wait::Online | Wait::NotWanted => Why::new(silent),
        Wait::AgentAway => Why::new(
            "the machine answers on the network, but its agent doesn't. It is on or still starting, so it isn't turned on",
        ),
        Wait::Stopping => Why::new(STOPPING),
        Wait::DidNotStart => Why::new(
            "the machine didn't start the last time. It isn't turned on again until it was online, or somebody does it in the web UI",
        ),
        // It has answered a moment ago, or nobody has looked yet.
        Wait::MaybeOn if app.registry.away_for(machine).is_none() => Why::new(silent),
        Wait::MaybeOn => Why::new(
            "the machine doesn't answer, but it may be on. It is turned on once it has been away for 10 minutes",
        ),
        Wait::Failed(e) => Why::new(format!("the machine can't be turned on: {e:#}")),
    }))
}
