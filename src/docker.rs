//! A small read-only Docker Engine API client. Only GET requests are ever made.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Response, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::net::{TcpStream, UnixStream};

use crate::filter::LineFilter;
use crate::host;
use crate::http;
use crate::jobs::docker_jobs;
use crate::model::{
    ContainerInfo, ContainerSample, ContainerSize, ContainerSizes, ContainerUsage, HostInfo,
    LogEvent, LogRange, MemUsage, NetBytes, RangeLine, RangeQuery, StatsSample, StreamKind,
};

/// Longest single log message forwarded; longer ones are truncated.
const MAX_LINE: usize = 16 * 1024;

/// The most lines one read of a range returns.
pub const MAX_RANGE_LINES: u32 = 5000;

/// How long Docker may take to add up the containers' disk usage.
pub const SIZES_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
enum Endpoint {
    Unix(PathBuf),
    Tcp(String),
}

#[derive(Clone, Debug)]
pub struct Docker {
    endpoint: Endpoint,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawContainer {
    id: String,
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    image: String,
    #[serde(default, rename = "ImageID")]
    image_id: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    created: i64,
    #[serde(default)]
    ports: Option<Vec<RawPort>>,
    #[serde(default)]
    labels: Option<HashMap<String, String>>,
    #[serde(default)]
    host_config: RawHostConfig,
    /// Only with `size=1`. Docker leaves zeroes out.
    #[serde(default)]
    size_rw: u64,
    #[serde(default)]
    size_root_fs: u64,
}

impl RawContainer {
    fn name(&self) -> String {
        match self.names.first() {
            Some(n) => n.trim_start_matches('/').to_string(),
            None => self.id.chars().take(12).collect(),
        }
    }

