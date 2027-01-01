//! `dw run`, with a Driftwatch that says what each test needs. Whole jobs are in the tests of the server and in scripts/e2e/jobs.

mod fake;

use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use driftwatch_proto::{
    FromSubmitter, LogStream, Mount, Network, Reason, Secret, State, Submit, ToSubmitter, User,
};
use fake::{Fake, Home, Running, VALUE, no_secrets};
use rustix::process::{Signal, getegid, geteuid};

const SMALL: [&str; 4] = ["run", "--on", "desktop", "image"];

/// A job that runs until it is cancelled. The channel says what came after `cancel`.
fn until_cancelled() -> (Fake, mpsc::Receiver<&'static str>) {
    let (tell, told) = mpsc::channel();
    let fake = Fake::new(move |_, mut conn| {
        conn.accept();
        conn.state(State::Running);
        conn.log(LogStream::Stdout, "first");
        assert_eq!(conn.hear(), Some(FromSubmitter::Cancel));
        let _ = tell.send("cancel");
        std::thread::sleep(Duration::from_millis(300));
        let _ = tell.send("exit");
        conn.exit(State::Cancelled, None);
    });
    (fake, told)
}

#[test]
fn the_job_is_what_the_arguments_say() {
    let heard = Arc::new(Mutex::new(vec![]));
    let fake = Fake::new({
        let heard = Arc::clone(&heard);
        move |_, mut conn| {
            let job = conn.accept();
            conn.say(&ToSubmitter::SendEnv);
            let env = conn.hear().unwrap();
            heard.lock().unwrap().extend([job, env]);
            conn.exit(State::Done, Some(0));
        }
    });
    let mut dw = fake.dw(&[
        "run",
        "--on",
        "desktop",
        "-v",
        "./files:/in:ro",
        "-v",
        "files:/out",
        "--scratch",
        "/build",
        "-e",
        "HERE",
        "-e",
        "A=b=c",
        "--network",
        "none",
        "--cpus",
        "2.5",
        "--memory",
        "4g",
        "--timeout",
        "1h30m",
        "--start-within",
        "10m",
        "-w",
        "/out",
        "ghcr.io/example/worker:1",
        "process",
        "-v",
        "--help",
    ]);
    dw.env("HERE", VALUE);
    let ended = fake.end(dw);
    assert_eq!(ended.code, 0, "{}", ended.err);
    let job = Submit {
        version: 1,
        machine: "desktop".into(),
        image: "ghcr.io/example/worker:1".into(),
        args: ["process", "-v", "--help"].map(String::from).into(),
        env_names: ["A", "HERE"].map(String::from).into(),
        workdir: Some("/out".into()),
        user: User::Ids {
            uid: geteuid().as_raw(),
            gid: getegid().as_raw(),
        },
        mounts: [("/in", true), ("/out", false)]
            .map(|(target, read_only)| Mount {
                target: target.into(),
                read_only,
            })
            .into(),
        scratch: vec!["/build".into()],
        network: Network::None,
        cpus: Some(2.5),
        memory_mb: Some(4096),
        start_within: Some(600),
        timeout: Some(5400),
    };
    let variables = [("A", "b=c"), ("HERE", VALUE)].map(|(k, v)| (k.into(), Secret(v.into())));
    let expected = [
        FromSubmitter::Submit(Box::new(job)),
        FromSubmitter::Env {
            variables: variables.into(),
        },
    ];
    assert_eq!(*heard.lock().unwrap(), expected);
}

#[test]
fn a_job_can_run_as_the_images_user() {
    let heard = Arc::new(Mutex::new(vec![]));
    let fake = Fake::new({
        let heard = Arc::clone(&heard);
        move |_, mut conn| {
            heard.lock().unwrap().push(conn.accept());
            conn.exit(State::Done, Some(0));
        }
    });
    let run = |user: &str| fake.end(fake.dw(&["run", "--on", "desktop", "--user", user, "image"]));
    assert_eq!(run("image").code, 0);
    let job = heard.lock().unwrap().pop();
    assert!(matches!(job, Some(FromSubmitter::Submit(job)) if job.user == User::Image));
    // Docker takes ids there.
    assert_eq!(run("1000").code, 125);
    assert!(heard.lock().unwrap().is_empty());
}

