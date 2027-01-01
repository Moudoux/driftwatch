//! The requests under `/api/v1/jobs` and `/api/v1/agent/jobs` that become byte streams.
//!
//! A data stream is two requests: the agent's, and the submitter's, which was asked for it. Both are answered with `101`
//! once the other one is there. Then bytes are copied with fixed buffers; nothing here reads NFS.

use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use driftwatch_proto::log::{self, Seen};
use driftwatch_proto::{
    FromSubmitter, LogStream, PROTOCOL, Reason, Secret, State as JobState, TOKEN_HEADER,
    ToSubmitter, VERSION, parse, to_line,
};
use futures_util::StreamExt;
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior, timeout};

use super::keys::{Caller, authenticate, bearer, refusal};
use super::probe::{BUSY, Part};
use super::{
    Answer, Ask, Live, MAX_OPEN, Outcome, Spec, View, add, check, decide, limits, logins,
    random_id, until,
};
use crate::control::App;
use crate::control::auth::{hash, random_token};
use crate::control::db::jobs::JobRow;
use crate::control::db::now;
use crate::control::machines::Target;
use crate::jobs::ports::copy;
use crate::jobs::{Failure, JobId};
use crate::model::{LogEvent, StreamKind};

/// The longest message: the agent takes no larger job either.
const MAX_LINE: u64 = 4 << 20;

/// An agent's streams that wait for the submitter's: each mount's kernel client has four.
const MAX_WAITING: usize = 64;

/// What the connection becomes, if it may.
fn upgrade(request: &mut Request) -> Result<OnUpgrade, Response> {
    let asked = request.headers().get(header::UPGRADE);
    if asked.is_none_or(|u| u != PROTOCOL) {
        let mut r = refusal(
            StatusCode::UPGRADE_REQUIRED,
            "This is a stream: it needs HTTP/1.1 and Upgrade: driftwatch-job/1.",
        );
        let headers = r.headers_mut();
        headers.insert(header::UPGRADE, header::HeaderValue::from_static(PROTOCOL));
        headers.insert(
            header::CONNECTION,
            header::HeaderValue::from_static("Upgrade"),
        );
        return Err(r);
    }
    Ok(hyper::upgrade::on(request))
}

fn switching() -> Response {
    (
        StatusCode::SWITCHING_PROTOCOLS,
        [(header::CONNECTION, "Upgrade"), (header::UPGRADE, PROTOCOL)],
    )
        .into_response()
}

fn job_token(headers: &HeaderMap) -> Option<Vec<u8>> {
    let token = headers.get(TOKEN_HEADER)?.to_str().ok()?;
    Some(hash(token.trim()))
}

// ---- data ----

/// `GET /api/v1/jobs/{id}/data/{conn}`: the submitter's half.
pub async fn submitter_data(
    State(app): State<App>,
    Path((id, conn)): Path<(String, String)>,
    mut request: Request,
) -> Response {
    let caller = match authenticate(&app, request.headers()).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let live = JobId::try_from(id).ok().and_then(|id| app.jobs.get(&id));
    let token = job_token(request.headers());
    let Some(live) =
        live.filter(|j| j.key_id == caller.key_id && token.as_ref() == Some(&j.resume_hash))
    else {
        tokio::time::sleep(app.jobs.times.wrong_key).await;
        return refusal(StatusCode::UNAUTHORIZED, "no such job for this key");
    };
    let upgraded = match upgrade(&mut request) {
        Ok(u) => u,
        Err(r) => return r,
    };
    // Each name works once.
    let Some(other) = live.seat.lock().unwrap().waiting.remove(&conn) else {
        return refusal(StatusCode::NOT_FOUND, "nobody waits for this stream");
    };
    tokio::spawn(async move {
        if let Ok(stream) = upgraded.await {
            let _ = other.send(stream);
        }
    });
    switching()
}

