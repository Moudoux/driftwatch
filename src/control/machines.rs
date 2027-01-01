//! The set of machines the control server can read logs from: the optional
//! local Docker socket plus every registered agent. A poller keeps a cached
//! status and container list for each one.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::{Method, Response};
use rustls_pki_types::ServerName;
use serde::Serialize;
use tokio::net::TcpStream;
use tokio::sync::{Notify, RwLock};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use super::db::{AgentRow, now};
use super::notify::rules::uptime_secs;
use super::power::{Phase, PowerView};
use super::usage::{self, MachineStats};
use crate::agent::{HEARTBEAT, RANGE_BUDGET};
use crate::docker::{Docker, SIZES_TIMEOUT};
use crate::hostwatch::{self, HostReport};
use crate::jobs::unix::{Refused, explained};
use crate::model::{
    ContainerInfo, ContainerSizes, HostInfo, LogEvent, LogRange, RangeQuery, StatsSample,
};
use crate::{dns, http, pki};

pub type EventStream = Pin<Box<dyn Stream<Item = LogEvent> + Send>>;

pub const LOCAL_ID: &str = "local";

/// Usage is only collected while someone has the UI open, which asks for the
/// machine list every 5 seconds.
const VIEW_TIMEOUT: Duration = Duration::from_secs(30);
const VIEWED_INTERVAL: Duration = Duration::from_secs(5);
/// Rates need two samples, so the second one follows soon.
const FIRST_INTERVAL: Duration = Duration::from_secs(2);
const SIZES_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// A full host state is at most 512 KiB as a file.
const MAX_HOST_BODY: usize = 2 << 20;
const HOST_TIMEOUT: Duration = Duration::from_secs(10);
const PRESENCE_TIMEOUT: Duration = Duration::from_secs(6);
const BOOT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct AgentClient {
    pub id: String,
    pub address: String,
    pub port: u16,
    pub fingerprint: String,
    pub tls: Arc<rustls::ClientConfig>,
    pub dns: Option<IpAddr>,
    /// Appended to single-label host names, e.g. `tail1234.ts.net`.
    pub search_domain: Option<String>,
}

/// The machine itself didn't answer: it took no connection, and refused none.
#[derive(Debug)]
struct Silent(String);

impl std::fmt::Display for Silent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Silent {}

impl AgentClient {
    fn dial_host(&self) -> String {
        match &self.search_domain {
            Some(d) if !self.address.contains('.') && !self.address.contains(':') => {
                format!("{}.{d}", self.address)
            }
            _ => self.address.clone(),
        }
    }

    /// Whether the host answers at all: it takes the connection, or refuses
    /// it because no agent listens.
    async fn host_answers(&self) -> bool {
        let connect = async {
            let addr = dns::resolve(&self.dial_host(), self.port, self.dns).await?;
            match TcpStream::connect(addr).await {
                Err(e) if e.kind() != std::io::ErrorKind::ConnectionRefused => Err(e.into()),
                _ => Ok::<_, anyhow::Error>(()),
            }
        };
        matches!(
            tokio::time::timeout(PRESENCE_TIMEOUT, connect).await,
            Ok(Ok(()))
        )
    }

    pub async fn get(&self, path: &str) -> Result<Response<Incoming>> {
        http::send(
            self.connect().await?,
            http::get(path, &pki::agent_san(&self.id))?,
        )
        .await
    }

