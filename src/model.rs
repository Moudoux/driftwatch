//! Types shared between agent, control server and the web UI (JSON).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    pub image: String,
    /// created, running, paused, restarting, removing, exited, dead
    pub state: String,
    /// Human readable status, e.g. "Up 3 hours (healthy)".
    pub status: String,
    /// Unix seconds.
    pub created: i64,
    /// `com.docker.compose.project`, if the container belongs to a compose project.
    pub project: Option<String>,
    /// `com.docker.compose.service`.
    pub service: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInfo {
    pub version: String,
    pub hostname: String,
    pub docker_version: String,
    pub os: String,
    pub arch: String,
    pub cpus: i64,
    pub mem_total: i64,
    /// Missing from agents before usage stats.
    #[serde(default)]
    pub cpu_model: Option<String>,
    /// Physical cores, if known; `cpus` counts threads.
    #[serde(default)]
    pub cores: Option<u32>,
}

// ---- usage ----
// Agents keep no state, so they report raw counters; the control server turns
// two samples into rates.

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CpuTimes {
    /// Clock ticks since boot, over all cores.
    pub busy: u64,
    pub total: u64,
}

/// Bytes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MemUsage {
    pub used: u64,
    /// The machine's memory, or the container's limit.
    pub total: u64,
}

/// Bytes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DiskUsage {
    pub used: u64,
    /// What unprivileged programs can still write; less than `total - used` on
    /// file systems with reserved blocks.
    pub available: u64,
    pub total: u64,
}

/// Bytes since boot, or since the container started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct NetBytes {
    pub rx: u64,
    pub tx: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStats {
    pub cpu: Option<CpuTimes>,
    pub mem: Option<MemUsage>,
    /// The file system Docker stores its data on.
    pub disk: Option<DiskUsage>,
    /// Physical interfaces. `None` if the host's counters aren't mounted.
    pub net: Option<NetBytes>,
    /// Unix seconds.
    pub booted_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerSample {
    pub id: String,
    /// Unix seconds.
    pub started_at: Option<i64>,
    /// `None` if Docker (or a proxy in front of it) didn't give any.
    pub usage: Option<ContainerUsage>,
    /// The container whose network this one uses (`network_mode: service:x`).
    /// Both report the same traffic.
    pub net_from: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerUsage {
    /// When the counters were read, in Unix microseconds.
    pub at: i64,
    /// CPU time used since the container started.
    pub cpu_ns: u64,
    /// `None` if the kernel's memory cgroup is off.
    pub mem: Option<MemUsage>,
    /// `None` for containers on the host's network.
    pub net: Option<NetBytes>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsSample {
    /// Unix microseconds.
    pub at: i64,
    pub host: HostStats,
    /// Running containers.
    pub containers: Vec<ContainerSample>,
    /// Why containers have no usage, if none of them has.
    pub containers_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerSize {
    /// Bytes the container wrote to its own file system (not to volumes).
    pub written: u64,
    /// The image's bytes, shared by every container of that image.
    pub image: u64,
}

/// By container id.
pub type ContainerSizes = HashMap<String, ContainerSize>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamKind {
    #[serde(rename = "o")]
    Stdout,
    #[serde(rename = "e")]
    Stderr,
}

/// One event in a log stream. Kept terse because there can be a lot of them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "k")]
pub enum LogEvent {
    /// A log line.
    #[serde(rename = "l")]
    Line {
        /// Container id.
        c: String,
        s: StreamKind,
        /// Unix time in microseconds.
        t: i64,
        /// The message.
        m: String,
    },
    /// The state of a stream changed (container stopped/started, agent
    /// unreachable, ...). `c` is a container id, or `*` for the whole stream.
    #[serde(rename = "s")]
    State {
        c: String,
        state: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        msg: Option<String>,
    },
}

impl LogEvent {
    pub fn state(c: impl Into<String>, state: &str, msg: Option<String>) -> Self {
        LogEvent::State {
            c: c.into(),
            state: state.into(),
            msg,
        }
    }

    pub fn time(&self) -> Option<i64> {
        match self {
            LogEvent::Line { t, .. } => Some(*t),
            LogEvent::State { .. } => None,
        }
    }
}

/// Container ids/names are put into URLs, so only allow a safe character set.
pub fn valid_container_ref(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
