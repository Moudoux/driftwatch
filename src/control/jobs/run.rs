//! Running jobs: one task for each machine, one job at a time.
//!
//! | State | Goes on when |
//! |---|---|
//! | `queued` | The submitter is there, the agent is ready and has no other job. Then it sends the variables, and the agent gets the job. While the machine is off, the job may turn it on (`turn_on.rs`) |
//! | `preparing`, `running`, `finishing` | The agent says so |
//! | (ended well) | The submitter has synced its files |
//! | (decided) | The agent has removed everything. How it ends is stored before that, and the first decision counts. So is the end of its log |
//!
//! Whoever restarts, the task starts with what the agent says (`Link::hello`), and the agent gets the complete list of jobs
//! before anything else. A job that isn't in that list is removed there.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use driftwatch_proto::{DEFAULT_TIMEOUT, Reason, Secret, State};
use futures_util::StreamExt;
use hyper::{Method, StatusCode};
use tokio::sync::Notify;
use tokio::time::{Instant, timeout};

use super::probe::Part;
use super::turn_off;
use super::turn_on::{self, Why};
use super::{
    Answer, Ask, Live, OnWorker, Outcome, decide, end, lan, limits, logins, logs, mounts, probe,
    until,
};
use crate::control::App;
use crate::control::auth::{hash, random_token};
use crate::control::db::jobs::{Given, JobRow};
use crate::control::jobs::keys::Permissions;
use crate::control::machines::{AgentClient, Machine, Target};
use crate::http;
use crate::jobs::JobId;
use crate::jobs::agent::{KnownJob, KnownJobs, Phase, StartJob, Status, Worker};
use crate::jobs::dial::Target as Data;
use crate::jobs::registry::Login;
use crate::jobs::unix::Refused;

/// For what the agent answers from memory. What it asks Docker about first has `Times::agent`.
const QUICK: Duration = Duration::from_secs(30);
/// Docker may take its time to stop and remove containers: the agent itself waits for 5 minutes.
const REMOVE: Duration = Duration::from_secs(310);

/// For people: the agent refuses a test that it doesn't know only after it was sent, and without these words.
pub const TOO_OLD: &str =
    "its agent or docker-jobs is too old for a test. Update both to this version";

/// The same for a login. An agent that doesn't know it is never sent one.
const NO_LOGINS: &str = "this image needs a login, and the machine's agent or docker-jobs is too old for that. Update both to this version";

/// Starts the task of a machine, or wakes it.
pub fn ensure(app: &App, machine: &str) {
    let mut workers = app.jobs.workers.lock().unwrap();
    if let Some(w) = workers.get(machine) {
        w.notify_one();
        return;
    }
    let wake = Arc::new(Notify::new());
    workers.insert(machine.into(), Arc::clone(&wake));
    tokio::spawn(task(app.clone(), machine.into(), wake));
}

/// What an agent says about running jobs.
pub async fn overview(agent: &AgentClient, limit: Duration) -> Result<Worker, Refused> {
    let answer = agent
        .ask_job(Method::GET, "/v1/jobs", None::<&()>, limit)
        .await
        .map_err(|mut e| {
            if e.is(StatusCode::NOT_FOUND) {
                e.message =
                    "the agent can't run jobs: DRIFTWATCH_JOBS_DOCKER isn't set, or it is too old"
                        .into();
            }
            e
        })?;
    serde_json::from_slice(&answer).map_err(|_| Refused::silent("the agent's answer isn't valid"))
}

async fn task(app: App, machine: String, wake: Arc<Notify>) {
    let mut link = Link {
        app: app.clone(),
        machine: machine.clone(),
        introduced: false,
        seen: Instant::now(),
    };
    let mut said = String::new();
    loop {
        if app.registry.get(&machine).await.is_none() {
            // Removed, which needs that it has no job. If it comes back, so does this task.
            app.jobs.workers.lock().unwrap().remove(&machine);
            return;
        }
        let turn = link.turn().await;
        let mut idle = app.jobs.times.idle;
        let why = match turn {
            Ok(Turn::More) => continue,
            Ok(Turn::Idle(until)) => {
                idle = app.jobs.times.idle.min(until.unwrap_or(Duration::MAX));
                None
            }
            Ok(Turn::Waits(why)) => Some(why),
            Err(e) => Some(Why::new(format!("{e:#}"))),
        };
        let pause = match why {
            None => {
                said.clear();
                idle
            }
            Some(why) => {
                // Also a job that came after the machine said so first.
                link.waiting(&why);
                // A machine that is off says the same every time.
                let why = why.detail.unwrap_or_default();
                if why != said {
                    tracing::info!("jobs on '{machine}': {why}");
                    said = why;
                }
                // Nothing of a job is at stake here, and the machine may be off for long.
                app.jobs.times.retry * 5
            }
        };
        tokio::select! {
            () = wake.notified() => {}
            () = tokio::time::sleep(pause) => {}
        }
    }
}