    /// For the routes under `/v1/jobs`. Returns as soon as the answer begins, if it is a success.
    pub async fn send_job(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<Response<Incoming>, Refused> {
        let silent = |e: anyhow::Error| Refused::silent(format!("{e:#}"));
        let body = match body {
            None => Bytes::new(),
            // Without serde's message: the body has tokens and values of variables.
            Some(b) => serde_json::to_vec(b)
                .map_err(|_| Refused::silent("the request can't be written"))?
                .into(),
        };
        let request = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header(hyper::header::HOST, pki::agent_san(&self.id))
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(Full::new(body))
            .map_err(|e| silent(e.into()))?;
        let io = self.connect().await.map_err(silent)?;
        let response = http::send(io, request).await.map_err(silent)?;
        explained(response, "the agent").await
    }

    /// The same, with the whole answer, within `limit`.
    pub async fn ask_job(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
        limit: Duration,
    ) -> Result<Bytes, Refused> {
        let whole = async {
            let response = self.send_job(method, path, body).await?;
            http::read_ok_within(response, 4 << 20)
                .await
                .map_err(|e| Refused::silent(format!("{e:#}")))
        };
        tokio::time::timeout(limit, whole)
            .await
            .unwrap_or_else(|_| Err(Refused::silent("the agent didn't answer in time")))
    }

    /// How long an answer takes that the agent has at once: the median of some over one connection, without its handshakes.
    pub async fn response_time(&self) -> Result<Duration> {
        const TIMES: usize = 9;
        let ask = async {
            let io = hyper_util::rt::TokioIo::new(self.connect().await?);
            let (mut sender, connection) = hyper::client::conn::http1::handshake(io).await?;
            let connection = tokio::spawn(connection);
            let mut times = vec![];
            for _ in 0..TIMES {
                let request = http::get("/v1/jobs/ping", &pki::agent_san(&self.id))?;
                let start = std::time::Instant::now();
                http::read_ok_within(sender.send_request(request).await?, 1 << 10).await?;
                times.push(start.elapsed());
                sender.ready().await?;
            }
            connection.abort();
            times.sort_unstable();
            Ok(times[TIMES / 2])
        };
        tokio::time::timeout(Duration::from_secs(15), ask)
            .await
            .context("its agent answers too slowly")?
    }

    async fn connect(&self) -> Result<TlsStream<TcpStream>> {
        let host = self.dial_host();
        let addr = dns::resolve(&host, self.port, self.dns)
            .await
            .map_err(|e| Silent(format!("{e:#}")))?;
        let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
            .await
            .map_err(|_| Silent(format!("connecting to {host} ({addr}) timed out")))?;
        let tcp = tcp.map_err(|e| {
            let what = format!("connect to {host} ({addr})");
            match e.kind() {
                std::io::ErrorKind::ConnectionRefused => anyhow::Error::new(e).context(what),
                _ => Silent(format!("{what}: {e}")).into(),
            }
        })?;
        let _ = tcp.set_nodelay(true);
        // The TLS server name is the agent's certificate identity, independent
        // of how we reached it.
        let name = ServerName::try_from(pki::agent_san(&self.id))?;
        let tls = tokio::time::timeout(
            Duration::from_secs(5),
            TlsConnector::from(self.tls.clone()).connect(name, tcp),
        )
        .await
        .context("TLS handshake timed out")?
        .context("TLS handshake failed")?;
        let peer = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|c| c.first())
            .context("agent sent no certificate")?;
        if pki::fingerprint(peer.as_ref()) != self.fingerprint {
            bail!(
                "agent presented an outdated certificate; update its environment with the latest snippet"
            );
        }
        Ok(tls)
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.get_json_within(path, Duration::from_secs(15))
            .await?
            .with_context(|| format!("the agent has no {path}"))
    }

    /// `Ok(None)` if the agent doesn't know the path (an older release).
    async fn get_json_within<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        limit: Duration,
    ) -> Result<Option<T>> {
        self.get_json_bounded(path, limit, http::MAX_BODY).await
    }

    async fn get_json_bounded<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        limit: Duration,
        max: usize,
    ) -> Result<Option<T>> {
        let fut = async {
            let res = self.get(path).await?;
            if res.status() == hyper::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            let body = http::read_ok_within(res, max).await?;
            serde_json::from_slice(&body)
                .map(Some)
                .context("decode agent response")
        };
        tokio::time::timeout(limit, fut)
            .await
            .context("agent request timed out")?
    }
}

/// Whether a machine is on, as far as can be told from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Online,
    /// The host answers, but its agent or Docker doesn't.
    AgentAway,
    /// Off, or the network to it is down.
    Away,
}

pub enum Target {
    Local(Docker),
    Remote(AgentClient),
}

