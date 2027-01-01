//! The submitter's side: the library's file server, with streams from the relay.
//!
//! `mounts=/a,/b:ro export=/<random> job=<id> server=<relay> shift=<n>`. With `answers=0` repeated calls run again, which
//! has to show errors: without that, a test without errors proves nothing. SIGUSR2 syncs what the job wrote.

use std::time::Duration;

use anyhow::Result;
use driftwatch_client::Files;
use driftwatch_client::serve::{OpenFiles, Worker};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::signal::unix::{SignalKind, signal};

use crate::Args;
use crate::wire::upgrade;

pub async fn run(args: &Args) -> Result<()> {
    let files: Vec<Files> = args
        .need("mounts")?
        .split(',')
        .map(|path| match path.strip_suffix(":ro") {
            Some(path) => Files::dir(path).read_only(),
            None => Files::dir(path),
        })
        .collect();
    let worker = Worker {
        id_shift: args.num("shift", 200_000)? as u32,
        export_path: args.need("export")?.into(),
    };
    let files = OpenFiles::open(&files)?;
    let server = match args.get("answers") {
        Some(_) => files.serve_keeping(&worker, args.num("answers", 0)? as usize)?,
        None => files.serve(&worker)?,
    };
    let (relay, job) = (args.need("server")?.to_string(), args.need("job")?);

    let mut sync = signal(SignalKind::user_defined2())?;
    let syncing = server.clone();
    tokio::spawn(async move {
        while sync.recv().await.is_some() {
            println!("synced: {:?}", syncing.sync().await);
        }
    });
    loop {
        if let Ok(control) = upgrade(&relay, &format!("/attach/{job}")).await {
            let mut lines = BufReader::new(control).lines();
            while let Ok(Some(conn)) = lines.next_line().await {
                let (server, relay) = (server.clone(), relay.clone());
                tokio::spawn(async move {
                    let stream = upgrade(&relay, &format!("/data/{conn}")).await?;
                    server.stream(stream).await
                });
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
