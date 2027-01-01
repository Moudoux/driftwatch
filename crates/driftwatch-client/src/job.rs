//! One job: its control stream, which connects again by itself, and the streams that serve its files.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use driftwatch_proto::log::{self, Seen};
use driftwatch_proto::{
    FromSubmitter, LogStream, PING_EVERY, PING_LIMIT, Reason, Secret, State, Submit, ToSubmitter,
    User, VERSION, parse, to_line,
};
use hyper::StatusCode;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, WriteHalf};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, sleep, timeout};

use crate::connect::{Failed, Server, Stream};
use crate::files::{FileServer, OpenFiles, Worker};
use crate::{Error, Exit};

/// Driftwatch may be away this long, for example while it is updated. After it, the job is given up: Driftwatch itself does
/// the same once it is back.
const GIVE_UP: Duration = Duration::from_secs(600);
/// For the first connection: a program wants to know soon that it doesn't work.
const SUBMIT: Duration = Duration::from_secs(30);
/// Between two attempts. It grows from the first to the second.
const PAUSE: (Duration, Duration) = (Duration::from_millis(250), Duration::from_secs(5));
/// For a job that was dropped, until Driftwatch says that it is gone.
const CANCEL: Duration = Duration::from_secs(60);
const MAX_LINE: u64 = 1 << 20;
/// Log lines that are kept for a program that doesn't read them.
const MAX_EVENTS: usize = 10_000;

/// What happens to a job.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// `detail` is for people, such as why the job waits.
    State {
        state: State,
        detail: Option<String>,
    },
    Log {
        stream: LogStream,
        /// RFC 3339.
        at: String,
        text: String,
    },
    /// So many lines were dropped, since the program didn't read them.
    LogsSkipped(u64),
}

#[derive(Default)]
struct Events {
    queue: Mutex<(VecDeque<Event>, u64)>,
    new: Notify,
}

impl Events {
    fn push(&self, event: Event) {
        let mut queue = self.queue.lock().unwrap();
        if queue.0.len() >= MAX_EVENTS {
            let oldest = queue.0.iter().position(|e| matches!(e, Event::Log { .. }));
            queue.0.remove(oldest.unwrap_or(0));
            queue.1 += 1;
        }
        queue.0.push_back(event);
        drop(queue);
        self.new.notify_one();
    }

    fn pop(&self) -> Option<Event> {
        let mut queue = self.queue.lock().unwrap();
        match std::mem::take(&mut queue.1) {
            0 => queue.0.pop_front(),
            skipped => Some(Event::LogsSkipped(skipped)),
        }
    }
}

type Ended = Option<Result<Exit, Error>>;

/// A job that was accepted. It ends when this is dropped: its files are served from here.
pub struct Job {
    id: String,
    events: Arc<Events>,
    ended: watch::Receiver<Ended>,
    /// Dropping it cancels the job too.
    cancel: mpsc::Sender<()>,
}

impl Job {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The next state or log line. `None` once the job is over.
    pub async fn next(&mut self) -> Option<Event> {
        loop {
            if let Some(event) = self.events.pop() {
                return Some(event);
            }
            if self.ended.borrow().is_some() {
                // What came right before the end.
                return self.events.pop();
            }
            tokio::select! {
                () = self.events.new.notified() => {}
                _ = self.ended.changed() => {}
            }
        }
    }

    /// Until the job is over, and every write it made is in the files. An error means that nobody knows how it ended. In
    /// either case its files aren't served any more.
    pub async fn wait(&mut self) -> Result<Exit, Error> {
        match self.ended.wait_for(Option::is_some).await {
            Ok(ended) => ended.clone().expect("it was just there"),
            Err(_) => Err(Error::Connection("the job's task is gone".into())),
        }
    }

    /// Asks for the end of the job. [`wait`](Self::wait) says when it is gone.
    pub fn cancel(&self) {
        let _ = self.cancel.try_send(());
    }
}