pub struct Machine {
    pub id: String,
    pub name: String,
    pub target: Target,
    /// Where the local machine's collector writes, if there is one.
    host_state: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub online: bool,
    pub checked_at: Option<i64>,
    pub last_seen: Option<i64>,
    pub error: Option<String>,
    pub latency_ms: Option<u64>,
    pub info: Option<HostInfo>,
    pub containers: Vec<ContainerInfo>,
    /// Only while someone is looking.
    pub stats: Option<MachineStats>,
    pub stats_error: Option<String>,
    /// Disk space per container id, refreshed every few minutes.
    pub sizes: ContainerSizes,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineView {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub address: Option<String>,
    /// `None` without power control.
    pub power: Option<PowerView>,
    #[serde(flatten)]
    pub status: Status,
}

impl Machine {
    pub fn local(name: String, docker: Docker, host_state: Option<PathBuf>) -> Self {
        Machine {
            id: LOCAL_ID.into(),
            name,
            target: Target::Local(docker),
            host_state,
        }
    }

    pub fn remote(
        row: &AgentRow,
        tls: Arc<rustls::ClientConfig>,
        dns: Option<IpAddr>,
        search_domain: Option<String>,
    ) -> Self {
        Machine {
            id: row.id.clone(),
            name: row.name.clone(),
            target: Target::Remote(AgentClient {
                id: row.id.clone(),
                address: row.address.clone(),
                port: row.port,
                fingerprint: row.fingerprint.clone(),
                tls,
                dns,
                search_domain,
            }),
            host_state: None,
        }
    }

    fn address(&self) -> Option<String> {
        match &self.target {
            Target::Local(_) => None,
            Target::Remote(c) => Some(format!("{}:{}", c.address, c.port)),
        }
    }

    pub async fn info(&self) -> Result<HostInfo> {
        match &self.target {
            Target::Local(d) => d.info().await,
            Target::Remote(c) => c.get_json("/v1/info").await,
        }
    }

    /// Without those of jobs. Everything that shows, counts or watches containers has them from here: the UI, usage,
    /// notifications and MCP. A job's log doesn't need this list.
    pub async fn containers(&self) -> Result<Vec<ContainerInfo>> {
        let mut all: Vec<ContainerInfo> = match &self.target {
            Target::Local(d) => d.containers().await?,
            Target::Remote(c) => c.get_json("/v1/containers").await?,
        };
        all.retain(|c| c.job.is_none());
        Ok(all)
    }

    /// Asks now, rather than trusting the last poll.
    pub async fn presence(&self) -> Presence {
        if let Ok(Ok(_)) = tokio::time::timeout(PRESENCE_TIMEOUT, self.info()).await {
            return Presence::Online;
        }
        match &self.target {
            Target::Remote(c) if !c.host_answers().await => Presence::Away,
            _ => Presence::AgentAway,
        }
    }

    async fn sample(&self) -> Result<StatsSample> {
        match &self.target {
            Target::Local(d) => d.sample().await,
            Target::Remote(c) => c
                .get_json_within("/v1/stats", Duration::from_secs(15))
                .await?
                .context("this agent is too old to report usage; update its image"),
        }
    }

    /// What the machine's collector says, with the events after `after`.
    /// Never an error: that it can't be read is worth knowing in itself.
    pub async fn host(&self, after: Option<(String, u64)>) -> HostReading {
        match &self.target {
            Target::Local(_) => HostReading::Report(
                hostwatch::read(self.host_state.clone(), after)
                    .await
                    .cleaned(),
            ),
            Target::Remote(c) => {
                let path = match &after {
                    Some((log, seq)) => format!("/v1/host?log={log}&after={seq}"),
                    None => "/v1/host".into(),
                };
                match c
                    .get_json_bounded::<HostReport>(&path, HOST_TIMEOUT, MAX_HOST_BODY)
                    .await
                {
                    Ok(Some(r)) => HostReading::Report(r.cleaned()),
                    Ok(None) => HostReading::OldAgent,
                    // Without the reason: it could quote the answer, and this
                    // log can be read through MCP.
                    Err(_) => {
                        tracing::debug!("couldn't read the host state of {}", self.id);
                        HostReading::Failed
                    }
                }
            }
        }
    }

    /// The machine's own usage counters, for the history.
    pub async fn host_sample(&self) -> Result<StatsSample> {
        match &self.target {
            Target::Local(_) => Ok(Docker::host_sample()),
            Target::Remote(c) => {
                // Agents from before `containers=false` send everything.
                let mut s: StatsSample = c
                    .get_json_within("/v1/stats?containers=false", Duration::from_secs(15))
                    .await?
                    .context("this agent is too old to report usage; update its image")?;
                s.containers.clear();
                Ok(s)
            }
        }
    }