struct Link {
    app: App,
    machine: String,
    /// The agent has the list of jobs from this process, with tokens that it knows.
    introduced: bool,
    /// When the agent was last there.
    seen: Instant,
}

/// What came of one step.
enum Turn {
    /// There may be more to do at once.
    More,
    /// Until something happens, or this time is over.
    Idle(Option<Duration>),
    Waits(Why),
}

/// What a job gets at its start, besides what it asked for.
struct Share {
    limits: limits::Limits,
    login: Option<Login>,
    port: u16,
}

/// How a job's stay with its agent ended.
enum Followed {
    Decided(Outcome),
    /// The agent never got it.
    Again,
}

impl Link {
    async fn agent(&self) -> Result<Arc<Machine>> {
        self.app
            .registry
            .get(&self.machine)
            .await
            .context("the machine was removed")
    }

    /// Everything that isn't over, or of which something may be left there. All of it or an error.
    fn rows(&self) -> Result<Vec<JobRow>> {
        let mut rows = self.app.db.open_jobs()?;
        rows.retain(|r| r.machine == self.machine);
        Ok(rows)
    }

    /// Tells the jobs that wait why they do, or that nothing is wrong with the machine any more.
    fn waiting(&self, why: &Why) {
        let mut all: Vec<Arc<Live>> = self
            .app
            .jobs
            .live
            .lock()
            .unwrap()
            .values()
            .filter(|j| j.machine == self.machine && !j.seat.lock().unwrap().taken)
            .cloned()
            .collect();
        // Jobs can come within one second, and then their rows have the order.
        let order = self.rows().unwrap_or_default();
        all.sort_by_key(|j| order.iter().position(|r| r.id == j.id));
        let mut starting = why.starting;
        for job in all {
            let first = starting.filter(|_| job.is_attached());
            if first.is_some() {
                starting = None;
            }
            job.change(|v| {
                // Somebody has just ended it.
                if v.exit.is_some() {
                    return;
                }
                // Only shown. In the database it is `queued`: the agent doesn't have it.
                v.state = first.map_or(State::Queued, |_| State::StartingMachine);
                v.detail = first.map(Into::into).or_else(|| why.detail.clone());
            });
        }
    }

    async fn turn(&mut self) -> Result<Turn> {
        let rows = self.rows()?;
        let accepts = self.app.db.job_machine(&self.machine)?.accepts;
        if !rows.is_empty() {
            self.app.jobs.quiet.forget(&self.machine);
        } else if !accepts && !turn_off::may(&self.app, &self.machine)? {
            return Ok(Turn::Idle(None));
        }
        // First what is there already, so that only one job runs at a time.
        if let Some(row) = rows.iter().find(|r| r.state != State::Queued) {
            match self.app.jobs.get(&row.id) {
                Some(live) => self.carry_on(&live, None).await?,
                // Over, but its machine was away then.
                None => {
                    let for_log = (!row.test).then_some(self.app.jobs.times.answer);
                    self.remove(&row.id, for_log).await?;
                    self.app.db.end_job(&row.id, row.state, true)?;
                }
            }
            return Ok(Turn::More);
        }
        // Before any job, which can only have come after it. And before anything that turns a machine on.
        let tests = rows.iter().filter(|r| r.test);
        if let Some(live) = tests.filter_map(|r| self.app.jobs.get(&r.id)).next() {
            self.test(&live).await?;
            return Ok(Turn::More);
        }
        let waiting: Vec<(Arc<Live>, bool)> = rows
            .iter()
            .filter_map(|r| Some((self.app.jobs.get(&r.id)?, r.pressed)))
            .collect();
        if !waiting.is_empty()
            && let Some(why) = turn_on::shutting_down(&self.app, &self.machine)?
        {
            return Ok(Turn::Waits(why));
        }
        let worker = match self.hello(None).await {
            Ok(worker) => worker,
            Err(e) if rows.is_empty() => {
                // It may be there all the same, and only can't run jobs.
                let online = self.app.registry.status(&self.machine).await.online;
                let until = turn_off::look(&self.app, &self.machine, online).await?;
                return Ok(match accepts {
                    true => Turn::Waits(Why::new(format!("{e:#}"))),
                    false => Turn::Idle(until),
                });
            }
            Err(e) => {
                let e = format!("{e:#}");
                let why = turn_on::try_it(&self.app, &self.machine, &waiting, &e).await?;
                return Ok(why.map_or(Turn::More, Turn::Waits));
            }
        };
        self.app.db.end_job_start(&self.machine)?;
        if rows.is_empty() {
            let until = turn_off::look(&self.app, &self.machine, true).await?;
            return Ok(Turn::Idle(until));
        }
        let mut waiting = waiting.into_iter().map(|(live, _)| live);
        let next = waiting.find(|j| j.is_attached() && j.outcome().is_none());
        let Some(live) = next else {
            return Ok(Turn::Idle(None));
        };
        if !worker.ready {
            let why = worker.problem.unwrap_or_else(|| "no reason given".into());
            return Err(anyhow!("the machine can't run jobs: {why}"));
        }
        self.waiting(&Why::default());
        self.start(&live, &worker).await?;
        Ok(Turn::More)
    }

