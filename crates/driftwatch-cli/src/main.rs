//! `dw`: runs a container on another machine, through Driftwatch, with files from this one. See docs/JOBS.md.
//!
//! What the container writes goes to stdout and stderr, everything that `dw` says itself to stderr, with `dw: ` in front.

mod args;
mod key;
mod login;
mod output;
mod run;
mod signals;

use std::process::ExitCode;

use args::{Command, Parsed};

/// The job didn't end well, or there was none. As for `docker run`.
pub const FAILED: u8 = 125;
/// Nobody knows how the job ended.
pub const UNKNOWN: u8 = 120;

fn main() -> ExitCode {
    let command = match args::parse(std::env::args_os()) {
        Parsed::Command(command) => command,
        Parsed::Exit(code) => return ExitCode::from(code),
    };
    // Warnings of the library. What goes wrong with the job itself is said without it.
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_writer(std::io::stderr)
        .with_target(false)
        .without_time()
        .init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    let code = match runtime {
        Ok(runtime) => {
            let code = runtime.block_on(async {
                match command {
                    Command::Run(job) => run::run(*job).await,
                    Command::Login => login::login().await,
                }
            });
            // Without waiting for a thread that still reads the terminal.
            runtime.shutdown_background();
            code
        }
        Err(e) => {
            output::say(&format!("can't start: {e}"));
            FAILED
        }
    };
    ExitCode::from(code)
}
