//! Driftwatch: one binary that is either a log *agent* (reads the local Docker
//! socket and serves logs over mutual TLS) or the *control* server (stores
//! configuration, connects out to every agent and serves the web UI).

mod agent;
mod config;
mod control;
mod dns;
mod docker;
mod filter;
mod host;
mod hostwatch;
mod http;
mod jobs;
mod model;
mod pki;

use anyhow::{Context, Result};
use clap::Parser;
use config::{Cli, Command, Mode};
use tracing_subscriber::EnvFilter;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() {
    make_undumpable();
    let log = EnvFilter::try_from_env("DRIFTWATCH_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    // `driftwatch=debug` would mean the file server too, which logs every call with its handles.
    let calm = "driftwatch_nfs=info".parse().expect("a directive");
    tracing_subscriber::fmt()
        .with_env_filter(log.add_directive(calm))
        .with_target(false)
        .init();

    // aws-lc-rs offers the hybrid post-quantum X25519MLKEM768 key exchange
    // first, on the agent links and to the OpenID provider alike.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("install rustls crypto provider");

    if let Err(e) = run(Cli::parse()).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(mut cli: Cli) -> Result<()> {
    let host_state = cli.host_state.take().filter(|p| !p.as_os_str().is_empty());
    match cli.command.take().unwrap_or(Command::Serve) {
        Command::Serve => match cli.mode {
            Mode::Agent => agent::run(cli.agent, host_state).await,
            Mode::Control => control::run(cli.control, host_state).await,
            Mode::DockerJobs => docker_jobs(&cli.agent).await,
        },
        Command::Invite { minutes } => control::invite_cli(cli.control, minutes),
        Command::Healthcheck => healthcheck(&cli).await,
        Command::Keeper { mounts, scratch } => {
            std::process::exit(jobs::keeper::run(mounts, scratch).await?)
        }
        Command::JobTest => {
            let say = |line: &jobs::tester::Line| {
                println!("{}", serde_json::to_string(line)?);
                Ok(())
            };
            let files = std::path::Path::new(jobs::tester::FILES);
            std::process::exit(jobs::tester::run(files, say)?)
        }
        Command::Version => {
            println!("driftwatch {VERSION}");
            Ok(())
        }
    }
}

async fn docker_jobs(cfg: &config::AgentConfig) -> Result<()> {
    let (listen, address, ports) = cfg.jobs()?.context("DRIFTWATCH_JOBS_DOCKER is not set")?;
    if cfg.docker.contains("://") && !cfg.docker.starts_with("unix://") {
        anyhow::bail!("docker-jobs needs Docker's own socket in DRIFTWATCH_DOCKER");
    }
    let docker = cfg.docker.strip_prefix("unix://").unwrap_or(&cfg.docker);
    jobs::docker_jobs::run(jobs::docker_jobs::Settings {
        docker: docker.into(),
        listen,
        address,
        ports,
    })
    .await
}

/// Keeps other processes of the same user from attaching to this one or
/// reading its memory (the CA key, sessions, agent keys), and turns off core
/// dumps. Linux only (the deployment); a no-op elsewhere.
#[cfg(target_os = "linux")]
fn make_undumpable() {
    // SAFETY: prctl with PR_SET_DUMPABLE takes plain integer arguments.
    let r = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    if r != 0 {
        eprintln!("warning: could not mark the process non-dumpable");
    }
}

#[cfg(not(target_os = "linux"))]
fn make_undumpable() {}

/// Used by the image's HEALTHCHECK (distroless has no curl): checks that the
/// server port accepts TCP connections.
async fn healthcheck(cli: &Cli) -> Result<()> {
    let addr = match cli.mode {
        Mode::Agent => cli.agent.listen,
        Mode::Control => cli.control.http_listen,
        Mode::DockerJobs => {
            let (socket, ..) = cli
                .agent
                .jobs()?
                .context("DRIFTWATCH_JOBS_DOCKER is not set")?;
            tokio::net::UnixStream::connect(socket).await?;
            return Ok(());
        }
    };
    let target = if addr.ip().is_unspecified() {
        std::net::SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), addr.port())
    } else {
        addr
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::TcpStream::connect(target),
    )
    .await??;
    Ok(())
}

/// Resolves on SIGINT or SIGTERM so `docker stop` shuts down promptly.
pub async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");
    tokio::select! {
        _ = ctrl_c => {},
        _ = term.recv() => {},
    }
    tracing::info!("shutting down");
}