    /// Asks the agent how it is, and tells it which jobs exist if it doesn't know that from this process.
    /// `unsent`: a job that it surely doesn't have yet.
    async fn hello(&mut self, unsent: Option<&JobId>) -> Result<Worker> {
        let machine = self.agent().await?;
        let Target::Remote(agent) = &machine.target else {
            return Err(anyhow!("only machines with an agent can run jobs"));
        };
        let mut worker = overview(agent, self.app.jobs.times.agent).await?;
        if worker.holding || !self.introduced {
            let has = |id: &JobId| worker.jobs.iter().any(|j| j.id == *id);
            let mut known = vec![];
            for row in self.rows()? {
                let Some((port, _)) = row.port.zip(row.export_path.as_ref()) else {
                    continue;
                };
                // What is about to be removed isn't given its files again.
                if row.outcome.is_some() || unsent == Some(&row.id) {
                    continue;
                }
                // It is there, or the agent never got it. An agent that holds its ports can't say.
                if row.state == State::Preparing && !worker.holding && !has(&row.id) {
                    continue;
                }
                known.push((row, port));
            }
            let mut jobs = BTreeMap::new();
            if !known.is_empty() {
                let way = self.way().await?;
                for (row, port) in &known {
                    let data = self.new_token(&row.id, &way, worker.id_shift)?;
                    // Not its limit of today. What an older version started has only what was asked for.
                    let got = row.got.map(|g| g.timeout).or(row.spec.timeout);
                    let timeout = got.unwrap_or(DEFAULT_TIMEOUT);
                    let known = KnownJob {
                        port: *port,
                        timeout,
                        data,
                    };
                    jobs.insert(row.id.clone(), known);
                }
            }
            let (known, limit) = (KnownJobs { jobs }, self.app.jobs.times.agent);
            let answer = agent
                .ask_job(Method::PUT, "/v1/jobs", Some(&known), limit)
                .await?;
            worker = serde_json::from_slice(&answer)
                .map_err(|_| anyhow!("the agent's answer isn't valid"))?;
            self.introduced = true;
        }
        self.seen = Instant::now();
        Ok(worker)
    }

    async fn way(&self) -> Result<lan::Way> {
        lan::find(&self.app).await.map_err(|e| anyhow!(e))
    }

    /// A new token for the agent: only the hash of the last one is stored. The agent may open a stream before it has answered,
    /// and the submitter keeps the `id_shift` of the first one.
    fn new_token(&self, id: &JobId, way: &lan::Way, id_shift: u32) -> Result<Data> {
        let token = random_token();
        let agent_hash = hash(&token);
        self.app.db.set_job_token(id, &agent_hash)?;
        if let Some(live) = self.app.jobs.get(id) {
            let mut seat = live.seat.lock().unwrap();
            if let Some((_, export_path)) = seat.given.clone() {
                seat.on_worker = Some(OnWorker {
                    agent_hash,
                    id_shift,
                    export_path,
                });
            }
        }
        Ok(data(way, token))
    }