    /// When it booted, by this server's clock, which its own may differ from.
    async fn booted_at(&self) -> Option<i64> {
        let sample = tokio::time::timeout(BOOT_TIMEOUT, self.host_sample()).await;
        let sample = sample.ok()?.ok()?;
        let up = sample.at.div_euclid(1_000_000) - sample.host.booted_at?;
        Some(now() - up)
    }

    async fn sizes(&self) -> Result<ContainerSizes> {
        match &self.target {
            Target::Local(d) => d.sizes().await,
            Target::Remote(c) => Ok(c
                .get_json_within("/v1/sizes", SIZES_TIMEOUT + Duration::from_secs(10))
                .await?
                .unwrap_or_default()),
        }
    }

    /// One container's logs in a time range, filtered on the machine.
    pub async fn logs_range(&self, q: &RangeQuery) -> Result<LogRange> {
        match &self.target {
            Target::Local(d) => d.logs_range(q, RANGE_BUDGET).await,
            Target::Remote(c) => c
                .get_json_within(
                    &format!("/v1/logs/range?{}", q.encode()),
                    RANGE_BUDGET + Duration::from_secs(10),
                )
                .await?
                .context("this agent is too old to read a range of logs; update its image"),
        }
    }

    /// Usage over the next second, for when nobody has the UI open.
    pub async fn usage_now(&self) -> Result<MachineStats> {
        let first = self.sample().await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let second = self.sample().await?;
        Ok(usage::compute(Some(&first), &second))
    }

