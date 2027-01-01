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
    /// The id of the image it runs. This and the rest are missing from agents
    /// before update notifications.
    #[serde(default)]
    pub image_id: Option<String>,
    /// The image's `org.opencontainers.image.version`.
    #[serde(default)]
    pub version: Option<String>,
    /// The commit it was built from, `org.opencontainers.image.revision`.
    #[serde(default)]
    pub revision: Option<String>,
    /// The id of the job it belongs to. Missing from agents before jobs, which have no such containers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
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

// ---- reading a range of logs ----

/// What to read from one container's logs without following them: for the
/// MCP tools, through the agent's `/v1/logs/range`.
#[derive(Debug, Clone, Default)]
pub struct RangeQuery {
    /// Container id or name.
    pub container: String,
    /// Unix microseconds, inclusive.
    pub since: Option<i64>,
    /// Unix microseconds, exclusive.
    pub until: Option<i64>,
    /// At most this many lines come back: the newest that match.
    pub limit: u32,
    pub filter: crate::filter::FilterSpec,
}

/// One line of a [`LogRange`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RangeLine {
    /// Unix microseconds.
    pub t: i64,
    pub s: StreamKind,
    pub m: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogRange {
    /// Oldest first.
    pub lines: Vec<RangeLine>,
    /// Lines that matched, including those beyond `limit`.
    pub matched: u64,
    /// Lines read.
    pub scanned: u64,
    /// False if reading stopped at the time limit before the end of the range;
    /// `scanned_until` says how far it got.
    pub complete: bool,
    /// Unix microseconds of the last line read.
    pub scanned_until: Option<i64>,
}

impl RangeQuery {
    /// The query string of the agent's `/v1/logs/range`.
    pub fn encode(&self) -> String {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        q.append_pair("container", &self.container);
        if let Some(s) = self.since {
            q.append_pair("since", &s.to_string());
        }
        if let Some(u) = self.until {
            q.append_pair("until", &u.to_string());
        }
        q.append_pair("limit", &self.limit.to_string());
        let f = &self.filter;
        // Agents read one `exclude` regex with the pattern's switches.
        let (pattern, exclude, regex) = match f.wire_exclude() {
            Some((pattern, exclude)) => (pattern, exclude, true),
            None => (f.pattern.clone(), String::new(), f.regex),
        };
        if !pattern.is_empty() {
            q.append_pair("pattern", &pattern);
        }
        if !exclude.is_empty() {
            q.append_pair("exclude", &exclude);
        }
        if regex {
            q.append_pair("regex", "true");
        }
        if f.case_sensitive {
            q.append_pair("caseSensitive", "true");
        }
        match f.streams {
            crate::filter::Streams::Any => {}
            crate::filter::Streams::Stdout => {
                q.append_pair("streams", "stdout");
            }
            crate::filter::Streams::Stderr => {
                q.append_pair("streams", "stderr");
            }
        }
        q.finish()
    }
}

/// [`RangeQuery`] as the agent parses it: flat, since `serde(flatten)` can't
/// read numbers and booleans from a query string.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RangeParams {
    pub container: String,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub limit: Option<u32>,
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub exclude: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub streams: crate::filter::Streams,
}

impl From<RangeParams> for RangeQuery {
    fn from(p: RangeParams) -> Self {
        RangeQuery {
            container: p.container,
            since: p.since,
            until: p.until,
            limit: p.limit.unwrap_or(200),
            filter: crate::filter::FilterSpec {
                pattern: p.pattern,
                regex: p.regex,
                case_sensitive: p.case_sensitive,
                exclude: if p.exclude.is_empty() {
                    Vec::new()
                } else {
                    vec![crate::filter::Exclude {
                        text: p.exclude,
                        regex: p.regex,
                        case_sensitive: p.case_sensitive,
                    }]
                },
                streams: p.streams,
            },
        }
    }
}