    // ---- start ----

    /// Gives the next job to the agent, and stays with it until it is over.
    async fn start(&mut self, live: &Arc<Live>, worker: &Worker) -> Result<()> {
        if std::mem::replace(&mut live.seat.lock().unwrap().taken, true) {
            // Somebody has just ended it.
            return Ok(());
        }
        let way = match self.way().await {
            Ok(way) => way,
            Err(e) => {
                let e = Outcome::failed(State::Failed, Reason::LanUnreachable, format!("{e:#}"));
                return self.over_before_it_began(live, e);
            }
        };
        let env = match self.env(live).await {
            Ok(Some(env)) => env,
            Ok(None) => {
                // The submitter went away. It waits again.
                live.change(|v| v.ask = None);
                self.give_back(live);
                return Ok(());
            }
            Err(outcome) => return self.over_before_it_began(live, outcome),
        };

        match self.share(live, worker) {
            Ok(Ok(share)) => self.give(live, worker, &way, env, share).await,
            Ok(Err(outcome)) => self.over_before_it_began(live, outcome),
            Err(e) => self.not_given(live, e),
        }
    }

    /// What the job gets, as its key and machine are now, or why it may not run. An error is nothing of the job's.
    fn share(&self, live: &Live, worker: &Worker) -> Result<Result<Share, Outcome>> {
        let no = |reason, why: &str| Ok(Err(Outcome::failed(State::Failed, reason, why)));
        // Only revoking a key deletes it while it has jobs.
        let key = self.app.db.job_key(live.key_id)?;
        let Some(key) = key.and_then(|k| Permissions::read(&k.permissions)) else {
            return no(Reason::KeyRevoked, "the key was revoked, or can't be read");
        };
        // The key may have lost it since, or the image may need one now.
        let login = match logins::for_job(&self.app.db, &key, &live.spec.image)? {
            Ok(login) => login,
            Err(refused) => return no(refused.reason, &refused.message),
        };
        if login.is_some() && !worker.logins {
            // It doesn't wait: the jobs after it can run.
            return no(Reason::MachineNotAccepting, NO_LOGINS);
        }
        let machine = self.app.db.job_machine(&self.machine)?;
        let port = self
            .port(worker)?
            .context("every port of the agent is in use")?;
        Ok(Ok(Share {
            limits: machine.limits.and(key.limits),
            login,
            port,
        }))
    }

    /// Something of Driftwatch's failed before the agent was told. A job waits again, and a test never waits.
    fn not_given(&self, live: &Arc<Live>, e: anyhow::Error) -> Result<()> {
        if live.test.is_some() {
            let failed = Outcome::failed(State::Failed, Reason::Internal, format!("{e:#}"));
            return self.over_before_it_began(live, failed);
        }
        live.change(|v| v.ask = None);
        self.give_back(live);
        Err(e)
    }

    /// The agent gets it now.
    async fn give(
        &mut self,
        live: &Arc<Live>,
        worker: &Worker,
        way: &lan::Way,
        env: BTreeMap<String, Secret>,
        share: Share,
    ) -> Result<()> {
        let Share {
            limits,
            login,
            port,
        } = share;
        let (cpus, memory_mb, got) = limits::at_start(&live.spec, limits, worker);
        let export_path = format!("/{}", random_token());
        if let Some(test) = &live.test
            && let Err(e) = test.serve(worker.id_shift, &export_path)
        {
            return self.not_given(live, e.into());
        }
        let token = random_token();
        let agent_hash = hash(&token);
        let given = Given {
            port,
            export_path: &export_path,
            agent_hash: &agent_hash,
            got,
        };
        if let Err(e) = self.app.db.give_job(&live.id, &given) {
            return self.not_given(live, e);
        }
        {
            let mut seat = live.seat.lock().unwrap();
            seat.given = Some((port, export_path.clone()));
            seat.on_worker = Some(OnWorker {
                agent_hash,
                id_shift: worker.id_shift,
                export_path: export_path.clone(),
            });
        }
        live.change(|v| {
            v.state = State::Preparing;
            v.detail = None;
            v.ask = None;
        });
        let spec = &live.spec;
        let job = StartJob {
            image: spec.image.clone(),
            args: spec.args.clone(),
            env,
            workdir: spec.workdir.clone(),
            user: spec.user,
            mounts: mounts(spec),
            scratch: spec.scratch.clone(),
            network: spec.network,
            cpus,
            memory_mb,
            timeout: got.timeout,
            port,
            export_path: Secret(export_path),
            data: data(way, token),
            test: live.test.is_some(),
            login,
        };
        self.carry_on(live, Some(job)).await
    }