/// `GET /api/v1/agent/jobs/{id}/data/{conn}`: the agent's half. It makes up `conn`.
pub async fn agent_data(
    State(app): State<App>,
    Path((id, conn)): Path<(String, String)>,
    mut request: Request,
) -> Response {
    let token = match bearer(&app, request.headers()) {
        Ok(t) => t.map(hash),
        Err(r) => return r,
    };
    let found = JobId::try_from(id)
        .ok()
        .and_then(|id| app.jobs.get(&id))
        .and_then(|j| {
            let worker = j.seat.lock().unwrap().on_worker.clone()?;
            (token.as_ref() == Some(&worker.agent_hash)).then_some((j, worker))
        });
    let Some((live, worker)) = found else {
        tokio::time::sleep(app.jobs.times.wrong_key).await;
        return refusal(StatusCode::UNAUTHORIZED, "no such job for this token");
    };
    let upgraded = match upgrade(&mut request) {
        Ok(u) => u,
        Err(r) => {
            if let Some(test) = &live.test {
                // A job would hang with this.
                test.fails_at(Part::Lan);
                let why = "the machine's streams arrive without their Upgrade header: a reverse proxy in front of Driftwatch has to pass it on";
                let failed = Outcome::failed(JobState::Failed, Reason::LanUnreachable, why);
                decide(&app, &live, failed);
            }
            return r;
        }
    };
    let word = |b: u8| b.is_ascii_alphanumeric();
    if !(16..=64).contains(&conn.len()) || !conn.bytes().all(word) {
        return refusal(StatusCode::BAD_REQUEST, "not the name of a stream");
    }
    let mut cut = live.cut.subscribe();
    let away = || refusal(StatusCode::SERVICE_UNAVAILABLE, "the submitter isn't there");
    // Once the job has ended well, its last writes may still be read back. Otherwise it gets nothing more.
    if live.outcome().is_some_and(|o| o.state != JobState::Done) {
        return away();
    }
    if let Some(test) = &live.test {
        return if test.stream(&live, upgraded) {
            switching()
        } else {
            away()
        };
    }
    let mut other = {
        let mut seat = live.seat.lock().unwrap();
        if seat.waiting.len() >= MAX_WAITING || seat.waiting.contains_key(&conn) {
            return refusal(
                StatusCode::CONFLICT,
                "too many streams, or one of this name",
            );
        }
        let (tx, rx) = oneshot::channel();
        seat.waiting.insert(conn.clone(), tx);
        rx
    };
    // Also if the agent gives up in between, which drops this future.
    let _forget = Forget(&live, &conn);
    let open = ToSubmitter::Open {
        conn: conn.clone(),
        id_shift: worker.id_shift,
        export_path: Secret(worker.export_path),
    };
    let mut attached = live.attached.subscribe();
    let paired = timeout(app.jobs.times.stream, async {
        loop {
            // The submitter may be about to connect again. Whoever does is asked again: the last `open` may be lost.
            until(&mut attached, Option::is_some).await;
            let asked = *attached.borrow_and_update();
            let out = live.seat.lock().unwrap().out.clone();
            if let Some(out) = out {
                let _ = out.send(open.clone()).await;
            }
            tokio::select! {
                stream = &mut other => return stream.ok(),
                () = until(&mut attached, |a| *a != asked) => {}
            }
        }
    });
    let Ok(Some(submitter)) = paired.await else {
        return away();
    };
    let job = Arc::clone(&live);
    tokio::spawn(async move {
        let Ok(agent) = upgraded.await else { return };
        tokio::select! {
            () = join(agent, submitter) => {}
            _ = cut.changed() => {}
        }
        tracing::debug!("job {}: a data stream ended", job.id);
    });
    switching()
}

struct Forget<'a>(&'a Live, &'a str);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.seat.lock().unwrap().waiting.remove(self.1);
    }
}

/// Copies both ways until either side closes. There is no half-closed state: a reverse proxy in between has none.
async fn join(a: Upgraded, b: Upgraded) {
    let (from_a, to_a) = tokio::io::split(TokioIo::new(a));
    let (from_b, to_b) = tokio::io::split(TokioIo::new(b));
    tokio::select! {
        () = copy(from_a, to_b, None) => {}
        () = copy(from_b, to_a, None) => {}
    }
}

// ---- control ----