    /// A never-ending (until all containers are removed or the viewer leaves)
    /// stream of log events. Remote streams reconnect after network trouble
    /// and resume from the last line received.
    pub fn logs(self: Arc<Self>, ids: Vec<String>, tail: u32, since: Option<i64>) -> EventStream {
        if let Target::Local(d) = &self.target {
            return d.follow_many(ids, Some(tail), since);
        }
        Box::pin(async_stream::stream! {
            let Target::Remote(client) = &self.target else { return };
            // `since` is inclusive, as for local machines; the agent is asked
            // for what comes after the last line seen.
            let mut last_t: Option<i64> = since.map(|t| t - 1);
            let started = crate::docker::now_micros();
            let mut first = true;
            let list = ids.join(",");
            loop {
                let path = match last_t {
                    Some(t) => format!("/v1/logs?containers={list}&since={}", t + 1),
                    None if first => format!("/v1/logs?containers={list}&tail={tail}"),
                    None => format!("/v1/logs?containers={list}&since={started}"),
                };
                match client.get(&path).await {
                    Ok(res) if res.status().is_success() => {
                        if !first {
                            yield LogEvent::state("*", "connected", None);
                        }
                        let mut lines = std::pin::pin!(http::lines(res.into_body()));
                        loop {
                            match tokio::time::timeout(HEARTBEAT * 3, lines.next()).await {
                                Ok(Some(Ok(line))) => {
                                    let Ok(ev) = serde_json::from_slice::<LogEvent>(&line) else { continue };
                                    if matches!(&ev, LogEvent::State { state, .. } if state == "ping") {
                                        continue;
                                    }
                                    if let Some(t) = ev.time() {
                                        last_t = Some(t);
                                    }
                                    yield ev;
                                }
                                Ok(Some(Err(e))) => {
                                    tracing::debug!("stream from {} broke: {e:#}", client.id);
                                    yield LogEvent::state("*", "disconnected", Some("connection to the agent was lost".into()));
                                    break;
                                }
                                // The agent ended the stream: every container is gone.
                                Ok(None) => return,
                                Err(_) => {
                                    yield LogEvent::state("*", "disconnected", Some("agent stopped responding".into()));
                                    break;
                                }
                            }
                        }
                    }
                    Ok(res) => {
                        let status = res.status();
                        let text = http::read_ok(res).await.err().map(|e| format!("{e:#}")).unwrap_or_default();
                        yield LogEvent::state("*", "error", Some(text));
                        if status.is_client_error() {
                            return;
                        }
                    }
                    Err(e) => {
                        yield LogEvent::state("*", "unreachable", Some(format!("{e:#}")));
                    }
                }
                first = false;
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        })
    }
}

/// Whether a container went down since the last poll, which a reboot of the
/// machine would explain.
fn any_went_down(before: &[ContainerInfo], after: &[ContainerInfo]) -> bool {
    before.iter().filter(|b| b.state == "running").any(|b| {
        after.iter().any(|a| {
            a.id == b.id
                && (a.state != "running"
                    || matches!((uptime_secs(&b.status), uptime_secs(&a.status)), (Some(b), Some(a)) if a < b))
        })
    })
}

/// The outcome of one poll of a machine, for the notifications.
pub struct Observation {
    pub machine: Arc<Machine>,
    pub online: bool,
    pub error: Option<String>,
    /// Empty while offline.
    pub containers: Vec<ContainerInfo>,
    /// What its collector says; `None` while offline.
    pub host: Option<HostObservation>,
    /// Turned on or off from here, so it is expected to be away.
    pub expected_away: bool,
    /// When it booted, by this server's clock. Only asked for when a
    /// container went down since the last poll.
    pub booted_at: Option<i64>,
}

/// An attempt to read a machine's host state.
#[derive(Debug, Clone, PartialEq)]
pub enum HostReading {
    Report(HostReport),
    /// From before `/v1/host`.
    OldAgent,
    /// Too slow, or not an answer.
    Failed,
}

#[derive(Debug, Clone)]
pub struct HostObservation {
    pub reading: HostReading,
    /// The beat moved since the poll before.
    pub moving: bool,
    /// How long it hasn't, while the machine was online.
    pub still: Duration,
    /// When reading began and ended. The UI can start a poll beside the
    /// usual one, so an answer can be older than one already handled.
    pub started: Instant,
    pub finished: Instant,
}

/// The last host state read, for the UI and for following the beat.
#[derive(Clone)]
pub struct HostSnapshot {
    pub reading: HostReading,
    pub read_at: i64,
    pub still: Duration,
    beat: Option<(String, u64)>,
    /// When the beat last moved, or was first looked for.
    good: Instant,
}

#[derive(Default)]
pub struct Registry {
    machines: RwLock<Vec<Arc<Machine>>>,
    status: RwLock<HashMap<String, Status>>,
    /// The last usage sample of each machine, to compute rates from.
    samples: Mutex<HashMap<String, StatsSample>>,
    /// When each machine's container sizes were last asked for.
    sizes_asked: Mutex<HashMap<String, Instant>>,
    last_viewed: Mutex<Option<Instant>>,
    /// Not in [`Status`], which the MCP tools read.
    hosts: Mutex<HashMap<String, HostSnapshot>>,
    /// The log id and sequence number handled so far, per machine.
    host_positions: Mutex<HashMap<String, (String, u64)>>,
    /// The machines with power control.
    power: Mutex<HashMap<String, PowerView>>,
    /// Since when each machine has been away, without a break while this
    /// process watched it. One that refuses connections isn't.
    away: Mutex<HashMap<String, Instant>>,
    pub wake: Notify,
    /// Counts finished polls, for the UI's live machine list.
    updates: tokio::sync::watch::Sender<u64>,
    observer: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<Observation>>,
}

impl Registry {
    pub async fn set_machines(&self, machines: Vec<Machine>) {
        let machines: Vec<Arc<Machine>> = machines.into_iter().map(Arc::new).collect();
        let ids: Vec<String> = machines.iter().map(|m| m.id.clone()).collect();
        let before = std::mem::replace(&mut *self.machines.write().await, machines.clone());
        // At another address, it starts over.
        self.away.lock().unwrap().retain(|id, _| {
            let at = |all: &[Arc<Machine>]| {
                let m = all.iter().find(|m| m.id == *id)?;
                m.address()
            };
            at(&machines).is_some_and(|a| at(&before) == Some(a))
        });
        self.status.write().await.retain(|id, _| ids.contains(id));
        self.samples
            .lock()
            .unwrap()
            .retain(|id, _| ids.contains(id));
        self.sizes_asked
            .lock()
            .unwrap()
            .retain(|id, _| ids.contains(id));
        self.hosts.lock().unwrap().retain(|id, _| ids.contains(id));
        self.host_positions
            .lock()
            .unwrap()
            .retain(|id, _| ids.contains(id));
        self.updates.send_modify(|n| *n += 1);
        self.wake.notify_one();
    }