    /// A test, from its beginning to its end. It fails where a job would wait.
    async fn test(&mut self, live: &Arc<Live>) -> Result<()> {
        if std::mem::replace(&mut live.seat.lock().unwrap().taken, true) {
            return Ok(());
        }
        self.waiting(&Why::new(probe::BUSY));
        let done = match self.before_test(live).await {
            Ok((worker, way, port)) => {
                let share = Share {
                    limits: limits::Limits::default(),
                    login: None,
                    port,
                };
                self.give(live, &worker, &way, BTreeMap::new(), share).await
            }
            Err((part, why)) => {
                if let Some(test) = &live.test {
                    test.fails_at(part);
                }
                let failed = Outcome::failed(State::Failed, Reason::Internal, why);
                self.over_before_it_began(live, failed)
            }
        };
        self.waiting(&Why::default());
        done
    }

    /// Everything that a test needs, or what is wrong.
    async fn before_test(
        &mut self,
        live: &Arc<Live>,
    ) -> Result<(Worker, lan::Way, u16), (Part, String)> {
        let machine = |e: anyhow::Error| (Part::Machine, format!("{e:#}"));
        let test = live.test.as_ref().context("not a test").map_err(machine)?;
        if let Some(why) = turn_on::shutting_down(&self.app, &self.machine).map_err(machine)? {
            return Err((Part::Machine, why.detail.unwrap_or_default()));
        }
        let worker = self.hello(None).await.map_err(machine)?;
        if !worker.ready {
            let why = worker.problem.unwrap_or_else(|| "no reason given".into());
            return Err((Part::Machine, format!("it isn't ready for jobs: {why}")));
        }
        if !worker.tests {
            return Err((Part::Machine, TOO_OLD.into()));
        }
        let agent = self.agent().await.map_err(machine)?;
        if let Target::Remote(agent) = &agent.target {
            let time = agent.response_time().await.map_err(machine)?;
            probe::answered(&self.app, live, time);
        }
        let way = self
            .way()
            .await
            .map_err(|e| (Part::Lan, format!("{e:#}")))?;
        probe::found_lan(&self.app, live, way.address);
        let port = self.port(&worker).map_err(machine)?;
        let port =
            port.ok_or_else(|| (Part::Machine, "every port of its agent is in use".into()))?;
        let here = |e: String| (Part::Driftwatch, e);
        test.make_files(&self.app.jobs.shm).await.map_err(here)?;
        let now = crate::control::db::now();
        let mut ports = self.app.jobs.tested_ports.lock().unwrap();
        ports.insert((self.machine.clone(), port), now);
        Ok((worker, way, port))
    }

    /// The job waits again. If its end was decided in between, that was left to this task.
    fn give_back(&self, live: &Arc<Live>) {
        {
            let mut seat = live.seat.lock().unwrap();
            (seat.taken, seat.given, seat.on_worker) = (false, None, None);
        }
        // `decide` looks at `taken` after it has decided, so exactly one of the two ends the job.
        if let Some(outcome) = live.outcome()
            && !std::mem::replace(&mut live.seat.lock().unwrap().taken, true)
        {
            end(&self.app, live, &outcome, true);
        }
    }

    fn over_before_it_began(&self, live: &Arc<Live>, outcome: Outcome) -> Result<()> {
        decide(&self.app, live, outcome);
        let outcome = live.outcome().context("it was just decided")?;
        end(&self.app, live, &outcome, true);
        Ok(())
    }

