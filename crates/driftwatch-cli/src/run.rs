//! `dw run`: one job, from its submission until nothing of it is left.

use std::io::ErrorKind;
use std::pin::pin;

use driftwatch_client::{Error, Event, Exit, Files, Job, JobBuilder, LogStream, State};

use crate::args::{Network, Run, User, variable};
use crate::output::{Line, Output, say, say_now};
use crate::signals::Signals;
use crate::{FAILED, UNKNOWN, key};

/// Whoever writes to a pipe that is closed ends with SIGPIPE.
const NO_READER: u8 = 128 + 13;

pub async fn run(args: Run) -> u8 {
    let quiet = args.quiet;
    let (job, mut signals) = match prepare(args) {
        Ok(ready) => ready,
        Err(why) => {
            say(&why);
            return FAILED;
        }
    };
    // Why it was cancelled, as an exit code.
    let mut cancelled = None;
    let submitted = {
        let mut submitting = pin!(job.submit());
        loop {
            tokio::select! {
                submitted = &mut submitting => break submitted,
                // Without waiting for the answer, the job could stand in the way of others for 2 minutes.
                code = signals.next() => match cancelled {
                    None => cancelled = Some(code),
                    Some(_) => return leave(),
                }
            }
            say_now(CANCELLING);
        }
    };
    let job = match submitted {
        Ok(job) => job,
        Err(e) => {
            say(&e.to_string());
            return cancelled.unwrap_or(FAILED);
        }
    };
    if cancelled.is_some() {
        job.cancel();
    }
    follow(job, signals, cancelled, quiet).await
}

const CANCELLING: &str =
    "cancelling the job, and waiting until it is gone. Once more leaves at once";

fn leave() -> u8 {
    say_now("left without waiting: nobody knows how the job ends");
    // For that thread. If stderr is stuck, nobody would see it anyway.
    std::thread::sleep(std::time::Duration::from_millis(50));
    UNKNOWN
}

fn prepare(args: Run) -> Result<(JobBuilder, Signals), String> {
    let mut words = args.image_and_command.into_iter();
    let mut job = key::client()?
        .job(words.next().ok_or("there is no image")?)
        .on(args.on)
        .args(words)
        .network(match args.network {
            Network::Internet => driftwatch_client::Network::Internet,
            Network::None => driftwatch_client::Network::None,
        });
    for arg in &args.env {
        let (name, value) = variable(arg, |name| std::env::var_os(name))?;
        job = job.env(name, value);
    }
    for mount in args.mounts {
        let files = Files::dir(mount.folder);
        let files = if mount.read_only {
            files.read_only()
        } else {
            files
        };
        job = job.mount(mount.target, files);
    }
    for path in args.scratch {
        job = job.scratch(path);
    }
    if let Some(User::Image) = args.user {
        job = job.image_user();
    }
    if let Some(path) = args.workdir {
        job = job.workdir(path);
    }
    if let Some(cpus) = args.cpus {
        job = job.cpus(cpus);
    }
    if let Some(memory) = args.memory {
        job = job.memory_mb(memory);
    }
    if let Some(time) = args.timeout {
        job = job.timeout(time);
    }
    if let Some(time) = args.start_within {
        job = job.start_within(time);
    }
    let signals = Signals::new().map_err(|e| format!("can't listen for signals: {e}"))?;
    Ok((job, signals))
}

async fn follow(mut job: Job, mut signals: Signals, mut cancelled: Option<u8>, quiet: bool) -> u8 {
    let mut output = Output::new();
    let lines = output.lines();
    let mut broken = false;
    if !quiet {
        let _ = lines.send(Line::Own(format!("job {}", job.id()))).await;
    }
    loop {
        let next = async {
            // First a place for the line, so that none is lost if a signal comes.
            let place = lines.reserve().await;
            (place, job.next().await)
        };
        let (place, event) = tokio::select! {
            code = signals.next() => {
                if cancelled.is_some() {
                    return leave();
                }
                cancelled = Some(code);
                job.cancel();
                say_now(CANCELLING);
                continue;
            }
            error = &mut output.broken, if !broken => {
                broken = true;
                let Ok(error) = error else { continue };
                // Without a reader, there is nobody to do it for.
                if cancelled.is_none() {
                    let closed = error.kind() == ErrorKind::BrokenPipe;
                    cancelled = Some(if closed { NO_READER } else { FAILED });
                    job.cancel();
                    say_now(format!("cancelling the job: stdout: {error}"));
                }
                continue;
            }
            next = next => next,
        };
        let Some(event) = event else { break };
        let line = match event {
            Event::State { state, detail } => {
                if quiet || state.is_final() {
                    continue;
                }
                Line::Own(match detail {
                    Some(detail) => format!("{}: {detail}", name(state)),
                    None => name(state).into(),
                })
            }
            Event::Log { stream, text, .. } => match stream {
                LogStream::Stderr => Line::Stderr(text),
                _ => Line::Stdout(text),
            },
            Event::LogsSkipped(n) => Line::Own(format!(
                "{n} log lines are missing: they came faster than they could be written"
            )),
            _ => continue,
        };
        if let Ok(place) = place {
            place.send(line);
        }
    }
    let end = job.wait().await;
    let incomplete = end.as_ref().is_ok_and(|exit| exit.log_incomplete);
    let (code, last) = ended(end, cancelled);
    let rest = async {
        if incomplete {
            let missing = "the end of the log may be missing".into();
            let _ = lines.send(Line::Own(missing)).await;
        }
        if code != 0 || !quiet {
            let _ = lines.send(Line::Own(last)).await;
        }
        drop(lines);
        output.finish().await;
    };
    tokio::select! {
        () = rest => code,
        // The job is over, but nobody reads the rest.
        _ = signals.next() => code,
    }
}

