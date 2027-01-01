//! How much a job may use: limits of its machine and of its key, of which the lower one counts.
//!
//! - What a job asks for is compared once, when it is submitted. More than a limit is refused, never reduced, and a job that was
//!   accepted keeps what it asked for.
//! - What it doesn't ask for is decided when it starts, with the limits of that moment: the usual default or the limit, whichever
//!   is lower. That is stored with the job, since the agent is told the run time again after a restart.

use driftwatch_proto::{DEFAULT_TIMEOUT, Reason};
use serde::{Deserialize, Serialize};

use super::{LONGEST, Spec};
use crate::jobs::Failure;
use crate::jobs::agent::Worker;

/// `None`: no limit. A field that this version doesn't know makes all of it unreadable, which allows nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    /// Seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
}

/// What a job got when it started.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Got {
    pub cpus: f64,
    pub memory_mb: u64,
    pub timeout: u64,
}

fn lower<T: PartialOrd>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if b < a { b } else { a }),
        (a, b) => a.or(b),
    }
}

impl Limits {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Within what a job could ask for at all: otherwise a job without a wish would fail with its limit.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.cpus.is_some_and(|c| !(0.01..=1e6).contains(&c)) {
            return Err("a limit for CPUs has to be at least 0.01");
        }
        if self.memory_mb.is_some_and(|m| !(6..=1 << 30).contains(&m)) {
            return Err("a limit for memory has to be at least 6 MB");
        }
        if self.timeout.is_some_and(|t| !(1..=LONGEST).contains(&t)) {
            return Err("a limit for the run time has to be at least a second");
        }
        Ok(())
    }

    pub fn and(self, other: Self) -> Self {
        Self {
            cpus: lower(self.cpus, other.cpus),
            memory_mb: lower(self.memory_mb, other.memory_mb),
            timeout: lower(self.timeout, other.timeout),
        }
    }
}

/// Refuses a job that asks for more than it may get.
pub(super) fn check(spec: &Spec, machine: Limits, key: Limits) -> Result<(), Failure> {
    fn one<T: PartialOrd + Copy + ToString>(
        asked: Option<T>,
        (machine, key): (Option<T>, Option<T>),
        unit: &str,
    ) -> Result<(), Failure> {
        let (Some(asked), Some(limit)) = (asked, lower(machine, key)) else {
            return Ok(());
        };
        if asked <= limit {
            return Ok(());
        }
        let whose = if machine == Some(limit) {
            "machine"
        } else {
            "key"
        };
        let (asked, limit) = (asked.to_string(), limit.to_string());
        Err(Failure::new(
            Reason::NotAllowed,
            format!("the job asks for {asked} {unit}, and the {whose} allows at most {limit}"),
        ))
    }
    one(spec.cpus, (machine.cpus, key.cpus), "CPUs")?;
    one(
        spec.memory_mb,
        (machine.memory_mb, key.memory_mb),
        "MB of memory",
    )?;
    one(
        spec.timeout,
        (machine.timeout, key.timeout),
        "seconds to run",
    )
}

/// What a job gets that starts now, and the CPUs and memory to tell its agent. Those are left out where the machine's own
/// default counts, all CPUs and 80% of its memory: a limit above that must not reach Docker as if somebody had asked for it.
pub(super) fn at_start(
    spec: &Spec,
    limits: Limits,
    worker: &Worker,
) -> (Option<f64>, Option<u64>, Got) {
    let all = f64::from(worker.cpus);
    let most = worker.memory_mb * 8 / 10;
    let cpus = spec.cpus.or(limits.cpus.filter(|l| *l < all));
    let memory_mb = spec.memory_mb.or(limits.memory_mb.filter(|l| *l < most));
    let usual = || {
        limits
            .timeout
            .map_or(DEFAULT_TIMEOUT, |l| l.min(DEFAULT_TIMEOUT))
    };
    let got = Got {
        cpus: cpus.unwrap_or(all),
        memory_mb: memory_mb.unwrap_or(most),
        timeout: spec.timeout.unwrap_or_else(usual),
    };
    (cpus, memory_mb, got)
}