    /// The values of the variables. They are asked for even if there are none: a submitter that never learnt of this job
    /// can't answer, and has submitted another one. `None` if it went away.
    async fn env(&self, live: &Live) -> Result<Option<BTreeMap<String, Secret>>, Outcome> {
        let mut answers = live.answered.lock().await;
        while answers.try_recv().is_ok() {}
        live.change(|v| v.ask = Some(Ask::Env));
        let (mut attached, mut decided) = (live.attached.subscribe(), live.decided.subscribe());
        let answer = tokio::select! {
            answer = answers.recv() => answer,
            () = until(&mut attached, Option::is_none) => return Ok(None),
            () = until(&mut decided, Option::is_some) => return Ok(None),
            () = tokio::time::sleep(self.app.jobs.times.answer) => None,
        };
        let bad = |m: &str| Err(Outcome::failed(State::Failed, Reason::BadRequest, m));
        let Some(Answer::Env(env)) = answer else {
            return bad("the submitter didn't send the job's variables");
        };
        let mut names = live.spec.env_names.clone();
        names.sort_unstable();
        // Without the names: a mistake may have put a value there.
        if !names.iter().eq(env.keys()) {
            return bad("the variables aren't the ones that the job named");
        }
        Ok(Some(env))
    }

    /// The one that was unused the longest: the kernel shares its client between mounts with the same address and port.
    fn port(&self, worker: &Worker) -> Result<Option<u16>> {
        let used = self.app.db.job_ports(&self.machine)?;
        let tested = self.app.jobs.tested_ports.lock().unwrap();
        let last = |port: u16| {
            let job = used.iter().find(|(p, _)| *p == port).map(|(_, at)| *at);
            job.max(tested.get(&(self.machine.clone(), port)).copied())
        };
        let taken = |port: u16| worker.jobs.iter().any(|j| j.port == port);
        Ok(worker
            .ports
            .iter()
            .filter(|p| !taken(*p))
            .min_by_key(|p| last(*p)))
    }

    // ---- until the end ----

    /// Stays with a job that the agent has, or gets now, until nothing of it is left there.
    async fn carry_on(&mut self, live: &Arc<Live>, job: Option<StartJob>) -> Result<()> {
        let outcome = match self.follow(live, job).await? {
            Followed::Decided(outcome) => outcome,
            Followed::Again => {
                self.app.db.take_job_back(&live.id)?;
                live.change(|v| v.state = State::Queued);
                self.give_back(live);
                return Ok(());
            }
        };
        // Otherwise its log comes first, since it goes with the container.
        let times = self.app.jobs.times;
        let mut for_log = if outcome.at_once() {
            times.last_look
        } else {
            times.answer
        };
        if !outcome.at_once() && live.is_attached() && live.view.borrow().started_at.is_some() {
            let mut logged = live.logged.subscribe();
            let mut attached = live.attached.subscribe();
            tokio::select! {
                () = until(&mut logged, |l| *l) => {}
                () = until(&mut attached, Option::is_none) => {}
                () = tokio::time::sleep(times.answer) => {
                    tracing::info!("job {}: the submitter may not have its last log lines", live.id);
                    // It may be the way to the log that doesn't work, and that has had its time.
                    for_log = times.last_look;
                }
            }
        }
        let removed = loop {
            // What a test printed is read already.
            let for_log = live.test.is_none().then_some(for_log);
            match self.remove(&live.id, for_log).await {
                Ok(()) => break true,
                Err(e) => {
                    tracing::debug!("job {}: can't remove it yet: {e:#}", live.id);
                    live.detail(format!("waiting for the machine to remove it: {e:#}"));
                }
            }
            if self.seen.elapsed() > self.app.jobs.times.machine_lost {
                // What is left there goes when the machine is back.
                break false;
            }
            tokio::time::sleep(self.app.jobs.times.retry).await;
        };
        end(&self.app, live, &outcome, removed);
        Ok(())
    }

    /// `for_log`: how long reading the end of its log may take. `None`: it isn't stored.
    async fn remove(&mut self, id: &JobId, for_log: Option<Duration>) -> Result<()> {
        // First: an agent that gets the list of jobs removes this one too, since it isn't in it any more.
        if let Some(limit) = for_log {
            self.keep_log(id, limit).await?;
        }
        // Without asking how the agent is: while a mount hangs, Docker says nothing about its container, and so the agent
        // doesn't answer. This makes the port dead, which ends the mount.
        let Err(e) = self.delete(id).await else {
            return Ok(());
        };
        if !e.is(StatusCode::CONFLICT) {
            return Err(e.into());
        }
        // It has restarted, and doesn't know yet which jobs exist.
        self.introduced = false;
        self.hello(None).await?;
        Ok(self.delete(id).await?)
    }