#[test]
fn output_goes_where_it_belongs() {
    let fake = Fake::new(|_, mut conn| {
        conn.accept();
        conn.say(&ToSubmitter::State {
            state: State::Queued,
            detail: Some("another job\nruns".into()),
        });
        conn.state(State::Running);
        conn.log(LogStream::Stdout, "to stdout");
        conn.log(LogStream::Stderr, "to stderr");
        conn.log(LogStream::Stdout, "");
        conn.exit(State::Done, Some(7));
    });
    let ended = fake.end(fake.dw(&SMALL));
    assert_eq!(ended.code, 7);
    assert_eq!(ended.out, "to stdout\n\n");
    assert_eq!(
        ended.err,
        "dw: job job1\ndw: queued: another job runs\ndw: running\nto stderr\ndw: done: the container ended with exit code 7\n"
    );
    let ended = fake.end(fake.dw(&["run", "-q", "--on", "desktop", "image"]));
    assert_eq!((ended.code, ended.out.as_str()), (7, "to stdout\n\n"));
    assert_eq!(
        ended.err,
        "to stderr\ndw: done: the container ended with exit code 7\n"
    );
}

#[test]
fn all_of_a_fast_log_arrives_and_long_lines_are_mentioned() {
    let fake = Fake::new(|_, mut conn| {
        conn.accept();
        conn.state(State::Running);
        for n in 0..5000 {
            conn.log(LogStream::Stdout, &n.to_string());
        }
        conn.log(LogStream::Stdout, &"x".repeat(16 << 10));
        conn.exit(State::Done, Some(0));
    });
    let ended = fake.end(fake.dw(&SMALL));
    assert!(
        ended
            .out
            .lines()
            .take(5000)
            .map(|l| l.parse::<i32>().unwrap())
            .eq(0..5000)
    );
    assert!(ended.err.contains("longer than 16 KiB"), "{}", ended.err);
}

#[test]
fn a_slow_reader_gets_everything() {
    let fake = Fake::new(|_, mut conn| {
        conn.accept();
        conn.state(State::Running);
        for n in 0..3000 {
            conn.log(LogStream::Stdout, &format!("{n:0100}"));
        }
        conn.exit(State::Done, Some(0));
    });
    let mut dw = Running::start(fake.dw(&SMALL));
    dw.until("running");
    // The job is over by then, and the pipe is full.
    std::thread::sleep(Duration::from_millis(500));
    assert!(dw.is_there());
    let ended = fake.check(dw.end());
    assert_eq!((ended.code, ended.out.lines().count()), (0, 3000));
    assert_eq!(ended.err.lines().last(), Some("dw: done"));
}

#[test]
fn the_end_of_the_log_is_missing() {
    let fake = Fake::new(|_, mut conn| {
        conn.accept();
        conn.state(State::Running);
        conn.log(LogStream::Stdout, "one");
        conn.say(&ToSubmitter::Exit {
            state: State::Done,
            code: Some(0),
            reason: None,
            message: None,
            log_incomplete: true,
        });
    });
    let missing = "dw: the end of the log may be missing";
    let ended = fake.end(fake.dw(&SMALL));
    assert_eq!((ended.code, ended.out.as_str()), (0, "one\n"));
    let said: Vec<&str> = ended.err.lines().collect();
    assert!(said.ends_with(&[missing, "dw: done"]), "{said:?}");
    // That is a problem, so `-q` doesn't leave it out.
    let quiet = [&SMALL[..1], &["-q"], &SMALL[1..]].concat();
    let ended = fake.end(fake.dw(&quiet));
    assert_eq!((ended.code, ended.err.trim()), (0, missing));
}

#[test]
fn a_job_that_didnt_end_well() {
    let fail = |state, code, reason, message: &str| {
        let message = message.to_string();
        let fake = Fake::new(move |_, mut conn| {
            conn.accept();
            conn.say(&ToSubmitter::Exit {
                state,
                code,
                reason,
                message: Some(message.clone()),
                log_incomplete: false,
            });
        });
        let ended = fake.end(fake.dw(&SMALL));
        assert_eq!(ended.code, 125, "{state:?}");
        ended.err.lines().last().unwrap().to_string()
    };
    let lost = Some(Reason::WritesUnconfirmed);
    let last = fail(State::Failed, Some(0), lost, "the disk is full");
    assert_eq!(last, "dw: failed (writesUnconfirmed): the disk is full");
    fail(State::Failed, None, Some(Reason::Timeout), "");
    fail(State::Lost, None, Some(Reason::SubmitterAway), "");
    // Somebody else did it.
    fail(State::Cancelled, None, None, "");
}