/// What a control stream needs over and over.
struct Run {
    server: Arc<Server>,
    submit: Submit,
    env: BTreeMap<String, Secret>,
    /// Until the first `open` says where the worker has them.
    files: Option<OpenFiles>,
    /// How many stored answers, if a test wants another number.
    answers: Option<usize>,
    serving: Option<FileServer>,
    streams: JoinSet<()>,
    events: Arc<Events>,
    /// The job's id and token.
    job: Option<(String, Secret)>,
    /// The log lines that came.
    seen: Seen,
    accepted: Option<oneshot::Sender<Result<String, Error>>>,
    /// A sync can take long, and pings have to go on.
    syncing: Option<JoinHandle<Option<String>>>,
    /// How it went. A second one would say that all is well: it has nothing left to do.
    synced: Option<Option<String>>,
    cancelled: bool,
    /// Driftwatch has said something on this connection.
    heard: bool,
}

/// How one control stream ended.
enum Broke {
    /// It may go on with a new one.
    Connection(String),
    Over(Result<Exit, Error>),
}

pub async fn submit(
    server: Arc<Server>,
    submit: Submit,
    env: BTreeMap<String, Secret>,
    files: OpenFiles,
    answers: Option<usize>,
) -> Result<Job, Error> {
    let (accepted, answer) = oneshot::channel();
    let (cancel, cancelled) = mpsc::channel(1);
    let (ended_tx, ended) = watch::channel(None);
    let events = Arc::new(Events::default());
    let run = Run {
        server,
        submit,
        env,
        files: Some(files),
        answers,
        serving: None,
        streams: JoinSet::new(),
        events: Arc::clone(&events),
        job: None,
        seen: Seen::default(),
        accepted: Some(accepted),
        syncing: None,
        synced: None,
        cancelled: false,
        heard: false,
    };
    // If this future is dropped, so is `cancel`, and the job ends.
    tokio::spawn(async move {
        let end = run.run(cancelled).await;
        ended_tx.send_replace(Some(end));
    });
    let id = match answer.await {
        Ok(answer) => answer?,
        Err(_) => return Err(Error::Connection("the job's task is gone".into())),
    };
    Ok(Job {
        id,
        events,
        ended,
        cancel,
    })
}

impl Run {
    async fn run(mut self, mut cancel: mpsc::Receiver<()>) -> Result<Exit, Error> {
        let mut end = self.connections(&mut cancel).await;
        // No more calls can come in, and those that did have run: a write never lands after `wait` has returned.
        self.streams.shutdown().await;
        if let Some(server) = self.serving.take() {
            server.finish().await;
            if let Err(e) = server.clean_up().await {
                tracing::warn!("the job's .nfs files may still be there: {e}");
            }
        }
        // Driftwatch may not have heard of it.
        if let (Ok(exit), Some(Some(error))) = (&mut end, self.synced)
            && exit.state == State::Done
        {
            exit.state = State::Failed;
            exit.reason = Some(Reason::WritesUnconfirmed);
            exit.message = Some(error);
        }
        if let Some(accepted) = self.accepted.take() {
            let error = match &end {
                Err(e) => e.clone(),
                Ok(exit) => Error::Refused {
                    reason: exit.reason.unwrap_or(Reason::Unknown),
                    message: exit.message.clone().unwrap_or_default(),
                },
            };
            let _ = accepted.send(Err(error));
        }
        end
    }

    async fn connections(&mut self, cancel: &mut mpsc::Receiver<()>) -> Result<Exit, Error> {
        let mut pause = PAUSE.0;
        let mut since = Instant::now();
        loop {
            self.heard = false;
            let why = match self.connection(cancel).await {
                Broke::Over(end) => return end,
                Broke::Connection(why) => why,
            };
            tracing::debug!("the job's control stream: {why}");
            if self.heard {
                // It had worked, however short.
                (pause, since) = (PAUSE.0, Instant::now());
            }
            let limit = match (&self.job, self.cancelled) {
                (None, _) => SUBMIT,
                (_, true) => CANCEL,
                _ => GIVE_UP,
            };
            if since.elapsed() + pause > limit {
                return Err(Error::Connection(why));
            }
            sleep(pause).await;
            pause = (pause * 2).min(PAUSE.1);
        }
    }