    async fn delete(&mut self, id: &JobId) -> Result<(), Refused> {
        let machine = self.agent().await.map_err(Refused::silent)?;
        let Target::Remote(agent) = &machine.target else {
            return Err(Refused::silent("only machines with an agent can run jobs"));
        };
        let path = format!("/v1/jobs/{id}");
        let removed = agent
            .ask_job(Method::DELETE, &path, None::<&()>, REMOVE)
            .await;
        if removed
            .as_ref()
            .map_or_else(|e| e.status.is_some(), |_| true)
        {
            self.seen = Instant::now();
        }
        removed.map(drop)
    }

    /// Stores the end of the job's log. An error only if the agent is away: then the job can't be removed either, and there is
    /// another try. Nothing else keeps a job from being removed.
    async fn keep_log(&self, id: &JobId, limit: Duration) -> Result<()> {
        let db = &self.app.db;
        if db.has_whole_job_log(id).unwrap_or(false) {
            return Ok(());
        }
        let machine = self.agent().await?;
        let log = logs::read(&machine, id, limit, self.app.jobs.times.retry).await?;
        // Without a container, its log is gone.
        let log = log.unwrap_or_else(|| logs::JobLog {
            end_missing: true,
            ..logs::JobLog::default()
        });
        let store = || {
            let started = db.job(id)?.is_some_and(|row| row.started_at.is_some());
            if log.text.is_empty() && !started {
                // There never was one.
                return Ok(());
            }
            db.store_job_log(id, &log)
        };
        if let Err(e) = store() {
            tracing::error!("job {id}: couldn't store its log: {e:#}");
        }
        Ok(())
    }

    /// Until it is decided how the job ends. `job`: the agent doesn't have it yet.
    async fn follow(&mut self, live: &Arc<Live>, mut job: Option<StartJob>) -> Result<Followed> {
        let mut decided = live.decided.subscribe();
        // Whether the agent may have got it, without saying so.
        let mut sent = false;
        loop {
            if let Some(outcome) = live.outcome() {
                return Ok(Followed::Decided(outcome));
            }
            let id = live.id.clone();
            let step = async {
                let unsent = (job.is_some() && !sent).then_some(&id);
                let worker = self.hello(unsent).await?;
                if !worker.jobs.iter().any(|j| j.id == id) {
                    let Some(start) = &job else {
                        return Ok(Some(self.missing(live)));
                    };
                    sent = true;
                    if let Some(refused) = self.post(&id, start).await? {
                        return Ok(Some(Followed::Decided(refused)));
                    }
                }
                // It has the job, with the values of its variables.
                job = None;
                self.app.db.forget_job_args(&id)?;
                self.events(live)
                    .await
                    .map(|ended| ended.map(Followed::Decided))
            };
            let step: Result<Option<Followed>> = tokio::select! {
                step = step => step,
                () = until(&mut decided, Option::is_some) => continue,
            };
            match step {
                Ok(Some(Followed::Decided(outcome))) => {
                    decide(&self.app, live, outcome);
                    continue;
                }
                Ok(Some(Followed::Again)) => return Ok(Followed::Again),
                // The events ended, without an end of the job.
                Ok(None) => {}
                Err(e) => {
                    tracing::debug!("job {}: {e:#}", live.id);
                    live.detail(format!("the machine doesn't answer: {e:#}"));
                }
            }
            if self.seen.elapsed() > self.app.jobs.times.machine_lost {
                let lost = Outcome::failed(
                    State::Failed,
                    Reason::MachineLost,
                    "the machine didn't answer for too long",
                );
                decide(&self.app, live, lost);
                continue;
            }
            tokio::select! {
                () = tokio::time::sleep(self.app.jobs.times.retry) => {}
                () = until(&mut decided, Option::is_some) => {}
            }
        }
    }

    /// An agent that knows which jobs exist doesn't have this one.
    fn missing(&self, live: &Live) -> Followed {
        // A test doesn't begin again: nobody knows what it has measured.
        if live.view.borrow().state == State::Preparing && live.test.is_none() {
            // Driftwatch restarted right before the agent would have got it.
            return Followed::Again;
        }
        Followed::Decided(Outcome::failed(
            State::Failed,
            Reason::Internal,
            "the machine's agent no longer has the job",
        ))
    }