    /// The job it belongs to, if any.
    fn job(&self) -> Option<String> {
        docker_jobs::job_of(&self.name(), self.labels.as_ref()?).map(String::from)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawPort {
    #[serde(default, rename = "IP")]
    ip: String,
    /// Missing if it isn't published.
    public_port: Option<u16>,
    #[serde(default, rename = "Type")]
    kind: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct RawHostConfig {
    #[serde(default)]
    network_mode: String,
}

/// `/containers/{id}/stats`. Docker sends empty objects for what the kernel
/// doesn't account, so everything is optional.
#[derive(Deserialize)]
struct RawStats {
    #[serde(default)]
    read: String,
    #[serde(default)]
    cpu_stats: RawCpuStats,
    #[serde(default)]
    memory_stats: RawMemStats,
    #[serde(default)]
    networks: Option<HashMap<String, RawNetStats>>,
}

#[derive(Deserialize, Default)]
struct RawCpuStats {
    #[serde(default)]
    cpu_usage: RawCpuUsage,
}

#[derive(Deserialize, Default)]
struct RawCpuUsage {
    #[serde(default)]
    total_usage: u64,
}

#[derive(Deserialize, Default)]
struct RawMemStats {
    usage: Option<u64>,
    #[serde(default)]
    limit: u64,
    #[serde(default)]
    stats: Option<HashMap<String, u64>>,
}

#[derive(Deserialize)]
struct RawNetStats {
    #[serde(default)]
    rx_bytes: u64,
    #[serde(default)]
    tx_bytes: u64,
}

impl RawStats {
    fn usage(self) -> ContainerUsage {
        ContainerUsage {
            at: parse_ts(self.read.as_bytes()).unwrap_or_else(now_micros),
            cpu_ns: self.cpu_stats.cpu_usage.total_usage,
            mem: self.memory_stats.usage.map(|usage| {
                // Without the page cache the kernel can drop, like `docker
                // stats`: inactive_file on cgroup v2, total_inactive_file on v1.
                let stats = self.memory_stats.stats.unwrap_or_default();
                let cache = stats
                    .get("total_inactive_file")
                    .or_else(|| stats.get("inactive_file"))
                    .copied()
                    .unwrap_or(0);
                MemUsage {
                    used: usage.saturating_sub(cache),
                    total: self.memory_stats.limit,
                }
            }),
            net: self.networks.filter(|n| !n.is_empty()).map(|n| {
                n.values().fold(NetBytes::default(), |sum, i| NetBytes {
                    rx: sum.rx + i.rx_bytes,
                    tx: sum.tx + i.tx_bytes,
                })
            }),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawInfo {
    #[serde(default)]
    name: String,
    #[serde(default)]
    server_version: String,
    #[serde(default)]
    operating_system: String,
    #[serde(default)]
    architecture: String,
    #[serde(default, rename = "NCPU")]
    ncpu: i64,
    #[serde(default)]
    mem_total: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Inspect {
    state: InspectState,
    config: InspectConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectState {
    #[serde(default)]
    status: String,
    #[serde(default)]
    started_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectConfig {
    #[serde(default)]
    tty: bool,
}

impl Docker {
    pub fn new(spec: &str) -> Self {
        let endpoint = if let Some(rest) = spec
            .strip_prefix("tcp://")
            .or_else(|| spec.strip_prefix("http://"))
        {
            Endpoint::Tcp(rest.trim_end_matches('/').to_string())
        } else {
            Endpoint::Unix(PathBuf::from(spec.strip_prefix("unix://").unwrap_or(spec)))
        };
        Docker { endpoint }
    }

    async fn get(&self, path: &str) -> Result<Response<Incoming>> {
        match &self.endpoint {
            Endpoint::Unix(p) => {
                let s = UnixStream::connect(p)
                    .await
                    .with_context(|| format!("connect to Docker socket {}", p.display()))?;
                http::send(s, http::get(path, "docker")?).await
            }
            Endpoint::Tcp(addr) => {
                let s = TcpStream::connect(addr)
                    .await
                    .with_context(|| format!("connect to Docker at {addr}"))?;
                http::send(s, http::get(path, addr)?).await
            }
        }
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.get_json_within(path, Duration::from_secs(15)).await
    }

    async fn get_json_within<T: DeserializeOwned>(&self, path: &str, limit: Duration) -> Result<T> {
        let body =
            tokio::time::timeout(limit, async { http::read_ok(self.get(path).await?).await })
                .await
                .context("Docker request timed out")??;
        serde_json::from_slice(&body).context("decode Docker response")
    }

    pub async fn info(&self) -> Result<HostInfo> {
        let i: RawInfo = self.get_json("/info").await?;
        let cpu = host::cpu();
        Ok(HostInfo {
            version: crate::VERSION.to_string(),
            hostname: i.name,
            docker_version: i.server_version,
            os: i.operating_system,
            arch: i.architecture,
            cpus: i.ncpu,
            mem_total: i.mem_total,
            cpu_model: cpu.model,
            cores: cpu.cores,
        })
    }

    /// Every container. Those of jobs are marked, not left out: their logs are found through this list.
    pub async fn containers(&self) -> Result<Vec<ContainerInfo>> {
        let raw: Vec<RawContainer> = self.get_json("/containers/json?all=1").await?;
        let mut out: Vec<ContainerInfo> = raw
            .into_iter()
            .map(|c| {
                let (name, job) = (c.name(), c.job());
                let labels = c.labels.unwrap_or_default();
                ContainerInfo {
                    id: c.id,
                    name,
                    image: c.image,
                    state: c.state,
                    status: c.status,
                    created: c.created,
                    project: labels.get("com.docker.compose.project").cloned(),
                    service: labels.get("com.docker.compose.service").cloned(),
                    image_id: Some(c.image_id).filter(|i| !i.is_empty()),
                    version: labels.get("org.opencontainers.image.version").cloned(),
                    revision: labels.get("org.opencontainers.image.revision").cloned(),
                    job,
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// The machine's own addresses that `port` is published on, by any container. Not those that stand for all or for the
    /// machine itself: they don't say how others reach it.
    pub async fn published(&self, port: u16) -> Result<Vec<SocketAddr>> {
        let raw: Vec<RawContainer> = self.get_json("/containers/json").await?;
        let mut all: Vec<SocketAddr> = raw
            .iter()
            .flat_map(|c| c.ports.iter().flatten())
            .filter(|p| p.kind == "tcp" && p.public_port == Some(port))
            .filter_map(|p| p.ip.parse::<IpAddr>().ok())
            .filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
            .map(|ip| SocketAddr::new(ip, port))
            .collect();
        all.sort_unstable();
        all.dedup();
        Ok(all)
    }

    /// Usage counters of the machine and its running containers, without those of jobs.
    pub async fn sample(&self) -> Result<StatsSample> {
        let raw: Vec<RawContainer> = self.get_json("/containers/json").await?;
        let shown = raw.into_iter().filter(|c| c.job().is_none());
        let results: Vec<_> = futures_util::stream::iter(shown)
            .map(|c| self.sample_container(c))
            .buffer_unordered(8)
            .collect()
            .await;
        let failed = results.iter().all(|(c, _)| c.usage.is_none());
        let mut containers = Vec::with_capacity(results.len());
        let mut error = None;
        for (c, e) in results {
            containers.push(c);
            error = error.or(e);
        }
        Ok(StatsSample {
            at: now_micros(),
            host: host::stats(),
            containers,
            containers_error: error.filter(|_| failed),
        })
    }

    /// Usage counters of the machine alone, without asking Docker.
    pub fn host_sample() -> StatsSample {
        StatsSample {
            at: now_micros(),
            host: host::stats(),
            containers: Vec::new(),
            containers_error: None,
        }
    }

    async fn sample_container(&self, c: RawContainer) -> (ContainerSample, Option<String>) {
        const LIMIT: Duration = Duration::from_secs(5);
        // one-shot: don't wait a second for a second sample to compare with.
        let path = format!("/containers/{}/stats?stream=false&one-shot=true", c.id);
        let (stats, inspect) = tokio::join!(
            self.get_json_within::<RawStats>(&path, LIMIT),
            tokio::time::timeout(LIMIT, self.inspect(&c.id)),
        );
        let started_at = match inspect {
            Ok(Ok(Some(i))) => parse_ts(i.state.started_at.as_bytes()).map(|t| t / 1_000_000),
            _ => None,
        };
        let (usage, error) = match stats {
            Ok(s) => (Some(s.usage()), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        let sample = ContainerSample {
            net_from: c
                .host_config
                .network_mode
                .strip_prefix("container:")
                .map(String::from),
            id: c.id,
            started_at,
            usage,
        };
        (sample, error)
    }

    /// Disk space of every container, without those of jobs. Docker walks the containers' files for
    /// this, so it can take a while: don't ask often.
    pub async fn sizes(&self) -> Result<ContainerSizes> {
        let raw: Vec<RawContainer> = self
            .get_json_within("/containers/json?all=1&size=1", SIZES_TIMEOUT)
            .await?;
        Ok(raw
            .into_iter()
            .filter(|c| c.job().is_none())
            .map(|c| {
                let size = ContainerSize {
                    written: c.size_rw,
                    image: c.size_root_fs.saturating_sub(c.size_rw),
                };
                (c.id, size)
            })
            .collect())
    }

    /// Returns `Ok(None)` if the container does not exist.
    async fn inspect(&self, id: &str) -> Result<Option<Inspect>> {
        let res = self.get(&format!("/containers/{id}/json")).await?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let body = http::read_ok(res).await?;
        Ok(Some(serde_json::from_slice(&body)?))
    }

    /// Reads one container's logs in a time range without following them.
    /// Without a filter Docker's `tail` picks the newest `limit` lines; with
    /// one every line in the range is read, until `budget` runs out, and the
    /// newest `limit` matches are kept.
    pub async fn logs_range(&self, q: &RangeQuery, budget: Duration) -> Result<LogRange> {
        let filter = LineFilter::new(&q.filter)?;
        let deadline = tokio::time::Instant::now() + budget;
        let containers = self.containers().await?;
        let id = resolve_ids(&containers, std::slice::from_ref(&q.container))?.remove(0);
        let inspect = self
            .inspect(&id)
            .await?
            .with_context(|| format!("no such container: {}", q.container))?;
        let mut c = Collector {
            filter: &filter,
            since: q.since,
            until: q.until,
            limit: q.limit.clamp(1, MAX_RANGE_LINES) as usize,
            lines: VecDeque::new(),
            matched: 0,
            scanned: 0,
            last: None,
        };
        let ts = |t: i64| format!("{}.{:06}", t.div_euclid(1_000_000), t.rem_euclid(1_000_000));
        let mut path = format!("/containers/{id}/logs?follow=0&stdout=1&stderr=1&timestamps=1");
        if let Some(s) = q.since {
            path.push_str(&format!("&since={}", ts(s)));
        }
        if let Some(u) = q.until {
            path.push_str(&format!("&until={}", ts(u)));
        }
        if filter.is_empty() {
            path.push_str(&format!("&tail={}", c.limit));
        }
        let res = tokio::time::timeout_at(deadline, self.get(&path))
            .await
            .context("Docker request timed out")??;
        if !res.status().is_success() {
            http::read_ok(res).await?;
            bail!("Docker refused to read the logs");
        }
        let mut decoder = Decoder::new(inspect.config.tty);
        let mut body = res.into_body();
        let mut complete = true;
        loop {
            let frame = match tokio::time::timeout_at(deadline, body.frame()).await {
                Err(_) => {
                    complete = false;
                    break;
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => bail!("read logs: {e}"),
                Ok(Some(Ok(f))) => f,
            };
            let Ok(data) = frame.into_data() else {
                continue;
            };
            for (kind, raw) in decoder.push(&data) {
                c.push(&id, kind, &raw);
            }
        }
        if complete {
            for (kind, raw) in decoder.finish() {
                c.push(&id, kind, &raw);
            }
        }
        Ok(LogRange {
            lines: c.lines.into(),
            matched: c.matched,
            scanned: c.scanned,
            complete,
            scanned_until: c.last,
        })
    }

    /// Follows the logs of several containers, merged into one stream.
    pub fn follow_many(
        &self,
        ids: Vec<String>,
        tail: Option<u32>,
        since_micros: Option<i64>,
    ) -> Pin<Box<dyn Stream<Item = LogEvent> + Send>> {
        let streams = ids
            .into_iter()
            .map(|id| self.clone().follow(id, tail, since_micros));
        Box::pin(futures_util::stream::select_all(streams))
    }

    /// Follows one container's logs forever: when the container stops the
    /// stream waits for it to start again and resumes where it left off. It
    /// ends only when the container is removed.
    pub fn follow(
        self,
        id: String,
        tail: Option<u32>,
        since_micros: Option<i64>,
    ) -> Pin<Box<dyn Stream<Item = LogEvent> + Send>> {
        Box::pin(async_stream::stream! {
            let mut last_t: Option<i64> = since_micros;
            let started = now_micros();
            let mut first = true;
            loop {
                let inspect = match self.inspect(&id).await {
                    Ok(Some(i)) => i,
                    Ok(None) => {
                        yield LogEvent::state(&id, "removed", None);
                        return;
                    }
                    Err(e) => {
                        yield LogEvent::state(&id, "error", Some(format!("{e:#}")));
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        continue;
                    }
                };
                yield LogEvent::state(&id, &inspect.state.status, None);

                let mut path = format!(
                    "/containers/{id}/logs?follow=1&stdout=1&stderr=1&timestamps=1"
                );
                // On the first request honour `tail`/`since`; when resuming
                // after a restart continue from the last line we saw.
                let since = if first { last_t } else { Some(last_t.unwrap_or(started)) };
                match since {
                    Some(t) => path.push_str(&format!("&since={}.{:06}", t.div_euclid(1_000_000), t.rem_euclid(1_000_000))),
                    None => match tail {
                        Some(n) => path.push_str(&format!("&tail={n}")),
                        None => path.push_str("&tail=all"),
                    },
                }
                // Docker's `since` is not exact, so also drop anything at or before it.
                let resume_after = if first { since_micros.map(|s| s - 1) } else { since };
                first = false;

                match self.get(&path).await {
                    Ok(res) if res.status().is_success() => {
                        let mut decoder = Decoder::new(inspect.config.tty);
                        let mut body = res.into_body();
                        loop {
                            let frame = match body.frame().await {
                                Some(Ok(f)) => f,
                                Some(Err(e)) => {
                                    tracing::debug!("log stream for {id} broke: {e}");
                                    break;
                                }
                                None => break,
                            };
                            let Ok(data) = frame.into_data() else { continue };
                            for (kind, raw) in decoder.push(&data) {
                                let ev = to_event(&id, kind, &raw);
                                if let (Some(after), Some(t)) = (resume_after, ev.time())
                                    && t <= after {
                                        continue;
                                    }
                                last_t = ev.time().or(last_t);
                                yield ev;
                            }
                        }
                        for (kind, raw) in decoder.finish() {
                            let ev = to_event(&id, kind, &raw);
                            last_t = ev.time().or(last_t);
                            yield ev;
                        }
                    }
                    Ok(res) => {
                        let status = res.status();
                        let text = res.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
                        yield LogEvent::state(&id, "error", Some(format!("Docker returned {status}: {}", String::from_utf8_lossy(&text).trim())));
                    }
                    Err(e) => {
                        yield LogEvent::state(&id, "error", Some(format!("{e:#}")));
                    }
                }

                // The log stream ended: the container stopped (or Docker
                // restarted). Wait until it runs again.
                let mut announced = false;
                loop {
                    match self.inspect(&id).await {
                        Ok(None) => {
                            yield LogEvent::state(&id, "removed", None);
                            return;
                        }
                        Ok(Some(i)) if i.state.status == "running" => break,
                        Ok(Some(i)) => {
                            if !announced {
                                yield LogEvent::state(&id, &i.state.status, None);
                                announced = true;
                            }
                        }
                        Err(_) => {}
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        })
    }
}

/// Keeps the newest matching lines of a range.
struct Collector<'a> {
    filter: &'a LineFilter,
    since: Option<i64>,
    until: Option<i64>,
    limit: usize,
    lines: VecDeque<RangeLine>,
    matched: u64,
    scanned: u64,
    last: Option<i64>,
}

impl Collector<'_> {
    fn push(&mut self, id: &str, kind: StreamKind, raw: &[u8]) {
        let LogEvent::Line { s, t, m, .. } = to_event(id, kind, raw) else {
            return;
        };
        // Docker's `since` and `until` aren't exact.
        if self.since.is_some_and(|x| t < x) || self.until.is_some_and(|x| t >= x) {
            return;
        }
        self.scanned += 1;
        self.last = Some(t);
        if !self.filter.matches(s, &m) {
            return;
        }
        self.matched += 1;
        self.lines.push_back(RangeLine { t, s, m });
        if self.lines.len() > self.limit {
            self.lines.pop_front();
        }
    }
}

fn to_event(id: &str, kind: StreamKind, raw: &[u8]) -> LogEvent {
    // With timestamps=1 every line starts with an RFC 3339 timestamp and a space.
    let (t, msg) = match raw.iter().position(|b| *b == b' ') {
        Some(pos) => match parse_ts(&raw[..pos]) {
            Some(t) => (t, &raw[pos + 1..]),
            None => (now_micros(), raw),
        },
        None => match parse_ts(raw) {
            Some(t) => (t, &raw[raw.len()..]),
            None => (now_micros(), raw),
        },
    };
    let msg = if msg.len() > MAX_LINE {
        &msg[..MAX_LINE]
    } else {
        msg
    };
    let mut m = String::from_utf8_lossy(msg).into_owned();
    if m.ends_with('\r') {
        m.pop();
    }
    LogEvent::Line {
        c: id.to_string(),
        s: kind,
        t,
        m,
    }
}

pub fn parse_ts(b: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(b).ok()?;
    let t = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()?;
    Some((t.unix_timestamp_nanos() / 1000) as i64)
}

pub fn now_micros() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1000) as i64
}

/// Turns Docker's log byte stream into lines. Non-TTY containers use the
/// multiplexed format: an 8 byte header `[stream, 0, 0, 0, len(u32 BE)]`
/// followed by `len` bytes of payload.
pub struct Decoder {
    tty: bool,
    pending: Vec<u8>,
    out: Vec<u8>,
    err: Vec<u8>,
}

impl Decoder {
    pub fn new(tty: bool) -> Self {
        Decoder {
            tty,
            pending: Vec::new(),
            out: Vec::new(),
            err: Vec::new(),
        }
    }

    pub fn push(&mut self, data: &Bytes) -> Vec<(StreamKind, Vec<u8>)> {
        let mut lines = Vec::new();
        if self.tty {
            split_lines(&mut self.out, data, StreamKind::Stdout, &mut lines);
            return lines;
        }
        self.pending.extend_from_slice(data);
        let mut offset = 0;
        while self.pending.len() - offset >= 8 {
            let header = &self.pending[offset..offset + 8];
            let len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
            if self.pending.len() - offset < 8 + len {
                break;
            }
            let (kind, buf) = match header[0] {
                2 => (StreamKind::Stderr, &mut self.err),
                _ => (StreamKind::Stdout, &mut self.out),
            };
            let payload = &self.pending[offset + 8..offset + 8 + len];
            split_lines(buf, payload, kind, &mut lines);
            offset += 8 + len;
        }
        self.pending.drain(..offset);
        lines
    }

    pub fn finish(&mut self) -> Vec<(StreamKind, Vec<u8>)> {
        let mut lines = Vec::new();
        if !self.out.is_empty() {
            lines.push((StreamKind::Stdout, std::mem::take(&mut self.out)));
        }
        if !self.err.is_empty() {
            lines.push((StreamKind::Stderr, std::mem::take(&mut self.err)));
        }
        lines
    }
}

fn split_lines(
    buf: &mut Vec<u8>,
    data: &[u8],
    kind: StreamKind,
    out: &mut Vec<(StreamKind, Vec<u8>)>,
) {
    for chunk in data.split_inclusive(|b| *b == b'\n') {
        if let Some(line) = chunk.strip_suffix(b"\n") {
            buf.extend_from_slice(line);
            out.push((kind, std::mem::take(buf)));
        } else {
            buf.extend_from_slice(chunk);
            // Guard against a writer that never emits a newline.
            if buf.len() > 4 * MAX_LINE {
                out.push((kind, std::mem::take(buf)));
            }
        }
    }
}

/// Checks the container list for a name/id and returns its id.
pub fn resolve_ids(containers: &[ContainerInfo], refs: &[String]) -> Result<Vec<String>> {
    refs.iter()
        .map(|r| {
            containers
                .iter()
                .find(|c| {
                    c.id == *r || c.name == *r || (r.len() >= 12 && c.id.starts_with(r.as_str()))
                })
                .map(|c| c.id.clone())
                .with_context(|| format!("no such container: {r}"))
        })
        .collect::<Result<Vec<_>>>()
        .and_then(|v| {
            if v.is_empty() {
                bail!("no containers requested")
            } else {
                Ok(v)
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stream: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![stream, 0, 0, 0];
        v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn multiplexed_frames_split_across_chunks() {
        let mut data = frame(1, b"2024-01-02T03:04:05.123456789Z hello\n");
        data.extend(frame(2, b"2024-01-02T03:04:06Z oops\n"));
        let mut d = Decoder::new(false);
        let (a, b) = data.split_at(13);
        let mut lines = d.push(&Bytes::copy_from_slice(a));
        assert!(lines.is_empty());
        lines.extend(d.push(&Bytes::copy_from_slice(b)));
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].0, StreamKind::Stderr);
        match to_event("x", lines[0].0, &lines[0].1) {
            LogEvent::Line { t, m, .. } => {
                assert_eq!(m, "hello");
                assert_eq!(t, 1704164645123456);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn container_usage() {
        let s: RawStats = serde_json::from_str(
            r#"{"read":"2026-12-19T12:54:09.197640Z",
                "cpu_stats":{"cpu_usage":{"total_usage":85631000}},
                "memory_stats":{"usage":5000,"limit":9000,"stats":{"inactive_file":1000}},
                "networks":{"eth0":{"rx_bytes":4,"tx_bytes":1},"eth1":{"rx_bytes":6,"tx_bytes":2}}}"#,
        )
        .unwrap();
        let u = s.usage();
        assert_eq!(u.at, 1797684849197640);
        assert_eq!(u.cpu_ns, 85631000);
        assert_eq!(
            u.mem,
            Some(MemUsage {
                used: 4000,
                total: 9000
            })
        );
        assert_eq!(u.net, Some(NetBytes { rx: 10, tx: 3 }));
    }

    #[test]
    fn container_usage_without_memory_cgroup_or_network() {
        let s: RawStats = serde_json::from_str(
            r#"{"read":"2026-12-19T12:54:09Z","cpu_stats":{"cpu_usage":{"total_usage":1}},"memory_stats":{}}"#,
        )
        .unwrap();
        let u = s.usage();
        assert!(u.mem.is_none() && u.net.is_none());
    }

    #[test]
    fn tty_lines() {
        let mut d = Decoder::new(true);
        let lines = d.push(&Bytes::from_static(
            b"2024-01-02T03:04:05Z a\r\n2024-01-02T03:04:05Z b",
        ));
        assert_eq!(lines.len(), 1);
        let rest = d.finish();
        assert_eq!(rest.len(), 1);
        match to_event("x", lines[0].0, &lines[0].1) {
            LogEvent::Line { m, .. } => assert_eq!(m, "a"),
            _ => panic!(),
        }
    }
}
