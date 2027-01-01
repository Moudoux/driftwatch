//! The end of a job's log, stored here before the job's container is removed: Docker deletes the log with it.
//!
//! It is read once, through the routes that every agent has. `/v1/logs` gives the last lines, as many as it is asked for,
//! but then it follows a container that still runs, as one does whose job was cancelled. So that one is read up to the line
//! that was the newest when reading began, which `/v1/logs/range` knows.
//!
//! Stored is one line of text for each log line: `o` or `e` for stdout or stderr, the time in Unix microseconds, a space,
//! and the message. The limits count that text.

use std::collections::VecDeque;
use std::pin::pin;
use std::time::Duration;

use anyhow::{Result, anyhow};
use futures_util::StreamExt;
use tokio::time::{Instant, timeout_at};

use crate::control::machines::{Machine, Target};
use crate::http;
use crate::jobs::JobId;
use crate::jobs::docker_jobs::container_name;
use crate::model::{LogEvent, RangeLine, RangeQuery, StreamKind};

/// The most that is stored of one log.
pub const MAX_LOG: usize = 1 << 20;

/// What the agent is asked for first. Most logs are shorter, and for the others it says how long their lines are.
const FIRST: usize = 2000;
/// An empty line, as it is stored: with its stream, 16 digits, the space and the line break.
const SHORTEST: usize = 19;
/// This many lines are always more than `MAX_LOG`.
const MOST: usize = MAX_LOG / SHORTEST + 1;
/// Docker stores longer lines in parts of this size, and counts each part as a line. The agent cuts them off after the first.
const PART: usize = 16 << 10;
/// The agent starts a new line after this many parts.
const MAX_PARTS: usize = 5;
/// In microseconds: no line is stored this long after one that is newer (see `driftwatch_proto::log`).
const MARGIN: i64 = 1_000_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct JobLog {
    pub text: String,
    /// There was more before it.
    pub start_cut: bool,
    /// It couldn't be read up to its end.
    pub end_missing: bool,
}

impl JobLog {
    /// Each line with its stream and its time.
    pub fn lines(&self) -> impl Iterator<Item = (StreamKind, i64, &str)> {
        // Not `lines()`, which would take away a `\r` too.
        self.text.split_terminator('\n').filter_map(|line| {
            let (head, text) = line.split_once(' ')?;
            let (stream, time) = match head.strip_prefix('e') {
                Some(time) => (StreamKind::Stderr, time),
                None => (StreamKind::Stdout, head.strip_prefix('o')?),
            };
            Some((stream, time.parse().ok()?, text))
        })
    }
}

/// The last `MAX_LOG` bytes of what is pushed.
#[derive(Default)]
struct Tail {
    lines: VecDeque<String>,
    bytes: usize,
    /// Lines as Docker counts them, perhaps less than this.
    parts: usize,
    cut: bool,
}

fn is_long(text: &str) -> bool {
    // The agent may have taken a `\r` from its end.
    text.len() + 1 >= PART
}

/// Whether a line is the one that was the newest, or came after it. Its time alone doesn't say: others can have the same one,
/// and stdout and stderr can be stored in another order.
fn is_last(newest: &RangeLine, s: StreamKind, t: i64, m: &str) -> bool {
    // Of a long line, `newest` may have only the last part. All parts have the same time.
    let same = (newest.s, newest.t) == (s, t) && (newest.m == m || is_long(m));
    same || t > newest.t + MARGIN
}

impl Tail {
    fn push(&mut self, stream: StreamKind, time: i64, text: &str) {
        self.parts += if is_long(text) { MAX_PARTS } else { 1 };
        let stream = match stream {
            StreamKind::Stdout => 'o',
            StreamKind::Stderr => 'e',
        };
        // The agent never sends one with a line break. If it did, the rest would look like a line of its own.
        let line = format!("{stream}{time} {}\n", text.replace('\n', " "));
        self.bytes += line.len();
        self.lines.push_back(line);
        while self.bytes > MAX_LOG
            && let Some(first) = self.lines.pop_front()
        {
            self.bytes -= first.len();
            self.cut = true;
        }
    }