    /// One control stream, from its request to its end.
    async fn connection(&mut self, cancel: &mut mpsc::Receiver<()>) -> Broke {
        if self.job.is_none()
            && self
                .accepted
                .as_ref()
                .is_none_or(oneshot::Sender::is_closed)
        {
            // Nobody waits for it any more.
            return Broke::Over(Err(Error::Connection("the job was given up".into())));
        }
        let token = self.job.as_ref().map(|(_, token)| token);
        let server = Arc::clone(&self.server);
        let stream = match server.stream("/api/v1/jobs/attach", token).await {
            Ok(stream) => stream,
            Err(Failed::Connection(why)) => return Broke::Connection(why),
            Err(Failed::Refused(StatusCode::UNAUTHORIZED)) => {
                return Broke::Over(Err(Error::KeyRefused));
            }
            // Such as a proxy whose server is away.
            Err(Failed::Refused(status)) => return Broke::Connection(format!("HTTP {status}")),
        };
        let first = match &self.job {
            None => FromSubmitter::Submit(Box::new(self.submit.clone())),
            Some((job, _)) => FromSubmitter::Resume {
                version: VERSION,
                job: job.clone(),
                logs_after: self.seen.go_on().map(log::text),
            },
        };
        let (from, to) = tokio::io::split(stream);
        let (tx, mut lines) = mpsc::channel(64);
        let _reader = Abort(tokio::spawn(read(from, tx)).abort_handle());
        let mut to = Writer(to);
        if to.say(&first).await.is_err() {
            return Broke::Connection("it closed at once".into());
        }
        if self.cancelled && to.say(&FromSubmitter::Cancel).await.is_err() {
            return Broke::Connection("it closed at once".into());
        }
        let mut tick = tokio::time::interval(Duration::from_secs(PING_EVERY));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let limit = Duration::from_secs(PING_LIMIT);
        let mut heard = Instant::now();
        loop {
            let said = tokio::select! {
                line = lines.recv() => {
                    heard = Instant::now();
                    let Some(line) = line else {
                        return Broke::Connection("the connection closed".into());
                    };
                    match parse::<ToSubmitter>(&line) {
                        Ok(Some(message)) => match self.message(message) {
                            Next::Nothing => Ok(()),
                            Next::Say(answer) => to.say(&answer).await,
                            Next::Over(exit) => return Broke::Over(Ok(exit)),
                        },
                        Ok(None) => Ok(()),
                        Err(e) => return Broke::Connection(e.to_string()),
                    }
                }
                _ = tick.tick() => to.say(&FromSubmitter::Ping).await,
                // Also when the job is dropped.
                _ = cancel.recv(), if !self.cancelled => {
                    self.cancelled = true;
                    to.say(&FromSubmitter::Cancel).await
                }
                () = tokio::time::sleep_until(heard + limit) => {
                    return Broke::Connection("Driftwatch stopped answering".into());
                }
                error = synced(&mut self.syncing), if self.syncing.is_some() => {
                    self.syncing = None;
                    self.synced = Some(error.clone());
                    to.say(&FromSubmitter::Synced { error }).await
                }
                // So that those that have ended don't pile up.
                Some(_) = self.streams.join_next() => Ok(()),
            };
            if said.is_err() {
                return Broke::Connection("the connection broke".into());
            }
        }
    }

