//! What runs in the container of a test: it reads and writes the files that Driftwatch serves, as a job would, and prints how long
//! that took. Driftwatch reads that from the container's log. `docker-jobs` starts it from its own image, so nothing is pulled.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Where the container has Driftwatch's folder.
pub const FILES: &str = "/files";
/// In it: a large file that the worker has never seen, so that reading it can't come from its cache. It is written over, so that
/// both ways need its room once.
pub const LARGE: &str = "large";
/// Folders of small files, named `0`, `1` and so on: those that Driftwatch made, and those that the test makes.
pub const SMALL: &str = "small";
pub const MADE: &str = "made";
pub const SMALL_SIZE: usize = 4096;

/// The large file is held in memory, and comes from another version of Driftwatch.
const MOST: u64 = 64 << 20;
const CHUNK: usize = 1 << 20;
/// Small files take a round trip or more each: after this, there are enough to know.
const LONG_ENOUGH: Duration = Duration::from_secs(3);
/// So that a folder without an end isn't read forever.
const MOST_FILES: u32 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Step {
    Read,
    Write,
    SmallRead,
    SmallWrite,
}

impl Step {
    pub const ALL: [Self; 4] = [Self::Read, Self::Write, Self::SmallRead, Self::SmallWrite];
}

/// One line of its output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Line {
    /// `count`: bytes, or small files.
    Done {
        step: Step,
        count: u64,
        micros: u64,
    },
    Failed {
        step: Step,
        message: String,
    },
}

/// Returns the exit code.
pub fn run(files: &Path, mut say: impl FnMut(&Line) -> Result<()>) -> Result<i32> {
    let mut data = vec![];
    let mut read_files = 0;
    for step in Step::ALL {
        let done = match step {
            Step::Read => read(files, &mut data),
            Step::Write => write(files, &mut data),
            Step::SmallRead => small(MOST_FILES, |n| {
                match std::fs::read(files.join(SMALL).join(n.to_string())) {
                    Ok(_) => Ok(true),
                    // After the last one.
                    Err(e) if e.kind() == io::ErrorKind::NotFound && n > 0 => Ok(false),
                    Err(e) => Err(e),
                }
            })
            .inspect(|(count, _)| read_files = *count as u32),
            Step::SmallWrite => small(read_files, |n| {
                let file = files.join(MADE).join(n.to_string());
                std::fs::write(file, [7; SMALL_SIZE]).map(|()| true)
            }),
        };
        match done {
            Ok((count, time)) => say(&Line::Done {
                step,
                count,
                micros: time.as_micros() as u64,
            })?,
            Err(e) => {
                let message = e.to_string();
                say(&Line::Failed { step, message })?;
                return Ok(1);
            }
        }
    }
    Ok(0)
}

/// How much was done, and how long it took.
type Done = io::Result<(u64, Duration)>;

fn read(files: &Path, data: &mut Vec<u8>) -> Done {
    let start = Instant::now();
    let mut file = File::open(files.join(LARGE))?.take(MOST);
    let mut chunk = vec![0; CHUNK];
    loop {
        match file.read(&mut chunk)? {
            0 => break,
            n => data.extend_from_slice(&chunk[..n]),
        }
    }
    Ok((data.len() as u64, start.elapsed()))
}

/// Writes the opposite of what was read. So Driftwatch can tell that every byte was right, both ways.
fn write(files: &Path, data: &mut [u8]) -> Done {
    data.iter_mut().for_each(|b| *b = !*b);
    let start = Instant::now();
    let mut file = OpenOptions::new().write(true).open(files.join(LARGE))?;
    for chunk in data.chunks(CHUNK) {
        file.write_all(chunk)?;
    }
    file.sync_all()?;
    Ok((data.len() as u64, start.elapsed()))
}

/// At most `most`, one at a time, as most programs do. `each` says whether it was there.
fn small(most: u32, each: impl Fn(u32) -> io::Result<bool>) -> Done {
    let start = Instant::now();
    let mut count = 0;
    while count < most && start.elapsed() < LONG_ENOUGH && each(count)? {
        count += 1;
    }
    Ok((count.into(), start.elapsed()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_in(dir: &Path) -> (i32, Vec<Line>) {
        let mut lines = vec![];
        let code = run(dir, |l| {
            lines.push(l.clone());
            Ok(())
        });
        (code.unwrap(), lines)
    }

    #[test]
    fn it_does_what_it_says() {
        let dir = std::env::temp_dir().join(format!("driftwatch-tester-{}", std::process::id()));
        for folder in [SMALL, MADE] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        let failed = |lines: &[Line]| match lines.last() {
            Some(Line::Failed { step, .. }) => *step,
            other => panic!("{other:?}"),
        };
        let (code, lines) = run_in(&dir);
        assert_eq!((code, failed(&lines)), (1, Step::Read));
        std::fs::write(dir.join(LARGE), vec![0b1010_0101; 3 * CHUNK + 5]).unwrap();
        let (code, lines) = run_in(&dir);
        assert_eq!((code, failed(&lines)), (1, Step::SmallRead), "none there");
        std::fs::write(dir.join(LARGE), vec![0b1010_0101; 3 * CHUNK + 5]).unwrap();
        for n in 0..7 {
            std::fs::write(dir.join(SMALL).join(n.to_string()), "x").unwrap();
        }
        let (code, lines) = run_in(&dir);
        assert_eq!(code, 0);
        let counts: Vec<_> = lines
            .iter()
            .map(|l| match l {
                Line::Done { step, count, .. } => (*step, *count),
                other => panic!("{other:?}"),
            })
            .collect();
        let bytes = 3 * CHUNK as u64 + 5;
        let all = Step::ALL.into_iter().zip([bytes, bytes, 7, 7]);
        assert_eq!(counts, all.collect::<Vec<_>>());
        let large = std::fs::read(dir.join(LARGE)).unwrap();
        assert!(large.len() as u64 == bytes && large.iter().all(|b| *b == 0b0101_1010));
        assert_eq!(std::fs::read_dir(dir.join(MADE)).unwrap().count(), 7);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