    /// After `asked` lines were asked for: how many it takes, if these aren't enough.
    fn needs(&self, asked: usize) -> Option<usize> {
        if self.cut || self.parts < asked || asked >= MOST {
            return None;
        }
        // Half as many again, since the earlier lines may be shorter. If that isn't enough either, all that can matter.
        let enough = MAX_LOG * self.lines.len() / self.bytes.max(1) * 3 / 2;
        Some(if asked == FIRST {
            enough.clamp(asked + 1, MOST)
        } else {
            MOST
        })
    }

    fn log(self, end_missing: bool) -> JobLog {
        JobLog {
            text: self.lines.into_iter().collect(),
            start_cut: self.cut,
            end_missing,
        }
    }
}

/// Why a log couldn't be read.
enum Failed {
    /// The agent can't be reached at all.
    Away(anyhow::Error),
    /// It is there, but Docker may not be, or the connection broke.
    Log(anyhow::Error),
}

/// Reads the end of a job's log, for at most `limit`. `None`: it has no container. An error if its agent is away, so that
/// nothing can be removed there either. Everything else gives what could be read.
pub async fn read(
    machine: &Machine,
    id: &JobId,
    limit: Duration,
    retry: Duration,
) -> Result<Option<JobLog>> {
    let by = Instant::now() + limit;
    let name = container_name(id);
    let mut asked = FIRST;
    // Read to the end, but there is more before it.
    let mut shorter: Option<Tail> = None;
    loop {
        let mut tail = Tail::default();
        let why = match timeout_at(by, last_lines(machine, &name, asked, &mut tail)).await {
            Ok(Ok(false)) => return Ok(None),
            Ok(Ok(true)) => match tail.needs(asked) {
                None => return Ok(Some(tail.log(false))),
                Some(more) => {
                    asked = more;
                    shorter = Some(tail);
                    continue;
                }
            },
            Ok(Err(Failed::Away(e))) if shorter.is_none() => return Err(e),
            Ok(Err(Failed::Away(e) | Failed::Log(e))) => e,
            Err(_) => anyhow!("it took too long"),
        };
        if let Some(mut tail) = shorter {
            tail.cut = true;
            return Ok(Some(tail.log(false)));
        }
        tracing::debug!("job {id}: its log can't be read: {why:#}");
        tokio::time::sleep(retry).await;
        if Instant::now() >= by {
            tracing::info!("job {id}: the end of its log is missing: {why:#}");
            return Ok(Some(tail.log(true)));
        }
    }
}

