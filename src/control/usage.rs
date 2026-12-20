//! Turns the raw usage counters of two samples into what the UI shows.

use std::collections::HashMap;

use serde::Serialize;

use crate::model::{ContainerSample, CpuTimes, DiskUsage, MemUsage, NetBytes, StatsSample};

/// Samples closer together than this give no meaningful rate, and ones further
/// apart say nothing about now. In microseconds.
const MIN_GAP: i64 = 300_000;
const MAX_GAP: i64 = 60_000_000;
/// History samples are a minute apart; a slow or briefly unreachable machine
/// may stretch that a little.
const HISTORY_MAX_GAP: i64 = 5 * 60_000_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineStats {
    /// 0 to 100, over all cores.
    pub cpu: Option<f64>,
    pub mem: Option<MemUsage>,
    pub disk: Option<DiskUsage>,
    pub net: Option<NetStats>,
    /// Unix seconds.
    pub booted_at: Option<i64>,
    /// Running containers, by id.
    pub containers: HashMap<String, ContainerStats>,
    pub containers_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerStats {
    /// Percent of one core, like `docker stats`: 200 is two busy cores.
    pub cpu: Option<f64>,
    /// `total` is the container's limit, or the machine's memory without one.
    pub mem: Option<MemUsage>,
    pub net: Option<NetStats>,
    /// The id of the container whose network this one uses.
    pub net_from: Option<String>,
    /// Unix seconds.
    pub started_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetStats {
    /// Bytes since boot, or since the container started.
    pub rx: u64,
    pub tx: u64,
    /// Bytes per second.
    pub rx_rate: Option<u64>,
    pub tx_rate: Option<u64>,
}

/// One point of a machine's usage history: CPU and network are averages
/// since the previous sample, memory is what it is now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoryPoint {
    /// Unix seconds.
    pub at: i64,
    pub cpu: Option<f64>,
    pub mem: Option<MemUsage>,
    /// Bytes per second.
    pub rx_rate: Option<u64>,
    pub tx_rate: Option<u64>,
}

pub fn history_point(prev: Option<&StatsSample>, cur: &StatsSample) -> HistoryPoint {
    let gap = prev.and_then(|p| gap_within(p.at, cur.at, HISTORY_MAX_GAP));
    let prev_host = gap.and(prev).map(|p| &p.host);
    let net = cur
        .host
        .net
        .map(|n| net(prev_host.and_then(|p| p.net), n, gap));
    HistoryPoint {
        at: cur.at / 1_000_000,
        cpu: prev_host.and_then(|p| host_cpu(p.cpu?, cur.host.cpu?)),
        mem: cur.host.mem,
        rx_rate: net.and_then(|n| n.rx_rate),
        tx_rate: net.and_then(|n| n.tx_rate),
    }
}

/// The machine's busy share between two readings, in percent.
fn host_cpu(p: CpuTimes, c: CpuTimes) -> Option<f64> {
    let total = c.total.checked_sub(p.total).filter(|t| *t > 0)?;
    // iowait can go backwards a little, so busy may too.
    let busy = c.busy.saturating_sub(p.busy).min(total);
    Some(percent(busy as f64 / total as f64))
}

pub fn compute(prev: Option<&StatsSample>, cur: &StatsSample) -> MachineStats {
    let gap = prev.and_then(|p| gap(p.at, cur.at));
    let prev_host = gap.and(prev).map(|p| &p.host);
    MachineStats {
        cpu: prev_host.and_then(|p| host_cpu(p.cpu?, cur.host.cpu?)),
        mem: cur.host.mem,
        disk: cur.host.disk,
        net: cur
            .host
            .net
            .map(|n| net(prev_host.and_then(|p| p.net), n, gap)),
        booted_at: cur.host.booted_at,
        containers: cur
            .containers
            .iter()
            .map(|c| {
                let before = prev.and_then(|p| p.containers.iter().find(|x| x.id == c.id));
                (c.id.clone(), container(before, c))
            })
            .collect(),
        containers_error: cur.containers_error.clone(),
    }
}

fn container(prev: Option<&ContainerSample>, cur: &ContainerSample) -> ContainerStats {
    // The counters start over when the container does.
    let before = prev
        .filter(|p| p.started_at == cur.started_at)
        .and_then(|p| p.usage.as_ref());
    let usage = cur.usage.as_ref();
    let gap = before.zip(usage).and_then(|(p, c)| gap(p.at, c.at));
    ContainerStats {
        cpu: gap.and_then(|secs| {
            let ns = usage?.cpu_ns.checked_sub(before?.cpu_ns)?;
            Some(percent(ns as f64 / 1e9 / secs))
        }),
        mem: usage.and_then(|u| u.mem),
        net: usage
            .and_then(|u| u.net)
            .map(|n| net(before.and_then(|p| p.net), n, gap)),
        net_from: cur.net_from.clone(),
        started_at: cur.started_at,
    }
}

/// Seconds between two samples, if they can be compared.
fn gap(prev: i64, cur: i64) -> Option<f64> {
    gap_within(prev, cur, MAX_GAP)
}

fn gap_within(prev: i64, cur: i64, max: i64) -> Option<f64> {
    let d = cur - prev;
    (MIN_GAP..=max)
        .contains(&d)
        .then_some(d as f64 / 1_000_000.0)
}

fn net(prev: Option<NetBytes>, cur: NetBytes, gap: Option<f64>) -> NetStats {
    let rate = |before: u64, now: u64| {
        let bytes = now.checked_sub(before)?;
        Some((bytes as f64 / gap?).round() as u64)
    };
    NetStats {
        rx: cur.rx,
        tx: cur.tx,
        rx_rate: prev.and_then(|p| rate(p.rx, cur.rx)),
        tx_rate: prev.and_then(|p| rate(p.tx, cur.tx)),
    }
}

/// A fraction as percent with one decimal.
fn percent(fraction: f64) -> f64 {
    (fraction * 1000.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ContainerUsage, HostStats};

    const START: i64 = 1_797_680_000_000_000;

    /// `n` seconds in: the host is 25% busy, the container uses half a core.
    fn sample(n: u64, started_at: i64) -> StatsSample {
        let at = START + n as i64 * 1_000_000;
        let net = NetBytes {
            rx: 1000 * n,
            tx: 10 * n,
        };
        StatsSample {
            at,
            host: HostStats {
                cpu: Some(CpuTimes {
                    busy: 100 * n,
                    total: 400 * n,
                }),
                mem: None,
                disk: None,
                net: Some(net),
                booted_at: None,
            },
            containers: vec![ContainerSample {
                id: "a".into(),
                started_at: Some(started_at),
                usage: Some(ContainerUsage {
                    at,
                    cpu_ns: 500_000_000 * n,
                    mem: None,
                    net: Some(net),
                }),
                net_from: None,
            }],
            containers_error: None,
        }
    }

    #[test]
    fn rates_between_two_samples() {
        let s = compute(Some(&sample(10, 1)), &sample(14, 1));
        assert_eq!(s.cpu, Some(25.0));
        assert_eq!(s.net.unwrap().rx_rate, Some(1000));
        assert_eq!(s.containers["a"].cpu, Some(50.0));
        assert_eq!(s.containers["a"].net.unwrap().tx_rate, Some(10));
    }

    #[test]
    fn no_rates_without_a_comparable_sample() {
        let none = |prev: Option<&StatsSample>| {
            let s = compute(prev, &sample(100, 1));
            assert_eq!(s.cpu, None);
            assert_eq!(s.net.unwrap().rx_rate, None);
            assert_eq!(s.net.unwrap().rx, 100_000);
            assert_eq!(s.containers["a"].cpu, None);
        };
        none(None);
        none(Some(&sample(100, 1))); // the same moment
        none(Some(&sample(1, 1))); // too long ago
        none(Some(&sample(101, 1))); // the clock went back
    }

    #[test]
    fn history_points_average_over_minutes() {
        let p = history_point(Some(&sample(10, 1)), &sample(130, 1));
        assert_eq!(p.at, START / 1_000_000 + 130);
        assert_eq!(p.cpu, Some(25.0));
        assert_eq!(p.rx_rate, Some(1000));
        assert_eq!(p.tx_rate, Some(10));
        // Too far apart, or the first one: no rates.
        let p = history_point(Some(&sample(10, 1)), &sample(400, 1));
        assert_eq!((p.cpu, p.rx_rate), (None, None));
        assert_eq!(history_point(None, &sample(10, 1)).cpu, None);
    }

    #[test]
    fn a_restarted_container_starts_over() {
        let s = compute(Some(&sample(10, 1)), &sample(14, 2));
        assert_eq!(s.cpu, Some(25.0));
        assert_eq!(s.containers["a"].cpu, None);
        assert_eq!(s.containers["a"].net.unwrap().rx_rate, None);
    }
}
