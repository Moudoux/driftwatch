//! `dw login`: takes a job key and stores it.

use std::io::{self, BufRead, IsTerminal, Read};

use driftwatch_client::{Client, Error};
use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};

use crate::output::say;
use crate::signals::Signals;
use crate::{FAILED, key};

pub async fn login() -> u8 {
    let mut signals = match Signals::new() {
        Ok(signals) => signals,
        Err(e) => {
            say(&format!("can't listen for signals: {e}"));
            return FAILED;
        }
    };
    tokio::select! {
        done = take() => match done {
            Ok(()) => 0,
            Err(why) => {
                say(&why);
                FAILED
            }
        },
        // The terminal shows again what is typed: `take` is dropped.
        code = signals.next() => code,
    }
}

async fn take() -> Result<(), String> {
    let path = key::path().ok_or("there is no home directory to store the key in")?;
    let key = ask().await.map_err(|e| format!("read the key: {e}"))?;
    let key = key.trim();
    if key.is_empty() {
        return Err("no key was given".into());
    }
    let client = Client::new(key).map_err(|e| e.to_string())?;
    let about = match client.key().await {
        Ok(about) if about.expired => return Err("this key has expired: make a new one".into()),
        Ok(about) => {
            let machines = match about.machines {
                None => "every machine".into(),
                Some(machines) => machines.join(", "),
            };
            let until = time::OffsetDateTime::from_unix_timestamp(about.expires_at)
                .map(|t| format!(", until {}", t.date()))
                .unwrap_or_default();
            format!(
                "the key \"{}\" is stored. It is for {machines}{until}",
                about.name
            )
        }
        Err(Error::Connection(why)) => {
            format!("the key is stored, but Driftwatch can't be asked about it now: {why}")
        }
        Err(e) => return Err(e.to_string()),
    };
    key::store(&path, key).map_err(|e| format!("store the key in {}: {e}", path.display()))?;
    say(&about);
    if let Some(name) = key::in_environment() {
        say(&format!("{name} is set, and goes before the stored key"));
    }
    Ok(())
}

/// One line, from the terminal without showing it, or from a pipe.
async fn ask() -> io::Result<String> {
    let _hidden = if io::stdin().is_terminal() {
        let hidden = Hidden::new()?;
        eprint!("Job key (not shown): ");
        Some(hidden)
    } else {
        None
    };
    // A thread, since nothing can interrupt it. The process ends without it.
    let read = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        // Longer than any key.
        io::stdin().lock().take(4096).read_line(&mut line)?;
        Ok(line)
    });
    read.await.map_err(io::Error::other)?
}

/// The terminal doesn't show what is typed while this exists.
struct Hidden(Termios);

impl Hidden {
    fn new() -> io::Result<Self> {
        let before = tcgetattr(io::stdin())?;
        let mut hidden = before.clone();
        hidden.local_modes.remove(LocalModes::ECHO);
        hidden.local_modes.insert(LocalModes::ECHONL);
        tcsetattr(io::stdin(), OptionalActions::Flush, &hidden)?;
        Ok(Self(before))
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}
