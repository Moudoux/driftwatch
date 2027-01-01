//! What ends a job early.

use std::io;

use tokio::signal::unix::{Signal, SignalKind, signal};

/// SIGINT, SIGTERM and SIGHUP, without those that were ignored when `dw` started, as `nohup` does, or a script for what it
/// runs in the background.
pub struct Signals([Option<Signal>; 3]);

const NUMBERS: [u8; 3] = [2, 15, 1];

impl Signals {
    pub fn new() -> io::Result<Self> {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let ignored = ignored(&status);
        let listen = |n: u8| {
            let heard = ignored & (1 << (n - 1)) == 0;
            heard
                .then(|| signal(SignalKind::from_raw(n.into())))
                .transpose()
        };
        let [a, b, c] = NUMBERS;
        Ok(Self([listen(a)?, listen(b)?, listen(c)?]))
    }

    /// The exit code that says which one came.
    pub async fn next(&mut self) -> u8 {
        async fn one(signal: &mut Option<Signal>) {
            if let Some(signal) = signal
                && signal.recv().await.is_some()
            {
                return;
            }
            std::future::pending().await
        }
        let [a, b, c] = &mut self.0;
        let number = tokio::select! {
            () = one(a) => NUMBERS[0],
            () = one(b) => NUMBERS[1],
            () = one(c) => NUMBERS[2],
        };
        128 + number
    }
}

/// The mask of ignored signals in `/proc/self/status`.
fn ignored(status: &str) -> u64 {
    let mask = status.lines().find_map(|l| l.strip_prefix("SigIgn:"));
    mask.and_then(|m| u64::from_str_radix(m.trim(), 16).ok())
        .unwrap_or(0)
}

#[test]
fn the_mask_is_read() {
    assert_eq!(ignored("Name:\tdw\nSigIgn:\t0000000000001001\n"), 0x1001);
    assert_eq!(ignored(""), 0);
}