    /// Where to read a machine's events from, once those before are handled.
    pub fn set_host_position(&self, id: &str, position: Option<(String, u64)>) {
        let mut all = self.host_positions.lock().unwrap();
        match position {
            Some(p) => all.insert(id.to_string(), p),
            None => all.remove(id),
        };
    }

    /// Sets which machines have power control. A phase known here is newer
    /// than the stored one that comes with it.
    pub fn set_power(&self, list: Vec<(String, PowerView)>) {
        let mut all = self.power.lock().unwrap();
        *all = list
            .into_iter()
            .map(|(id, mut view)| {
                if let Some(old) = all.get(&id) {
                    (view.phase, view.since) = (old.phase, old.since);
                }
                (id, view)
            })
            .collect();
    }

    pub fn power(&self, id: &str) -> Option<PowerView> {
        self.power.lock().unwrap().get(id).cloned()
    }

    pub fn phase(&self, id: &str) -> Option<(Phase, i64)> {
        self.power(id).and_then(|v| v.phase.zip(v.since))
    }

    pub fn phases(&self) -> Vec<(String, Option<(Phase, i64)>)> {
        let all = self.power.lock().unwrap();
        all.iter()
            .map(|(id, v)| (id.clone(), v.phase.zip(v.since)))
            .collect()
    }

    /// How long a machine has been away without a break.
    pub fn away_for(&self, id: &str) -> Option<Duration> {
        let since = self.away.lock().unwrap().get(id).copied();
        since.map(|t| t.elapsed())
    }

    /// As if it had been away for so long.
    #[cfg(test)]
    pub fn set_away(&self, id: &str, time: Duration) {
        let since = Instant::now().checked_sub(time).unwrap();
        self.away.lock().unwrap().insert(id.into(), since);
    }

    /// As if the beat of its collector had stood still for so long.
    #[cfg(test)]
    pub fn set_still(&self, id: &str, time: Duration) {
        let mut all = self.hosts.lock().unwrap();
        let host = all.get_mut(id).expect("no host state");
        host.still = time;
        host.good = Instant::now().checked_sub(time).unwrap();
    }

    /// For an action: shows it at once and polls soon.
    pub fn set_phase(&self, id: &str, phase: Option<(Phase, i64)>) {
        if let Some(v) = self.power.lock().unwrap().get_mut(id) {
            (v.phase, v.since) = phase.unzip();
        }
        self.updates.send_modify(|n| *n += 1);
        self.wake.notify_one();
    }

    /// Moves the phase on after a poll; true while one is left.
    fn phase_polled(&self, id: &str, seen: Presence) -> bool {
        let mut all = self.power.lock().unwrap();
        let Some(v) = all.get_mut(id) else {
            return false;
        };
        let next = v
            .phase
            .zip(v.since)
            .and_then(|(p, since)| p.after_poll(since, seen, now()));
        (v.phase, v.since) = next.unzip();
        next.is_some()
    }

    pub fn host(&self, id: &str) -> Option<HostSnapshot> {
        self.hosts.lock().unwrap().get(id).cloned()
    }

    async fn poll_host(&self, m: &Machine) -> HostObservation {
        let after = self.host_positions.lock().unwrap().get(&m.id).cloned();
        let started = Instant::now();
        let reading = m.host(after).await;
        let finished = Instant::now();
        let beat = match &reading {
            HostReading::Report(HostReport::Ok(d)) => d.beat.map(|b| (d.log.clone(), b)),
            _ => None,
        };
        let mut hosts = self.hosts.lock().unwrap();
        let before = hosts.get(&m.id);
        let (last, good) = before.map_or((None, finished), |s| (s.beat.clone(), s.good));
        // The first look only says where it stands.
        let moving = beat.is_some() && last.is_some() && beat != last;
        let good = if moving { finished } else { good };
        let still = finished.saturating_duration_since(good);
        hosts.insert(
            m.id.clone(),
            HostSnapshot {
                reading: reading.clone(),
                read_at: now(),
                still,
                beat: beat.or(last),
                good,
            },
        );
        HostObservation {
            reading,
            moving,
            still,
            started,
            finished,
        }
    }

