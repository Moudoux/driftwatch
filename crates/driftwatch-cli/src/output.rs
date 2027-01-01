//! What goes to the terminal. A thread of its own writes it: a pipe that nobody reads blocks whoever writes, and Ctrl-C has to
//! work then too.

use std::io::{self, Write};

use tokio::sync::{mpsc, oneshot};

/// The agent cuts longer log lines.
const LONG_LINE: usize = 16 << 10;

pub enum Line {
    Stdout(String),
    Stderr(String),
    /// Said by `dw` itself.
    Own(String),
}

pub struct Output {
    lines: mpsc::Sender<Line>,
    /// The first error of stdout. What is left is only for stderr then.
    pub broken: oneshot::Receiver<io::Error>,
    done: oneshot::Receiver<()>,
}

impl Output {
    pub fn new() -> Self {
        let (lines, mut queue) = mpsc::channel(256);
        let (on_error, broken) = oneshot::channel();
        let (finished, done) = oneshot::channel();
        std::thread::spawn(move || {
            let mut on_error = Some(on_error);
            let mut cut = false;
            while let Some(line) = queue.blocking_recv() {
                if let Line::Stdout(text) | Line::Stderr(text) = &line
                    && text.len() >= LONG_LINE
                    && !std::mem::replace(&mut cut, true)
                {
                    say(
                        "a log line is longer than 16 KiB, and the rest of it is missing. Results belong in a file",
                    );
                }
                match line {
                    Line::Stdout(text) if on_error.is_some() => {
                        if let Err(e) = write(io::stdout().lock(), text)
                            && let Some(tell) = on_error.take()
                        {
                            let _ = tell.send(e);
                        }
                    }
                    Line::Stdout(_) => {}
                    Line::Stderr(text) => {
                        let _ = write(io::stderr().lock(), text);
                    }
                    Line::Own(text) => say(&text),
                }
            }
            let _ = finished.send(());
        });
        Self {
            lines,
            broken,
            done,
        }
    }

    pub fn lines(&self) -> mpsc::Sender<Line> {
        self.lines.clone()
    }

    /// Until everything is written. All other senders have to be gone.
    pub async fn finish(self) {
        drop(self.lines);
        let _ = self.done.await;
    }
}

fn write(mut to: impl Write, mut text: String) -> io::Result<()> {
    text.push('\n');
    to.write_all(text.as_bytes())?;
    to.flush()
}

/// On stderr, as one line: messages can have text from Docker in them. If nobody can read it, that is no reason to stop.
pub fn say(text: &str) {
    let _ = write(io::stderr().lock(), format!("dw: {}", clean(text)));
}

/// Without waiting for it: stderr may be the pipe that is stuck.
pub fn say_now(text: impl Into<String>) {
    let text = text.into();
    std::thread::spawn(move || say(&text));
}

fn clean(text: &str) -> String {
    text.trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[test]
fn own_lines_stay_one_line() {
    assert_eq!(clean(" a\nb\x1b[2Jc\n"), "a b [2Jc");
}