    fn message(&mut self, message: ToSubmitter) -> Next {
        self.heard = true;
        match message {
            ToSubmitter::Accepted { job, token } => {
                if let Some(accepted) = self.accepted.take()
                    && accepted.send(Ok(job.clone())).is_err()
                {
                    self.cancelled = true;
                }
                self.job = Some((job, token));
                if self.cancelled {
                    return Next::Say(FromSubmitter::Cancel);
                }
            }
            ToSubmitter::State { state, detail } => {
                self.events.push(Event::State { state, detail });
            }
            ToSubmitter::Log { stream, at, text } => {
                if self.seen.is_new(log::micros(&at).unwrap_or_default()) {
                    self.events.push(Event::Log { stream, at, text });
                }
            }
            ToSubmitter::SendEnv => {
                let variables = self.env.clone();
                return Next::Say(FromSubmitter::Env { variables });
            }
            ToSubmitter::Open {
                conn,
                id_shift,
                export_path,
            } => self.open(conn, id_shift, export_path),
            ToSubmitter::Sync => {
                if let Some(error) = self.synced.clone() {
                    return Next::Say(FromSubmitter::Synced { error });
                }
                if self.syncing.is_none() {
                    let server = self.serving.clone();
                    self.syncing = Some(tokio::spawn(async move {
                        // Without a server, it never used its files.
                        let synced = server?.sync().await;
                        synced.err().map(|e| e.to_string())
                    }));
                }
            }
            ToSubmitter::Exit {
                state,
                code,
                reason,
                message,
                log_incomplete,
            } => {
                return Next::Over(Exit {
                    state,
                    code,
                    reason,
                    message,
                    log_incomplete,
                });
            }
            ToSubmitter::Ping | ToSubmitter::Unknown => {}
        }
        Next::Nothing
    }

    /// Serves one more stream of the worker's kernel.
    fn open(&mut self, conn: String, id_shift: u32, export_path: Secret) {
        if let Some(files) = self.files.take() {
            let worker = Worker {
                id_shift,
                export_path: export_path.0,
                image_user: self.submit.user == User::Image,
            };
            let served = match self.answers {
                Some(answers) => files.serve_keeping(&worker, answers),
                None => files.serve(&worker),
            };
            match served {
                Ok(server) => self.serving = Some(server),
                Err(e) => tracing::error!("the job's files can't be served: {e}"),
            }
        }
        let (Some(files), Some((job, token))) = (&self.serving, &self.job) else {
            return;
        };
        let (files, server, token) = (files.clone(), Arc::clone(&self.server), token.clone());
        let path = format!("/api/v1/jobs/{job}/data/{conn}");
        self.streams.spawn(async move {
            match server.stream(&path, Some(&token)).await {
                Ok(stream) => {
                    if let Err(e) = files.stream(stream).await {
                        tracing::debug!("a data stream ended: {e:#}");
                    }
                }
                // The worker asks for another one.
                Err(e) => tracing::debug!("no data stream: {e:?}"),
            }
        });
    }
}

/// Never ends if nothing is being synced.
async fn synced(syncing: &mut Option<JoinHandle<Option<String>>>) -> Option<String> {
    match syncing {
        Some(task) => task.await.unwrap_or_else(|e| Some(e.to_string())),
        None => std::future::pending().await,
    }
}

enum Next {
    Nothing,
    Say(FromSubmitter),
    Over(Exit),
}

struct Abort(AbortHandle);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Writer(WriteHalf<Stream>);

impl Writer {
    async fn say(&mut self, message: &FromSubmitter) -> Result<(), ()> {
        let line = to_line(message);
        let sent = async {
            self.0.write_all(line.as_bytes()).await?;
            self.0.flush().await
        };
        match timeout(Duration::from_secs(PING_LIMIT), sent).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(()),
        }
    }
}

/// A task of its own, since reading a line can't be interrupted without losing its start.
async fn read(from: tokio::io::ReadHalf<Stream>, tx: mpsc::Sender<Vec<u8>>) {
    let mut from = BufReader::new(from);
    loop {
        let mut line = Vec::new();
        let read = (&mut from)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await;
        if read.is_err() || line.last() != Some(&b'\n') || tx.send(line).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_reads_nothing_only_loses_log_lines() {
        let events = Events::default();
        let state = Event::State {
            state: State::Running,
            detail: None,
        };
        events.push(state.clone());
        for n in 0..MAX_EVENTS + 4 {
            events.push(Event::Log {
                stream: LogStream::Stdout,
                at: String::new(),
                text: n.to_string(),
            });
        }
        assert_eq!(events.pop(), Some(Event::LogsSkipped(5)));
        assert_eq!(events.pop(), Some(state));
        let Some(Event::Log { text, .. }) = events.pop() else {
            panic!("no line");
        };
        assert_eq!(text, "5");
    }
}