/// The exit code, and the last line.
fn ended(end: Result<Exit, Error>, cancelled: Option<u8>) -> (u8, String) {
    let exit = match end {
        Ok(exit) => exit,
        Err(e) => return (UNKNOWN, format!("nobody knows how the job ended: {e}")),
    };
    let code = exit.code.and_then(|c| u8::try_from(c).ok());
    match (exit.state, code, cancelled) {
        (State::Done, Some(0), _) => return (0, "done".into()),
        (State::Done, Some(code), _) => {
            return (
                code,
                format!("done: the container ended with exit code {code}"),
            );
        }
        (State::Cancelled, _, Some(code)) => return (code, "cancelled".into()),
        _ => {}
    }
    let mut last = name(exit.state).to_string();
    if let Some(reason) = exit.reason {
        // As in the documentation: `imageNotFound`.
        let reason = format!("{reason:?}");
        last += &format!(" ({}{})", reason[..1].to_lowercase(), &reason[1..]);
    }
    if let Some(message) = exit.message {
        last += &format!(": {message}");
    }
    (FAILED, last)
}

fn name(state: State) -> &'static str {
    match state {
        State::Queued => "queued",
        State::StartingMachine => "starting the machine",
        State::Preparing => "preparing",
        State::Running => "running",
        State::Finishing => "finishing",
        State::Done => "done",
        State::Failed => "failed",
        State::Cancelled => "cancelled",
        State::Lost => "lost",
        State::Unknown => "in a state that this version of dw doesn't know",
    }
}

#[cfg(test)]
mod tests {
    use driftwatch_client::Reason;

    use super::*;

    fn exit(state: State, code: Option<i64>, reason: Option<Reason>) -> Result<Exit, Error> {
        Ok(Exit {
            state,
            code,
            reason,
            message: reason.map(|_| "why".into()),
            log_incomplete: false,
        })
    }

    #[test]
    fn exit_codes() {
        let code = |end, cancelled| ended(end, cancelled).0;
        assert_eq!(code(exit(State::Done, Some(0), None), None), 0);
        assert_eq!(code(exit(State::Done, Some(137), None), None), 137);
        // It ended by itself before it heard of the signal.
        assert_eq!(code(exit(State::Done, Some(3), None), Some(130)), 3);
        assert_eq!(code(exit(State::Cancelled, None, None), Some(130)), 130);
        assert_eq!(code(exit(State::Cancelled, None, None), None), FAILED);
        assert_eq!(code(exit(State::Lost, None, None), Some(130)), FAILED);
        // Never the container's 0 if the job didn't end well, and never a number that isn't one.
        let unconfirmed = Some(Reason::WritesUnconfirmed);
        assert_eq!(
            code(exit(State::Failed, Some(0), unconfirmed), None),
            FAILED
        );
        assert_eq!(code(exit(State::Unknown, Some(0), None), None), FAILED);
        assert_eq!(code(exit(State::Done, None, None), None), FAILED);
        assert_eq!(code(exit(State::Done, Some(256), None), None), FAILED);
        for error in [Error::KeyRefused, Error::Connection("gone".into())] {
            assert_eq!(code(Err(error.clone()), None), UNKNOWN);
            assert_eq!(code(Err(error), Some(130)), UNKNOWN);
        }
    }

    #[test]
    fn the_last_line_has_the_documented_reason() {
        let (_, last) = ended(exit(State::Failed, None, Some(Reason::ImageNotFound)), None);
        assert_eq!(last, "failed (imageNotFound): why");
    }
}
