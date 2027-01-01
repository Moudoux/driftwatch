//! Jobs in the web UI: which ones wait, run and have ended, their logs, and cancelling one. Only for people who are signed in:
//! neither job keys nor MCP get here.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use driftwatch_proto::{DEFAULT_START_WITHIN, DEFAULT_TIMEOUT, State as JobState};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Live, Outcome, decide, until};
use crate::control::App;
use crate::control::api::{ApiError, log_stream};
use crate::control::db::jobs::{ListedJob, Place};
use crate::control::machines::EventStream;
use crate::jobs::JobId;
use crate::jobs::docker_jobs::container_name;
use crate::model::LogEvent;

type ApiResult<T> = Result<T, ApiError>;

/// Jobs that have ended, on one page.
const PAGE: u32 = 50;
const MAX_PAGE: u32 = 200;

/// Once a job is over, its last lines may still be on their way to whoever watches.
const LAST_LINES: Duration = Duration::from_secs(1);

#[derive(Default, Deserialize)]
pub struct ListQuery {
    /// `next` of the page before.
    before: Option<String>,
    limit: Option<u32>,
}

/// `GET /api/jobs`: the jobs that wait or run, oldest first, and a page of those that ended in the last 30 days, newest first.
/// The pages after the first have only the latter.
pub async fn list(
    State(app): State<App>,
    Query(q): Query<ListQuery>,
) -> ApiResult<impl IntoResponse> {
    let before = q.before.as_deref().map(place).transpose()?;
    let limit = q.limit.unwrap_or(PAGE).clamp(1, MAX_PAGE);
    let open = match before {
        None => {
            let open = app.db.listed_open_jobs()?;
            Some(
                open.iter()
                    .map(|j| show(&app, j, &open))
                    .collect::<Vec<_>>(),
            )
        }
        Some(_) => None,
    };
    // One more, to know whether there are more.
    let mut ended = app.db.listed_ended_jobs(before, limit + 1)?;
    let more = ended.len() > limit as usize;
    ended.truncate(limit as usize);
    let next = ended.last().filter(|_| more);
    Ok(Json(json!({
        "open": open,
        "ended": ended.iter().map(|j| show(&app, j, &[])).collect::<Vec<_>>(),
        "next": next.map(|ListedJob { place: Place(at, row), .. }| format!("{at}-{row}")),
    })))
}

/// `GET /api/jobs/{id}`: one job, as it is in the list.
pub async fn one(State(app): State<App>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    let job = app.db.listed_job(&job_id(id)?)?;
    let job = job.ok_or_else(|| ApiError::not_found("job"))?;
    let open = match job.ended_at {
        None => app.db.listed_open_jobs()?,
        Some(_) => vec![],
    };
    Ok(Json(show(&app, &job, &open)))
}

/// How many jobs its machine has to finish before it can start one that waits. Those whose submitter is away are passed over.
fn ahead(app: &App, job: &ListedJob, open: &[ListedJob]) -> usize {
    let there = |j: &ListedJob| app.jobs.get(&j.id).is_some_and(|l| l.is_attached());
    let at = open.iter().position(|j| j.id == job.id);
    let others = open.iter().enumerate();
    others
        .filter(|(n, j)| {
            j.machine == job.machine && j.id != job.id && {
                j.state != JobState::Queued || (at.is_none_or(|at| *n < at) && there(j))
            }
        })
        .count()
}

fn place(text: &str) -> ApiResult<Place> {
    text.split_once('-')
        .and_then(|(at, row)| Some(Place(at.parse().ok()?, row.parse().ok()?)))
        .ok_or_else(|| ApiError::bad_request("invalid page"))
}

/// Without its arguments, which may hold secrets: they are only stored until the agent has the job. `open`: all jobs that
/// aren't over, in their order.
fn show(app: &App, job: &ListedJob, open: &[ListedJob]) -> Value {
    let (spec, outcome) = (&job.spec, job.outcome.as_ref());
    let live = app.jobs.get(&job.id);
    let waits = job.state == JobState::Queued && outcome.is_none();
    // Only shown: in the database it waits.
    let starts = |l: &Arc<Live>| l.view.borrow().state == JobState::StartingMachine;
    let state = match live.as_ref().is_some_and(starts) {
        true if waits => JobState::StartingMachine,
        _ => job.state,
    };
    // What it got. Before its start, and for jobs from before limits, only what it asked for is known.
    let got = job.got.as_ref();
    // The latter had this, if they asked for nothing.
    let usual = job.started_at.map(|_| DEFAULT_TIMEOUT);
    json!({
        "id": job.id,
        "keyName": job.key_name,
        "machine": job.machine,
        "image": spec.image,
        "imageId": job.image_id,
        "state": state,
        // Such as what is wrong with the machine that it waits for.
        "detail": live.as_ref().and_then(|l| l.view.borrow().detail.clone()),
        "ahead": waits.then(|| ahead(app, job, open)),
        "submitterAway": live.as_ref().is_some_and(|l| !l.is_attached()),
        // It is decided how it ends, and it is about to be removed.
        "ending": outcome.is_some() && job.ended_at.is_none(),
        "outcome": outcome,
        "createdAt": job.created_at,
        "startedAt": job.started_at,
        "endedAt": job.ended_at,
        "removed": job.removed,
        "mounts": spec.mounts,
        "scratch": spec.scratch,
        "network": spec.network,
        "cpus": got.map(|g| g.cpus).or(spec.cpus),
        "memoryMb": got.map(|g| g.memory_mb).or(spec.memory_mb),
        "startWithin": spec.start_within.unwrap_or(DEFAULT_START_WITHIN),
        "timeout": got.map(|g| g.timeout).or(spec.timeout).or(usual),
        "log": job.log.as_ref().map(|l| json!({
            "bytes": l.bytes, "startCut": l.start_cut, "endMissing": l.end_missing, "dropped": l.dropped,
        })),
    })
}