/// `GET /api/v1/jobs/attach`: becomes a job's control stream, one JSON message per line.
pub async fn attach(State(app): State<App>, mut request: Request) -> Response {
    let caller = match authenticate(&app, request.headers()).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let token = job_token(request.headers());
    let upgraded = match upgrade(&mut request) {
        Ok(u) => u,
        Err(r) => return r,
    };
    tokio::spawn(async move {
        if let Ok(stream) = upgraded.await {
            control(&app, caller, token, stream).await;
        }
    });
    switching()
}

/// Lines from the submitter. A task of its own, since reading a line can't be interrupted without losing its start.
struct Lines(mpsc::Receiver<Vec<u8>>, tokio::task::AbortHandle);

impl Lines {
    fn new(from: impl tokio::io::AsyncRead + Send + Unpin + 'static) -> Self {
        let (tx, rx) = mpsc::channel(16);
        let task = tokio::spawn(async move {
            let mut from = BufReader::new(from);
            loop {
                let mut line = Vec::new();
                let read = (&mut from)
                    .take(MAX_LINE)
                    .read_until(b'\n', &mut line)
                    .await;
                // Too long, or the end.
                if read.is_err() || line.last() != Some(&b'\n') || tx.send(line).await.is_err() {
                    return;
                }
            }
        });
        Self(rx, task.abort_handle())
    }

    /// The next message. `Err` at the end, or if it isn't one. `Ok(None)` is one that this version doesn't know.
    async fn next(&mut self) -> Result<Option<FromSubmitter>, ()> {
        let line = self.0.recv().await.ok_or(())?;
        parse(&line).map_err(|e| tracing::debug!("a control stream: {e}"))
    }
}

impl Drop for Lines {
    fn drop(&mut self) {
        self.1.abort();
    }
}

struct Writer<W>(W, Duration);

impl<W: AsyncWrite + Unpin> Writer<W> {
    /// Whoever doesn't read is gone.
    async fn say(&mut self, message: &ToSubmitter) -> Result<(), ()> {
        let line = to_line(message);
        let sent = async {
            self.0.write_all(line.as_bytes()).await?;
            self.0.flush().await
        };
        match timeout(self.1, sent).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(()),
        }
    }

    async fn exit(&mut self, outcome: Outcome, log_incomplete: bool) {
        let _ = self
            .say(&ToSubmitter::Exit {
                state: outcome.state,
                code: outcome.code,
                reason: outcome.reason,
                message: outcome.message,
                log_incomplete,
            })
            .await;
        let _ = self.0.shutdown().await;
    }

    async fn refuse(&mut self, f: Failure) {
        let failed = Outcome::failed(JobState::Failed, f.reason, f.message);
        self.exit(failed, false).await;
    }
}

async fn control(app: &App, caller: Caller, token: Option<Vec<u8>>, stream: Upgraded) {
    let times = app.jobs.times;
    let (from, to) = tokio::io::split(TokioIo::new(stream));
    let (mut lines, mut to) = (Lines::new(from), Writer(to, times.ping_limit));
    let Ok(Ok(first)) = timeout(times.ping_limit, lines.next()).await else {
        let wrong = Failure::new(Reason::BadRequest, "the first message isn't valid");
        return to.refuse(wrong).await;
    };
    match first {
        Some(FromSubmitter::Submit(spec)) => match submit(app, &caller, *spec).await {
            Ok((live, token)) => {
                let accepted = ToSubmitter::Accepted {
                    job: live.id.to_string(),
                    token: Secret(token),
                };
                // If it doesn't arrive, nobody can ever send this job's variables, so it doesn't start.
                if to.say(&accepted).await.is_ok() {
                    session(app, &live, lines, to, None).await;
                }
            }
            Err(refused) => to.refuse(refused).await,
        },
        Some(FromSubmitter::Resume {
            version: VERSION,
            job,
            logs_after,
        }) => {
            let id = JobId::try_from(job).ok();
            let mine =
                |key: i64, hash: &[u8]| key == caller.key_id && token.as_deref() == Some(hash);
            let live = id.as_ref().and_then(|id| app.jobs.get(id));
            let after = logs_after.and_then(|t| log::micros(&t));
            if let Some(live) = live.filter(|j| mine(j.key_id, &j.resume_hash)) {
                return session(app, &live, lines, to, after).await;
            }
            // It may have ended while the submitter was away. The token is good for that only.
            let row = id.and_then(|id| app.db.job(&id).ok().flatten());
            let over = row
                .filter(|r| mine(r.key_id, &r.resume_hash) && r.state.is_final())
                .and_then(|r| Some((r.id, r.outcome?, r.started_at.is_some())));
            match over {
                Some((id, outcome, started)) => {
                    let Ok(missing) = rest_of_log(app, &id, after, &mut to).await else {
                        return;
                    };
                    let incomplete = missing && started && outcome.log_matters();
                    to.exit(outcome, incomplete).await;
                }
                None => {
                    tokio::time::sleep(times.wrong_key).await;
                    let none =
                        Failure::new(Reason::NotAllowed, "there is no such job for this key");
                    to.refuse(none).await;
                }
            }
        }
        _ => {
            let wrong =
                "the first message has to be submit or resume, of a version that Driftwatch knows";
            to.refuse(Failure::new(Reason::BadRequest, wrong)).await;
        }
    }
}