#[test]
fn a_job_that_is_never_accepted() {
    let fake = Fake::new(|_, mut conn| {
        conn.upgrade();
        conn.hear();
        conn.say(&ToSubmitter::Exit {
            state: State::Failed,
            code: None,
            reason: Some(Reason::NotAllowed),
            message: Some("the key isn't for this machine".into()),
            log_incomplete: false,
        });
    });
    let ended = fake.end(fake.dw(&SMALL));
    assert_eq!(ended.code, 125);
    assert!(ended.err.contains("the key isn't for this machine"));

    let fake = Fake::new(|_, mut conn| conn.answer("401 Unauthorized", "{}"));
    let ended = fake.end(fake.dw(&SMALL));
    assert_eq!(ended.code, 125);
    assert!(
        ended.err.contains("doesn't accept this job key"),
        "{}",
        ended.err
    );

    let ended = fake.end(fake.dw(&["run", "--on", "desktop", "-v", "./nothing:/data", "image"]));
    assert_eq!(ended.code, 125);
    assert!(ended.err.contains("./nothing"), "{}", ended.err);

    let ended = Running::start(fake.home.dw(&SMALL)).end();
    assert_eq!(ended.code, 125);
    assert!(ended.err.contains("dw login"), "{}", ended.err);
}

#[test]
fn nobody_knows_how_it_ended() {
    let fake = Fake::new(|n, mut conn| match n {
        0 => {
            conn.accept();
            conn.state(State::Running);
        }
        // The key was revoked while the connection was gone.
        _ => conn.answer("401 Unauthorized", "{}"),
    });
    let ended = fake.end(fake.dw(&SMALL));
    assert_eq!(ended.code, 120);
    assert!(ended.err.contains("nobody knows"), "{}", ended.err);
}

#[test]
fn a_proxy_without_its_server_is_no_end() {
    let fake = Fake::new(|n, mut conn| match n {
        0 => {
            conn.accept();
            conn.state(State::Running);
        }
        1 => conn.answer("502 Bad Gateway", "Service unavailable"),
        _ => {
            conn.upgrade();
            assert!(
                matches!(conn.hear(), Some(FromSubmitter::Resume { job, .. }) if job == "job1")
            );
            conn.exit(State::Done, Some(3));
        }
    });
    assert_eq!(fake.end(fake.dw(&SMALL)).code, 3);
}

#[test]
fn a_signal_cancels_and_waits_until_the_job_is_gone() {
    for (signal, code) in [(Signal::INT, 130), (Signal::TERM, 143), (Signal::HUP, 129)] {
        let (fake, told) = until_cancelled();
        let mut dw = Running::start(fake.dw(&SMALL));
        dw.until("running");
        dw.signal(signal);
        assert_eq!(told.recv(), Ok("cancel"));
        assert!(dw.is_there());
        assert_eq!(told.recv(), Ok("exit"));
        let ended = fake.check(dw.end());
        assert_eq!(ended.code, code);
        assert_eq!(ended.err.lines().last(), Some("dw: cancelled"));
    }
}