    /// Every poll's outcome is sent here from now on.
    pub fn observe(&self, tx: tokio::sync::mpsc::UnboundedSender<Observation>) {
        let _ = self.observer.set(tx);
    }

    /// Changes after every poll of all machines, and when the list changes.
    pub fn updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.updates.subscribe()
    }

    pub async fn machines(&self) -> Vec<Arc<Machine>> {
        self.machines.read().await.clone()
    }

    pub async fn get(&self, id: &str) -> Option<Arc<Machine>> {
        self.machines
            .read()
            .await
            .iter()
            .find(|m| m.id == id)
            .cloned()
    }

    pub async fn status(&self, id: &str) -> Status {
        self.status
            .read()
            .await
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    pub async fn views(&self) -> Vec<MachineView> {
        let machines = self.machines.read().await.clone();
        let status = self.status.read().await;
        let mut out: Vec<MachineView> = machines
            .iter()
            .map(|m| MachineView {
                id: m.id.clone(),
                name: m.name.clone(),
                kind: match m.target {
                    Target::Local(_) => "local",
                    Target::Remote(_) => "agent",
                },
                address: m.address(),
                power: self.power(&m.id),
                status: status.get(&m.id).cloned().unwrap_or_default(),
            })
            .collect();
        out.sort_by_key(|m| (m.kind != "local", m.name.to_lowercase()));
        out
    }

    /// Someone has the UI open: collect usage for a while.
    pub fn viewed(&self) {
        let was_viewed = self.is_viewed();
        *self.last_viewed.lock().unwrap() = Some(Instant::now());
        if !was_viewed {
            self.wake.notify_one();
        }
    }

    fn is_viewed(&self) -> bool {
        self.last_viewed
            .lock()
            .unwrap()
            .is_some_and(|t| t.elapsed() < VIEW_TIMEOUT)
    }

    /// Usage since the previous sample, or `None` when nobody is looking.
    async fn poll_stats(&self, m: &Machine) -> Option<Result<MachineStats>> {
        if !self.is_viewed() {
            self.samples.lock().unwrap().remove(&m.id);
            return None;
        }
        let sample = match m.sample().await {
            Ok(s) => s,
            Err(e) => return Some(Err(e)),
        };
        let mut samples = self.samples.lock().unwrap();
        let stats = usage::compute(samples.get(&m.id), &sample);
        samples.insert(m.id.clone(), sample);
        Some(Ok(stats))
    }

    /// Asks for the containers' disk usage in the background: it can take much
    /// longer than a poll.
    fn refresh_sizes(self: &Arc<Self>, m: &Arc<Machine>) {
        {
            let mut asked = self.sizes_asked.lock().unwrap();
            if asked
                .get(&m.id)
                .is_some_and(|t| t.elapsed() < SIZES_INTERVAL)
            {
                return;
            }
            asked.insert(m.id.clone(), Instant::now());
        }
        let (this, m) = (self.clone(), m.clone());
        tokio::spawn(async move {
            match m.sizes().await {
                Ok(sizes) => {
                    if let Some(entry) = this.status.write().await.get_mut(&m.id) {
                        entry.sizes = sizes;
                    }
                }
                Err(e) => tracing::debug!("container sizes of {}: {e:#}", m.id),
            }
        });
    }

    async fn poll_one(self: &Arc<Self>, m: Arc<Machine>) {
        let basics = async {
            let start = Instant::now();
            let r = async { Ok::<_, anyhow::Error>((m.info().await?, m.containers().await?)) };
            (r.await, start.elapsed())
        };
        let ((result, elapsed), stats, host) =
            tokio::join!(basics, self.poll_stats(&m), self.poll_host(&m));
        if result.is_err() {
            // The wait starts over when it is back.
            self.hosts.lock().unwrap().remove(&m.id);
        }
        if result.is_ok() && stats.is_some() {
            self.refresh_sizes(&m);
        }
        let seen = match &result {
            Ok(_) => Presence::Online,
            Err(e) if e.is::<Silent>() => Presence::Away,
            Err(_) => Presence::AgentAway,
        };
        {
            let mut away = self.away.lock().unwrap();
            if seen == Presence::Away {
                away.entry(m.id.clone()).or_insert_with(Instant::now);
            } else {
                away.remove(&m.id);
            }
        }
        let went_down = match &result {
            Ok((_, containers)) => {
                let status = self.status.read().await;
                status
                    .get(&m.id)
                    .is_some_and(|s| any_went_down(&s.containers, containers))
            }
            Err(_) => false,
        };
        let booted_at = if went_down { m.booted_at().await } else { None };
        let mut status = self.status.write().await;
        let entry = status.entry(m.id.clone()).or_default();
        (entry.stats, entry.stats_error) = match stats {
            Some(Ok(s)) if result.is_ok() => (Some(s), None),
            Some(Err(e)) if result.is_ok() => (None, Some(format!("{e:#}"))),
            _ => (None, None),
        };
        entry.checked_at = Some(now());
        match result {
            Ok((info, containers)) => {
                if !entry.online {
                    tracing::info!("{} ({}) is online", m.name, m.id);
                }
                entry.online = true;
                entry.last_seen = Some(now());
                entry.error = None;
                entry.latency_ms = Some(elapsed.as_millis() as u64);
                entry.info = Some(info);
                entry.containers = containers;
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if self.phase(&m.id).is_some() {
                    if entry.online {
                        tracing::info!("{} ({}) went offline, as asked", m.name, m.id);
                    }
                } else if entry.online || entry.error.as_deref() != Some(&msg) {
                    tracing::warn!("{} ({}) is unreachable: {msg}", m.name, m.id);
                }
                entry.online = false;
                entry.error = Some(msg);
                entry.latency_ms = None;
            }
        }
        let expected_away = self.phase_polled(&m.id, seen);
        if let Some(tx) = self.observer.get() {
            let _ = tx.send(Observation {
                machine: m.clone(),
                online: entry.online,
                error: entry.error.clone(),
                containers: if entry.online {
                    entry.containers.clone()
                } else {
                    Vec::new()
                },
                host: entry.online.then_some(host),
                expected_away,
                booted_at,
            });
        }
    }

    pub async fn poll_all(self: &Arc<Self>) {
        let machines = self.machines.read().await.clone();
        futures_util::future::join_all(machines.into_iter().map(|m| self.poll_one(m))).await;
        self.updates.send_modify(|n| *n += 1);
    }

    pub async fn run_poller(self: Arc<Self>, interval: Duration) {
        let mut was_viewed = false;
        loop {
            let viewed = self.is_viewed();
            self.poll_all().await;
            let pause = match (viewed, was_viewed) {
                (false, _) => interval,
                (true, false) => FIRST_INTERVAL,
                (true, true) => interval.min(VIEWED_INTERVAL),
            };
            was_viewed = viewed;
            tokio::select! {
                _ = tokio::time::sleep(pause) => {},
                _ = self.wake.notified() => {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(id: &str, state: &str, status: &str) -> ContainerInfo {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "image": "img", "state": state, "status": status, "created": 0,
        }))
        .unwrap()
    }

    #[test]
    fn containers_that_went_down() {
        let one = |state, status| vec![container("a", state, status)];
        let up = one("running", "Up 2 hours");
        assert!(!any_went_down(&[], &up), "the first poll");
        assert!(!any_went_down(&up, &up));
        assert!(!any_went_down(&up, &one("running", "Up 3 hours")));
        assert!(any_went_down(&up, &one("running", "Up 5 seconds")));
        assert!(any_went_down(
            &up,
            &one("exited", "Exited (255) 1 minute ago")
        ));
        assert!(!any_went_down(&up, &[]), "removed");
        assert!(!any_went_down(
            &up,
            &[container("b", "running", "Up 1 second")]
        ));
        let down = one("exited", "Exited (0) 2 hours ago");
        assert!(!any_went_down(&down, &down));
    }

    #[tokio::test]
    async fn boot_time_of_the_local_machine() {
        let docker = Docker::new("unix:///nonexistent/docker.sock");
        let m = Machine::local("here".into(), docker, None);
        let own = crate::host::booted_at().unwrap();
        assert!((m.booted_at().await.unwrap() - own).abs() <= 2);
    }
}