/// Sends what is stored of a job's log to a submitter that was away at the end: every line after a time, which is how a log
/// goes on. Returns whether some may be missing.
async fn rest_of_log(
    app: &App,
    id: &JobId,
    after: Option<i64>,
    to: &mut Writer<impl AsyncWrite + Unpin>,
) -> Result<bool, ()> {
    let stored = app.db.job_log(id).unwrap_or_else(|e| {
        tracing::error!("job {id}: couldn't read its log: {e:#}");
        None
    });
    let Some(stored) = stored else {
        return Ok(true);
    };
    let is_new = |t: i64| after.is_none_or(|a| t > a);
    // What was cut off before the first line is old too, if that line is.
    let gap = stored.start_cut && stored.lines().next().is_none_or(|(_, t, _)| is_new(t));
    for (stream, t, text) in stored.lines().filter(|(_, t, _)| is_new(*t)) {
        to.say(&log_line(stream, t, text.into())).await?;
    }
    Ok(gap || stored.end_missing)
}

fn log_line(stream: StreamKind, t: i64, text: String) -> ToSubmitter {
    ToSubmitter::Log {
        stream: match stream {
            StreamKind::Stdout => LogStream::Stdout,
            StreamKind::Stderr => LogStream::Stderr,
        },
        at: log::text(t),
        text,
    }
}

async fn submit(app: &App, caller: &Caller, spec: Spec) -> Result<(Arc<Live>, String), Failure> {
    check(&spec)?;
    let no = |reason, message: &str| Err(Failure::new(reason, message));
    if caller.expired {
        return no(Reason::NotAllowed, "the key has expired");
    }
    let machine = app.registry.get(&spec.machine).await;
    // Without saying which of the two it is.
    let Some(machine) = machine.filter(|m| caller.permissions.machine(&m.id)) else {
        return no(Reason::NotAllowed, "the key isn't for this machine");
    };
    let internal = |e: anyhow::Error| {
        tracing::error!("submit a job: {e:#}");
        Failure::new(Reason::Internal, "Driftwatch couldn't store the job")
    };
    let settings = app.db.job_machine(&machine.id).map_err(internal)?;
    if !settings.accepts || !matches!(machine.target, Target::Remote(_)) {
        return no(
            Reason::MachineNotAccepting,
            "the machine doesn't accept jobs",
        );
    }
    let allowed = &caller.permissions;
    limits::check(&spec, settings.limits, allowed.limits)?;
    // Again at its start, when it gets the login.
    logins::for_job(&app.db, allowed, &spec.image).map_err(internal)??;
    let _alone = app.jobs.submitting.lock().unwrap();
    let (all, own) = {
        let live = app.jobs.live.lock().unwrap();
        let own = live.values().filter(|j| j.key_id == caller.key_id).count();
        (live.values().filter(|j| j.test.is_none()).count(), own)
    };
    if own >= allowed.max_open {
        let most = allowed.max_open;
        let message = format!("the key has {own} jobs that wait or run, and may have {most}");
        return no(Reason::NotAllowed, &message);
    }
    if all >= MAX_OPEN {
        return no(Reason::NotAllowed, "too many jobs are waiting");
    }
    let (id, token) = (random_id(), random_token());
    let resume_hash = hash(&token);
    app.db
        .insert_job(
            &id,
            (caller.key_id, &caller.name),
            &machine.id,
            &spec,
            &resume_hash,
        )
        .map_err(internal)?;
    tracing::info!(
        "job {id}: '{}' wants to run {} on '{}'",
        caller.name,
        spec.image,
        machine.id
    );
    let live = add(
        app,
        JobRow {
            id,
            key_id: caller.key_id,
            machine: machine.id.clone(),
            spec,
            state: JobState::Queued,
            outcome: None,
            port: None,
            export_path: None,
            got: None,
            pressed: false,
            test: false,
            resume_hash,
            created_at: now(),
            started_at: None,
        },
    );
    if app.jobs.test_of(&live.machine).is_some() {
        live.detail(BUSY);
    }
    Ok((live, token))
}

