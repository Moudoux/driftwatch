//! A submitter for the controls: `dw run` has no switch that breaks it.
//!
//! `submit key=<file> on=<machine> image=<image> mounts=/a:/in:ro,/b:/out [scratch=/x] [timeout=<s>] -- <command…>`. With
//! `answers=0` repeated calls run again, which has to show errors: without that, a test without errors proves nothing.
//! SIGTERM cancels the job.

use std::time::Duration;

use anyhow::{Context, Result};
use driftwatch_client::{Client, Event, Files, Job, Network};
use tokio::signal::unix::{SignalKind, signal};

use crate::Args;

pub async fn run(args: &Args, command: Vec<String>) -> Result<()> {
    let key = std::fs::read_to_string(args.need("key")?).context("read the key")?;
    let mut job = Client::new(&key)?
        .job(args.need("image")?)
        .on(args.need("on")?)
        .args(command)
        .env("LAB", "a value with spaces")
        .network(match args.get("network") {
            Some(_) => Network::Internet,
            None => Network::None,
        })
        .timeout(Duration::from_secs(args.num("timeout", 3600)?));
    for mount in args.need("mounts")?.split(',') {
        let mut parts = mount.split(':');
        let (Some(from), Some(to)) = (parts.next(), parts.next()) else {
            anyhow::bail!("{mount} isn't <folder>:<target>");
        };
        let files = Files::dir(from);
        job = job.mount(
            to,
            match parts.next() {
                Some(_) => files.read_only(),
                None => files,
            },
        );
    }
    if let Some(scratch) = args.get("scratch") {
        job = job.scratch(scratch);
    }
    if args.get("answers").is_some() {
        job = job.keep_answers(args.num("answers", 0)? as usize);
    }
    follow(job.submit().await?).await
}

/// Prints what happens to a job until its end.
pub async fn follow(mut job: Job) -> Result<()> {
    println!("job {}", job.id());
    let mut term = signal(SignalKind::terminate())?;
    loop {
        let event = tokio::select! {
            event = job.next() => event,
            _ = term.recv() => {
                job.cancel();
                continue;
            }
        };
        match event {
            Some(Event::State { state, detail }) => {
                println!("state {state:?} {}", detail.unwrap_or_default());
            }
            Some(Event::Log { text, .. }) => println!("log {text}"),
            Some(other) => println!("other {other:?}"),
            None => break,
        }
    }
    let exit = job.wait().await?;
    let reason = exit.reason.map_or("none".into(), |r| format!("{r:?}"));
    let code = exit.code.map_or("none".into(), |c| c.to_string());
    let message = exit.message.unwrap_or_default();
    println!("exit {:?} {code} {reason} {message}", exit.state);
    Ok(())
}