fn job_id(id: String) -> ApiResult<JobId> {
    JobId::try_from(id).map_err(|_| ApiError::not_found("job"))
}

#[derive(Default, Deserialize)]
pub struct LogQuery {
    /// Of a running job: how many of the lines so far.
    tail: Option<u32>,
    /// Unix microseconds: resume here, instead of sending the lines so far.
    since: Option<i64>,
}

/// `GET /api/jobs/{id}/log`: in the format of `GET /api/logs`, with the job's id in place of the container's. While the job
/// isn't over, it comes from the worker, and `end` says that the job is over: what is stored is complete then.
pub async fn log(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(q): Query<LogQuery>,
) -> ApiResult<impl IntoResponse> {
    let id = job_id(id)?;
    // A job that ends right now is in the database before it is gone here.
    let events = match app.jobs.get(&id) {
        Some(live) => follow(app, live, q.tail.unwrap_or(500).min(20_000), q.since),
        None => stored(&app, &id, q.since)?,
    };
    Ok(log_stream(events))
}

fn follow(app: App, live: Arc<Live>, tail: u32, since: Option<i64>) -> EventStream {
    Box::pin(async_stream::stream! {
        let id = live.id.to_string();
        let mut view = live.view.subscribe();
        // Before its start it has no container.
        until(&mut view, |v| v.started_at.is_some() || v.exit.is_some()).await;
        if view.borrow().exit.is_some() {
            return;
        }
        let Some(machine) = app.registry.get(&live.machine).await else { return };
        let mut events = machine.logs(vec![container_name(&live.id)], tail, since);
        let over = async {
            until(&mut view, |v| v.exit.is_some()).await;
            tokio::time::sleep(LAST_LINES).await;
        };
        let mut over = std::pin::pin!(over);
        loop {
            let event = tokio::select! {
                event = futures_util::StreamExt::next(&mut events) => event,
                () = &mut over => return,
            };
            match event {
                Some(LogEvent::Line { s, t, m, .. }) => yield LogEvent::Line { c: id.clone(), s, t, m },
                Some(LogEvent::State { c, state, msg }) => {
                    yield LogEvent::State { c: if c == "*" { c } else { id.clone() }, state, msg };
                }
                // Its container is gone, and the job is over in a moment.
                None => break,
            }
        }
        over.await;
    })
}

fn stored(app: &App, id: &JobId, since: Option<i64>) -> ApiResult<EventStream> {
    let job = app.db.listed_job(id)?;
    let job = job.ok_or_else(|| ApiError::not_found("job"))?;
    let name = id.to_string();
    let mut events = vec![];
    match app.db.job_log(id)? {
        None => {
            let why = match job.log {
                Some(_) => "it had to make room for newer ones",
                None if job.started_at.is_none() => "the job never started",
                None => "its machine was away",
            };
            events.push(LogEvent::state(&name, "noLog", Some(why.into())));
        }
        Some(log) => {
            if log.start_cut && since.is_none() {
                events.push(LogEvent::state(&name, "startCut", None));
            }
            let lines = log
                .lines()
                .filter(|(_, t, _)| since.is_none_or(|s| *t >= s));
            events.extend(lines.map(|(s, t, m)| LogEvent::Line {
                c: name.clone(),
                s,
                t,
                m: m.into(),
            }));
            if log.end_missing {
                events.push(LogEvent::state(&name, "endMissing", None));
            }
        }
    }
    Ok(Box::pin(futures_util::stream::iter(events)))
}

/// `POST /api/jobs/{id}/cancel`. The answer comes at once, and the job ends as soon as its machine has removed it.
pub async fn cancel(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let id = job_id(id)?;
    let over = || ApiError::new(StatusCode::CONFLICT, "the job has ended already");
    let Some(live) = app.jobs.get(&id) else {
        return Err(match app.db.listed_job(&id)? {
            Some(_) => over(),
            None => ApiError::not_found("job"),
        });
    };
    let outcome = Outcome {
        message: Some("in the web UI".into()),
        ..Outcome::cancelled()
    };
    if live.outcome().is_none() {
        tracing::info!("job {id}: cancelled in the web UI");
        decide(&app, &live, outcome);
    }
    // Only the first decision counts, and it may have been another one.
    match live.outcome() {
        Some(o) if o.state != JobState::Cancelled => Err(over()),
        _ => Ok(Json(json!({ "ok": true }))),
    }
}
