//! Going on with a job's log after a stream broke, with each line once.
//!
//! A line's time alone can't say where to go on. Docker takes it before it stores the line, and separately for stdout and
//! stderr: several lines can have the same one, and a line can be stored after one with a later time. The order of the
//! lines never changes, though. So whoever goes on asks for a little more, and leaves out as many lines as it had of that.

use std::collections::VecDeque;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// How much earlier to go on, in microseconds: no line is stored this long after one that is newer.
const MARGIN: i64 = 1_000_000;

/// The lines that came, as far as they matter for going on.
#[derive(Default)]
pub struct Seen {
    /// Of every line that is newer than `latest - MARGIN`, and perhaps some others.
    times: VecDeque<i64>,
    latest: i64,
    skip: usize,
}

impl Seen {
    /// Takes the time of the next line, in microseconds. `false` if the line came before the break already.
    pub fn is_new(&mut self, time: i64) -> bool {
        if self.skip > 0 {
            self.skip -= 1;
            return false;
        }
        self.latest = self.latest.max(time);
        self.times.push_back(time);
        while self
            .times
            .front()
            .is_some_and(|t| *t <= self.latest - MARGIN)
        {
            self.times.pop_front();
        }
        true
    }

    /// The stream broke: where to go on. Lines with a later time than this have to come again, from the oldest one. `None`
    /// if there was no line yet.
    pub fn go_on(&mut self) -> Option<i64> {
        let after = self.latest - MARGIN;
        self.skip = self.times.iter().filter(|t| **t > after).count();
        (!self.times.is_empty()).then_some(after)
    }
}

/// RFC 3339, as in the messages.
pub fn text(micros: i64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros) * 1000)
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_default()
}

/// Unix microseconds.
pub fn micros(text: &str) -> Option<i64> {
    let time = OffsetDateTime::parse(text, &Rfc3339).ok()?;
    i64::try_from(time.unix_timestamp_nanos().div_euclid(1000)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_come_back() {
        for t in [0, 1, 1_798_761_600_000_000, 1_798_761_600_123_456, -1] {
            assert_eq!(micros(&text(t)), Some(t));
        }
        assert_eq!(micros("yesterday"), None);
    }

    /// Reads a log that breaks after every `every` lines, also while the old ones come again.
    fn read(log: &[i64], every: usize) -> Vec<usize> {
        let (mut seen, mut got) = (Seen::default(), vec![]);
        for round in 1.. {
            let after = seen.go_on();
            let rest = (0..log.len()).filter(|n| after.is_none_or(|a| log[*n] > a));
            // Each round gets further, or it would never end.
            let rest: Vec<usize> = rest.collect();
            let all = rest.len() <= every * round;
            for n in rest.into_iter().take(every * round) {
                if seen.is_new(log[n]) {
                    got.push(n);
                }
            }
            if all {
                break;
            }
        }
        got
    }

    #[test]
    fn each_line_comes_once() {
        let start = 1_798_761_600_000_000;
        // Bursts with the same time, lines that are late by up to half a second, and gaps.
        let log: Vec<i64> = (0..2000)
            .map(|n: i64| {
                let late = if n % 7 == 3 { n * 7919 % 500_000 } else { 0 };
                start + n / 5 * 20_000 + n / 400 * 3_000_000 - late
            })
            .collect();
        assert!(!log.is_sorted());
        for every in [1, 3, 50, 401, 5000] {
            assert!(read(&log, every).into_iter().eq(0..log.len()), "{every}");
        }
        assert!(read(&[start; 300], 7).into_iter().eq(0..300));
        assert!(read(&[], 1).is_empty());
    }
}