    /// Returns how the job ended if the agent doesn't want it. An error if it didn't answer.
    async fn post(&mut self, id: &JobId, job: &StartJob) -> Result<Option<Outcome>> {
        let machine = self.agent().await?;
        let Target::Remote(agent) = &machine.target else {
            return Err(anyhow!("only machines with an agent can run jobs"));
        };
        let path = format!("/v1/jobs/{id}");
        match agent.ask_job(Method::POST, &path, Some(job), QUICK).await {
            Ok(_) => Ok(None),
            Err(e) if e.status.is_none() => Err(e.into()),
            Err(e) => Ok(Some(Outcome::failed(
                State::Failed,
                e.reason.unwrap_or(Reason::Internal),
                e.message,
            ))),
        }
    }

    /// Follows the agent's events. `None` if they end before the job does.
    async fn events(&mut self, live: &Live) -> Result<Option<Outcome>> {
        let machine = self.agent().await?;
        let Target::Remote(agent) = &machine.target else {
            return Err(anyhow!("only machines with an agent can run jobs"));
        };
        let path = format!("/v1/jobs/{}/events", live.id);
        let response = timeout(QUICK, agent.send_job(Method::GET, &path, None::<&()>))
            .await
            .context("the agent didn't answer in time")??;
        let mut lines = std::pin::pin!(http::lines(response.into_body()));
        loop {
            let line = match timeout(self.app.jobs.times.ping_limit, lines.next()).await {
                Ok(Some(Ok(line))) => line,
                Ok(Some(Err(_)) | None) => return Ok(None),
                Err(_) => return Err(anyhow!("its events stopped")),
            };
            self.seen = Instant::now();
            // Anything else is a ping.
            let Ok(status) = serde_json::from_slice::<Status>(&line) else {
                continue;
            };
            if let Some(outcome) = self.news(live, status).await? {
                return Ok(Some(outcome));
            }
        }
    }

    async fn news(&self, live: &Live, status: Status) -> Result<Option<Outcome>> {
        let state = match status.phase {
            Phase::Preparing => State::Preparing,
            Phase::Running => State::Running,
            Phase::Finishing | Phase::Ended => State::Finishing,
            // Only this task removes a job, and it isn't here then.
            Phase::Removing => return Ok(None),
        };
        self.app.db.set_job_state(
            &live.id,
            state,
            status.started_at.map(|t| t / 1_000_000),
            status.image_id.as_deref(),
        )?;
        live.change(|v| {
            v.state = state;
            v.detail = status.detail;
            v.started_at = v.started_at.or(status.started_at);
        });
        if status.phase != Phase::Ended {
            return Ok(None);
        }
        if let Some(test) = &live.test {
            let machine = self.agent().await?;
            let times = self.app.jobs.times;
            let log = logs::read(&machine, &live.id, times.answer, times.retry).await?;
            let failed = status
                .reason
                .map(|r| (r, status.message.unwrap_or_default()));
            return Ok(Some(test.result(&self.app, live, failed, log).await));
        }
        if let Some(reason) = status.reason {
            return Ok(Some(Outcome {
                state: State::Failed,
                code: status.exit_code,
                reason: Some(reason),
                message: status.message,
            }));
        }
        // Every write has arrived in the submitter's files. They still have to get to its disk.
        let mut answers = live.answered.lock().await;
        while answers.try_recv().is_ok() {}
        live.change(|v| v.ask = Some(Ask::Sync));
        // The submitter may be away: then the clock for that decides.
        let error = loop {
            match answers.recv().await {
                Some(Answer::Synced(error)) => break error,
                Some(Answer::Env(_)) => {}
                None => return Err(anyhow!("nobody can answer")),
            }
        };
        live.change(|v| v.ask = None);
        Ok(Some(match error {
            Some(e) => Outcome {
                state: State::Failed,
                code: status.exit_code,
                reason: Some(Reason::WritesUnconfirmed),
                message: Some(format!(
                    "the submitter couldn't write its files to disk: {e}"
                )),
            },
            None => Outcome {
                state: State::Done,
                code: status.exit_code,
                reason: None,
                message: status
                    .oom_killed
                    .then(|| "the job ran out of memory".into()),
            },
        }))
    }
}

fn data(way: &lan::Way, token: String) -> Data {
    Data {
        address: way.address,
        server_name: way.server_name.clone(),
        ca: way.ca.clone(),
        token: Secret(token),
    }
}