/// Ends the seat of one control stream, however it ends.
struct Attached<'a>(&'a Live, u64);

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        let mut seat = self.0.seat.lock().unwrap();
        // A newer stream may have taken over.
        self.0.attached.send_if_modified(|a| {
            let mine = *a == Some(self.1);
            if mine {
                (*a, seat.out) = (None, None);
            }
            mine
        });
    }
}

/// One control stream, until it ends. The job goes on without it, and waits for the next one.
async fn session(
    app: &App,
    live: &Arc<Live>,
    mut lines: Lines,
    mut to: Writer<impl AsyncWrite + Unpin>,
    logs_after: Option<i64>,
) {
    let times = app.jobs.times;
    let number = rand::random::<u64>();
    let (out, mut queue) = mpsc::channel(64);
    let mut attached = live.attached.subscribe();
    {
        let mut seat = live.seat.lock().unwrap();
        seat.out = Some(out.clone());
        live.attached.send_replace(Some(number));
    }
    let _seat = Attached(live, number);
    live.logged.send_replace(false);
    app.jobs.wake(&live.machine);

    let mut view = live.view.subscribe();
    let mut said: Option<View> = None;
    let mut logs: Option<Logs> = None;
    // Its whole log is in `queue`, and until when to wait for that.
    let (whole, mut logged) = watch::channel(false);
    let mut last_lines: Option<Instant> = None;
    let mut tick = tokio::time::interval(times.ping_every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut heard = Instant::now();
    loop {
        let mut now = view.borrow_and_update().clone();
        let complete = *logged.borrow_and_update() && queue.is_empty();
        if complete && *live.attached.borrow() == Some(number) {
            live.logged.send_replace(true);
        }
        if let Some(outcome) = now.exit {
            // Asked before the queue is emptied: then its last line was in there.
            let whole = *logged.borrow();
            let incomplete = !whole && now.started_at.is_some() && outcome.log_matters();
            // Log lines that are already here come first.
            while let Ok(message) = queue.try_recv() {
                if matches!(message, ToSubmitter::Log { .. }) && to.say(&message).await.is_err() {
                    return;
                }
            }
            return to.exit(outcome, incomplete).await;
        }
        let news = said
            .as_ref()
            .is_none_or(|s| (s.state, &s.detail) != (now.state, &now.detail));
        if news {
            let state = ToSubmitter::State {
                state: now.state,
                detail: now.detail.clone(),
            };
            if to.say(&state).await.is_err() {
                return;
            }
        }
        let asked = said.as_ref().and_then(|s| s.ask);
        // After its last log line: the answer then says that the submitter has those too, before the container is removed.
        if now.ask == Some(Ask::Sync) && asked != Some(Ask::Sync) {
            let limit = *last_lines.get_or_insert_with(|| Instant::now() + times.answer);
            if !complete && Instant::now() < limit {
                now.ask = None;
            }
        }
        if let Some(ask) = now.ask.filter(|a| asked != Some(*a)) {
            let ask = match ask {
                Ask::Env => ToSubmitter::SendEnv,
                Ask::Sync => ToSubmitter::Sync,
            };
            if to.say(&ask).await.is_err() {
                return;
            }
        }
        if let (None, Some(started)) = (&logs, now.started_at) {
            logs = Some(Logs::follow(
                app,
                live,
                (out.clone(), whole.clone()),
                logs_after,
                started,
            ));
        }
        said = Some(now);

        tokio::select! {
            _ = view.changed() => {}
            _ = logged.changed() => {}
            () = tokio::time::sleep_until(last_lines.unwrap_or(heard)), if last_lines.is_some_and(|l| l > Instant::now()) => {}
            message = queue.recv() => {
                // `out` is still here, so there always is one.
                let Some(message) = message else { return };
                if to.say(&message).await.is_err() {
                    return;
                }
            }
            line = lines.next() => {
                heard = Instant::now();
                match line {
                    Err(()) => return,
                    Ok(Some(FromSubmitter::Env { variables })) => {
                        let _ = live.answers.send(Answer::Env(variables));
                    }
                    Ok(Some(FromSubmitter::Synced { error })) => {
                        let _ = live.answers.send(Answer::Synced(error));
                    }
                    Ok(Some(FromSubmitter::Cancel)) => decide(app, live, Outcome::cancelled()),
                    Ok(_) => {}
                }
            }
            _ = tick.tick() => {
                if to.say(&ToSubmitter::Ping).await.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep_until(heard + times.ping_limit) => {
                // Its data streams look alive just as long, but nobody is at their other end.
                if *live.attached.borrow() == Some(number) {
                    live.cut_streams();
                }
                return;
            }
            // Only the newest one counts: the submitter has given this one up.
            () = until(&mut attached, |a| *a != Some(number)) => return,
        }
    }
}

/// Sends a job's log lines to its submitter.
struct Logs(tokio::task::AbortHandle);

impl Drop for Logs {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Logs {
    /// `whole` becomes true once the last line is in `out`.
    fn follow(
        app: &App,
        live: &Arc<Live>,
        (out, whole): (mpsc::Sender<ToSubmitter>, watch::Sender<bool>),
        after: Option<i64>,
        started: i64,
    ) -> Self {
        // Docker notes the start a little after the container's first lines may have come.
        let first = after.map_or(started - 60_000_000, |t| t + 1);
        let (app, live) = (app.clone(), Arc::clone(live));
        let task = tokio::spawn(async move {
            let Some(machine) = app.registry.get(&live.machine).await else {
                return;
            };
            let name = crate::jobs::docker_jobs::container_name(&live.id);
            let mut seen = Seen::default();
            'connected: loop {
                // Never before the first one: the submitter has counted from there.
                let since = seen.go_on().map_or(first, |t| first.max(t + 1));
                let machine = Arc::clone(&machine);
                let mut events = pin!(machine.logs(vec![name.clone()], 0, Some(since)));
                // The container's state comes first, and again once its log has ended.
                let mut began = false;
                while let Some(event) = events.next().await {
                    match event {
                        LogEvent::Line { s, t, m, .. } => {
                            if !seen.is_new(t) {
                                continue;
                            }
                            if out.send(log_line(s, t, m)).await.is_err() {
                                return;
                            }
                        }
                        // By itself it would go on after the last line's time, which isn't exact enough.
                        LogEvent::State { c, state, .. } if c == "*" && state == "disconnected" => {
                            tokio::time::sleep(app.jobs.times.retry).await;
                            continue 'connected;
                        }
                        // The agent was away, and starts from the beginning.
                        LogEvent::State { c, .. } if c == "*" => began = false,
                        LogEvent::State { state, .. } if state == "ping" => {}
                        // Docker didn't give the log. If the container has ended, the agent doesn't ask again, and the state that
                        // comes next would look like the end of the log.
                        LogEvent::State { state, .. } if state == "error" => {
                            tokio::time::sleep(app.jobs.times.retry).await;
                            continue 'connected;
                        }
                        LogEvent::State { state, .. } => {
                            if began && state != "running" {
                                whole.send_replace(true);
                                return;
                            }
                            began = true;
                        }
                    }
                }
                // The container is gone, and nothing said that its log had ended.
                return;
            }
        });
        Self(task.abort_handle())
    }
}