#[test]
fn a_second_signal_leaves_at_once() {
    let fake = Fake::new(|_, mut conn| {
        conn.accept();
        conn.state(State::Running);
        // It never says that the job is gone.
        while conn.hear().is_some() {}
    });
    let mut dw = Running::start(fake.dw(&SMALL));
    dw.until("running");
    dw.signal(Signal::INT);
    dw.until("cancelling");
    let start = Instant::now();
    dw.signal(Signal::INT);
    assert_eq!(dw.code(), 120);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_signal_before_the_job_is_accepted() {
    let (ready, is_ready) = mpsc::channel();
    let (go, may_go) = mpsc::channel::<()>();
    let may_go = Mutex::new(may_go);
    let fake = Fake::new(move |_, mut conn| {
        conn.upgrade();
        conn.hear();
        ready.send(()).unwrap();
        may_go.lock().unwrap().recv().unwrap();
        conn.say(&ToSubmitter::Accepted {
            job: "job1".into(),
            token: Secret(fake::TOKEN.into()),
        });
        assert_eq!(conn.hear(), Some(FromSubmitter::Cancel));
        conn.exit(State::Cancelled, None);
    });
    let mut dw = Running::start(fake.dw(&SMALL));
    is_ready.recv().unwrap();
    dw.signal(Signal::INT);
    dw.until("cancelling");
    go.send(()).unwrap();
    assert_eq!(fake.check(dw.end()).code, 130);
}

#[test]
fn nohup_is_respected() {
    let fake = Fake::new(|_, mut conn| {
        conn.accept();
        conn.state(State::Running);
        std::thread::sleep(Duration::from_millis(300));
        conn.exit(State::Done, Some(0));
    });
    let mut shell = std::process::Command::new("/bin/sh");
    shell.args([
        "-c",
        "trap '' HUP; exec \"$0\" run --on desktop image",
        env!("CARGO_BIN_EXE_dw"),
    ]);
    shell.env_clear().env("DRIFTWATCH_JOB_KEY", &fake.key);
    let mut dw = Running::start(shell);
    dw.until("running");
    dw.signal(Signal::HUP);
    assert_eq!(fake.check(dw.end()).code, 0);
}

#[test]
fn nobody_reads_the_output() {
    // `dw run … | head`
    let fake = Fake::new(|_, mut conn| {
        conn.accept();
        conn.state(State::Running);
        // Until `dw` has noticed.
        let (mut reader, mut n) = (false, 0);
        while !reader {
            conn.log(LogStream::Stdout, "line");
            n += 1;
            std::thread::sleep(Duration::from_millis(5));
            reader = n == 100;
        }
        assert_eq!(conn.hear(), Some(FromSubmitter::Cancel));
        conn.exit(State::Cancelled, None);
    });
    let mut dw = Running::start(fake.dw(&SMALL));
    dw.until("running");
    dw.close_stdout();
    assert_eq!(fake.check(dw.end()).code, 141);
}

#[test]
fn ctrl_c_works_while_the_output_is_stuck() {
    // `dw run … | less`, and nobody scrolls.
    let fake = Fake::new(|_, mut conn| {
        conn.accept();
        conn.state(State::Running);
        for _ in 0..3000 {
            conn.log(LogStream::Stdout, &"x".repeat(100));
        }
        conn.log(LogStream::Stderr, "all sent");
        assert_eq!(conn.hear(), Some(FromSubmitter::Cancel));
        conn.exit(State::Cancelled, None);
    });
    let mut dw = Running::start(fake.dw(&SMALL));
    dw.until("running");
    std::thread::sleep(Duration::from_millis(300));
    dw.signal(Signal::INT);
    dw.until("cancelling");
    assert!(dw.is_there());
    dw.signal(Signal::INT);
    let code = dw.code();
    // The first one if the job's end had come already.
    assert!([120, 130].contains(&code), "{code}");
}

#[test]
fn errors_dont_quote_secrets() {
    let fake = Fake::new(|_, mut conn| conn.answer("401 Unauthorized", "{}"));
    let key = fake.key.as_str();
    let part = &key[..key.len() / 2];
    let pair = format!("KEY={key}");
    let value = format!("={VALUE}");
    for args in [
        &["login", key][..],
        &["login", part],
        &[key],
        &["--key", key],
        &["run", "--on", key, "image"],
        &["run", "--on", "desktop", "-e", &pair, "image"],
        &["run", "--on", "desktop", "image", "tool", key],
        &["run", "--on", "desktop", "-e", &value, "image"],
    ] {
        let ended = fake.end(fake.dw(args));
        assert_eq!(ended.code, 125, "{args:?}");
    }
    let mut dw = fake.home.dw(&SMALL);
    dw.env("DRIFTWATCH_JOB_KEY", part);
    let ended = fake.end(dw);
    assert_eq!(ended.code, 125);
    assert!(ended.err.contains("not a job key"), "{}", ended.err);
}

#[test]
fn usage() {
    let home = Home::new();
    for (args, code) in [
        (&["--help"][..], 0),
        (&["run", "--help"], 0),
        (&["--version"], 0),
        (&[], 125),
        (&["run"], 125),
        (&["walk"], 125),
    ] {
        let ended = Running::start(home.dw(args)).end();
        assert_eq!(ended.code, code, "{args:?}: {}", ended.err);
        no_secrets("dwjob_0123456789abcdef", &ended.err);
    }
}