/// The last lines up to now, at most `count` as Docker counts them. `false`: there is no such container.
async fn last_lines(
    machine: &Machine,
    name: &str,
    count: usize,
    tail: &mut Tail,
) -> Result<bool, Failed> {
    let Target::Remote(agent) = &machine.target else {
        return Err(Failed::Log(anyhow!(
            "only machines with an agent can run jobs"
        )));
    };
    let path = format!("/v1/logs?containers={name}&tail={count}");
    let response = agent.get(&path).await.map_err(Failed::Away)?;
    if !response.status().is_success() {
        let e = match http::read_ok(response).await {
            Err(e) => e,
            Ok(_) => anyhow!("an answer without a log"),
        };
        return if format!("{e:#}").contains("no such container") {
            Ok(false)
        } else {
            Err(Failed::Log(e))
        };
    }
    let mut events = pin!(http::lines(response.into_body()));
    let mut began = false;
    // Of a container that runs: up to where it is read.
    let mut newest: Option<RangeLine> = None;
    while let Some(line) = events.next().await {
        let line = line.map_err(Failed::Log)?;
        match serde_json::from_slice::<LogEvent>(&line) {
            Ok(LogEvent::Line { s, t, m, .. }) => {
                tail.push(s, t, &m);
                if newest.as_ref().is_some_and(|n| is_last(n, s, t, &m)) {
                    return Ok(true);
                }
            }
            Ok(LogEvent::State { state, .. }) if state == "ping" => {}
            Ok(LogEvent::State { state, msg, .. }) if state == "error" => {
                return Err(Failed::Log(anyhow!(msg.unwrap_or(state))));
            }
            // The container's state comes first, and again once its log has ended.
            Ok(LogEvent::State { .. }) if began => return Ok(true),
            Ok(LogEvent::State { state, .. }) if state == "removed" => return Ok(false),
            Ok(LogEvent::State { state, .. }) => {
                began = true;
                if state == "running" {
                    let query = RangeQuery {
                        container: name.into(),
                        limit: 1,
                        ..RangeQuery::default()
                    };
                    let mut range = machine.logs_range(&query).await.map_err(Failed::Log)?;
                    newest = range.lines.pop();
                    if newest.is_none() {
                        // It has said nothing yet.
                        return Ok(true);
                    }
                }
            }
            Err(_) => {}
        }
    }
    Err(Failed::Log(anyhow!("the connection to the agent was lost")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: i64 = 1_798_761_600_000_000;

    #[test]
    fn lines_come_back_as_they_were() {
        let mut tail = Tail::default();
        let lines = [
            (StreamKind::Stdout, AT, "one"),
            (StreamKind::Stderr, AT - 5, ""),
            (
                StreamKind::Stdout,
                -1,
                " spaces  \u{1b}[1mand\u{1b}[0m\tmore\r",
            ),
            (StreamKind::Stderr, AT, "o123 not a line of its own"),
        ];
        for (stream, time, text) in lines {
            tail.push(stream, time, text);
        }
        tail.push(StreamKind::Stdout, AT, "a\no5 b");
        let log = tail.log(false);
        let read: Vec<_> = log.lines().collect();
        assert_eq!(read[..4], lines);
        assert_eq!(read[4..], [(StreamKind::Stdout, AT, "a o5 b")]);
        assert!(!log.start_cut);
        assert_eq!(JobLog::default().lines().count(), 0);
    }

    #[test]
    fn the_last_mebibyte_is_kept() {
        for text in ["", "x", &"y".repeat(1000)] {
            let mut tail = Tail::default();
            let size = SHORTEST + text.len();
            let fit = MAX_LOG / size;
            for n in 0..fit {
                tail.push(StreamKind::Stdout, AT + n as i64, text);
            }
            assert!(!tail.cut && tail.bytes == fit * size);
            tail.push(StreamKind::Stdout, AT + fit as i64, text);
            let log = tail.log(false);
            assert!(log.start_cut && log.text.len() <= MAX_LOG);
            let times: Vec<i64> = log.lines().map(|(_, t, _)| t - AT).collect();
            assert!(times.into_iter().eq(1..=fit as i64));
        }
    }

    #[test]
    fn where_a_log_that_goes_on_is_cut() {
        let newest = |m: &str| RangeLine {
            t: AT,
            s: StreamKind::Stdout,
            m: m.into(),
        };
        let (out, err) = (StreamKind::Stdout, StreamKind::Stderr);
        assert!(is_last(&newest("b"), out, AT, "b"));
        // At the same time, from the other stream, or a little newer but stored before it.
        assert!(!is_last(&newest("b"), out, AT, "a"));
        assert!(!is_last(&newest("b"), err, AT, "b"));
        assert!(!is_last(&newest("b"), err, AT + 500, "c"));
        // It was among those that had gone already.
        assert!(is_last(&newest("b"), err, AT + MARGIN + 1, "c"));
        // Docker gave only the end of a long line.
        assert!(is_last(&newest("end"), out, AT, &"x".repeat(PART)));
    }

    #[test]
    fn how_many_lines_it_takes() {
        let filled = |lines: usize, text: &str| {
            let mut tail = Tail::default();
            for n in 0..lines {
                tail.push(StreamKind::Stdout, AT + n as i64, text);
            }
            tail
        };
        assert_eq!(filled(FIRST - 1, "x").needs(FIRST), None, "all of it");
        let more = filled(FIRST, &"x".repeat(81)).needs(FIRST).unwrap();
        assert!((MAX_LOG / 100..MOST).contains(&more), "{more}");
        assert_eq!(filled(FIRST, "").needs(FIRST), Some(MOST));
        assert_eq!(filled(more, "x").needs(more), Some(MOST));
        assert_eq!(filled(MOST, "").needs(MOST), None);
        // It is full already.
        assert_eq!(filled(FIRST, &"x".repeat(1000)).needs(FIRST), None);
        // 1,999 lines, but Docker counts the long one more than once.
        let mut tail = filled(FIRST - 2, "x");
        tail.push(StreamKind::Stdout, AT, &"x".repeat(PART));
        assert!(tail.needs(FIRST).is_some());
    }
}
