//! Turns what the poller sees, and the logs of the containers that log rules
//! cover, into notifications.
//!
//! - **Machines** come from every poll (`Registry::observe`), viewed or not:
//!   a machine rule fires once it has been unreachable for its wait, and
//!   says so again (if asked) when it is back.
//! - **Containers** are compared with the previous poll, by name, so a
//!   compose-recreated container is the same one. A new id means it was
//!   recreated, which a container rule doesn't mention. Each rule tells
//!   about a container once, until it has run (healthily) for
//!   [`STABLE_SECS`] again. Stopping and starting with a machine that is
//!   turned off and on from here is no news.
//! - **Reboots**: a machine that booted since the last poll took its
//!   containers down with it, which each container rule tells once for all
//!   of them. One that fails after the boot, or isn't back
//!   [`BOOT_SECS`] later, is told on its own.
//! - **Updates**: a container recreated with another image, compared with
//!   what [`Images`] stored, so also one made while this server was down.
//! - **Log lines** are followed only for running containers that an enabled
//!   log rule covers, and only while notifications are on: one stream per
//!   machine, restarted from the last line seen when that set or the rules
//!   change. After a notification, further matches of a rule in the same
//!   container are counted during its quiet time and sent as one.
//! - **Upgrades**: replacing a container makes its neighbours log errors (a
//!   proxy that can't reach it). A rule that is quiet during upgrades holds
//!   each match for [`HOLD_SECS`], and leaves it out if another container on
//!   the machine was replaced around the time of the line. What the replaced
//!   container itself logs always counts.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::images::Images;
use super::rules::{self, Kind, Rule};
use super::{Current, Message, shorten};
use crate::control::App;
use crate::control::db::now;
use crate::control::machines::{Machine, Observation};
use crate::docker::now_micros;
use crate::model::{ContainerInfo, LogEvent, StreamKind};

/// How long a container must run (and not be unhealthy) to count as well
/// again, so a restart loop doesn't say "running again" between crashes.
const STABLE_SECS: u64 = 60;
const MAX_LINE: usize = 2000;
/// How long containers have to start after their machine rebooted.
const BOOT_SECS: i64 = 120;

/// How long a match waits for the polls to show an upgrade.
const HOLD_SECS: i64 = 90;
/// ... of which one must have reached the machine this long after the match,
const HOLD_POLL_SECS: i64 = 60;
/// unless it has waited this long.
const HOLD_MAX_SECS: i64 = 300;
/// Matches this close together are held as one, which bounds what a busy
/// log can keep in memory.
const HOLD_STEP: i64 = 5;
/// An upgrade explains lines from this long before the new container was
/// created (`compose down` first) to this long after: compose creates it, then
/// stops the old one, then starts it. Both times are the machine's own.
const UPGRADE_BEFORE_SECS: i64 = 30;
const UPGRADE_AFTER_SECS: i64 = 90;
/// How long a container that is gone, or an upgrade, is remembered.
const REMEMBER_SECS: i64 = 600;

/// What a container looked like at one poll.
#[derive(Debug, Clone)]
struct Snap {
    id: String,
    state: String,
    unhealthy: bool,
    exit: Option<i32>,
    uptime: Option<u64>,
}

impl Snap {
    fn of(c: &ContainerInfo) -> Snap {
        Snap {
            id: c.id.clone(),
            state: c.state.clone(),
            unhealthy: rules::is_unhealthy(&c.status),
            exit: rules::exit_code(&c.status),
            uptime: rules::uptime_secs(&c.status),
        }
    }

    fn well(&self) -> bool {
        self.state == "running" && !self.unhealthy && self.uptime.unwrap_or(0) >= STABLE_SECS
    }

    /// Was running when its machine rebooted, and hasn't been seen up since:
    /// without an uptime, a shorter one is no restart.
    fn before_boot(&self) -> bool {
        self.state == "running" && self.uptime.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
enum ContainerEvent {
    Stopped(Option<i32>),
    Restarting(Option<i32>),
    Unhealthy,
}

/// What a container rule says about a change between two polls.
fn container_event(kind: &Kind, prev: &Snap, now: &Snap) -> Option<ContainerEvent> {
    let Kind::Container {
        stopped,
        only_failures,
        unhealthy,
        restarting,
        ..
    } = kind
    else {
        return None;
    };
    if prev.id != now.id {
        return None;
    }
    let was_up = prev.state == "running";
    if *stopped
        && was_up
        && matches!(now.state.as_str(), "exited" | "dead")
        && (!only_failures || rules::is_failure(now.exit))
    {
        return Some(ContainerEvent::Stopped(now.exit));
    }
    if *restarting {
        let entered = now.state == "restarting" && prev.state != "restarting";
        // Up for less time than before: it restarted between two polls.
        let quick = was_up
            && now.state == "running"
            && matches!((prev.uptime, now.uptime), (Some(a), Some(b)) if b < a);
        if entered || quick {
            return Some(ContainerEvent::Restarting(now.exit));
        }
    }
    if *unhealthy && now.unhealthy && !prev.unhealthy {
        return Some(ContainerEvent::Unhealthy);
    }
    None
}

/// Whether a container rule would have told about a container that went down
/// with its machine.
fn tells_of_reboot(
    rule: &Rule,
    before: &HashMap<String, Snap>,
    containers: &[ContainerInfo],
) -> bool {
    containers
        .iter()
        .filter(|c| rule.covers_container(&c.name))
        .any(|c| {
            before.get(&c.name).is_some_and(|p| {
                matches!(
                    container_event(&rule.spec.kind, p, &Snap::of(c)),
                    Some(ContainerEvent::Stopped(_) | ContainerEvent::Restarting(_))
                )
            })
        })
}

struct MachineState {
    machine: Arc<Machine>,
    online: bool,
    offline_since: Option<i64>,
    error: Option<String>,
    /// It went away, or came up, because of a power action from here.
    power_cycled: bool,
    /// Machine rules that said it is offline.
    alerted: HashSet<i64>,
    /// By name; empty until the first poll that reached it.
    containers: HashMap<String, Snap>,
    /// As the last poll that reached it listed them.
    listed: Vec<ContainerInfo>,
    /// When a poll last reached it.
    seen: i64,
    /// When it was noticed that it had rebooted.
    rebooted: i64,
    /// The id behind each name and when it was last listed. Kept a while
    /// after it is gone, for a poll between the old container and the new.
    ids: HashMap<String, (String, i64)>,
    upgrades: Vec<Upgrade>,
}

/// A container that was replaced by a new one of the same name.
struct Upgrade {
    name: String,
    /// When the new one was created, by the machine's clock.
    created: i64,
    noticed: i64,
}

impl MachineState {
    fn note_upgrades(&mut self, containers: &[ContainerInfo], now: i64) {
        self.seen = now;
        for c in containers {
            let was = self.ids.insert(c.name.clone(), (c.id.clone(), now));
            if was.is_some_and(|(id, _)| id != c.id) {
                self.upgrades.push(Upgrade {
                    name: c.name.clone(),
                    created: c.created,
                    noticed: now,
                });
            }
        }
        self.ids.retain(|_, (_, at)| now - *at < REMEMBER_SECS);
        self.upgrades.retain(|u| now - u.noticed < REMEMBER_SECS);
    }

    /// The upgrade of another container that explains a line `container`
    /// logged at `t`, unless it was itself being upgraded.
    fn upgrade_behind(&self, container: &str, t: i64) -> Option<&str> {
        let near = || {
            self.upgrades.iter().filter(move |u| {
                (u.created - UPGRADE_BEFORE_SECS..=u.created + UPGRADE_AFTER_SECS).contains(&t)
            })
        };
        if near().any(|u| u.name == container) {
            return None;
        }
        near().next().map(|u| u.name.as_str())
    }
}

/// (rule, machine, container)
type AlertKey = (i64, String, String);

/// Matches that wait to see whether an upgrade explains them.
struct Held {
    /// When the first arrived here, and when it was logged (by the machine's
    /// clock).
    at: i64,
    t: i64,
    count: u64,
    first: String,
    /// The last, if there is more than one.
    last: Option<String>,
}

/// A log line that matched a rule.
#[derive(Debug)]
pub struct Hit {
    rule_id: i64,
    machine: String,
    container: String,
    stream: StreamKind,
    /// When it was logged, in microseconds.
    t: i64,
    line: String,
}

struct Throttle {
    until: i64,
    /// Matches since the last notification.
    pending: u64,
    last: Option<String>,
}

struct Watcher {
    machine: Arc<Machine>,
    ids: Vec<String>,
    version: u64,
    task: JoinHandle<()>,
    /// The last line's time (or just before the start, before any), to
    /// resume after.
    last_t: Arc<AtomicI64>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct Engine {
    app: App,
    hits: mpsc::UnboundedSender<Hit>,
    machines: HashMap<String, MachineState>,
    /// (rule, machine, container) told about and not well again since.
    container_alerts: HashSet<AlertKey>,
    throttles: HashMap<AlertKey, Throttle>,
    held: HashMap<AlertKey, Vec<Held>>,
    watchers: HashMap<String, Watcher>,
    images: Images,
    /// When the last host state that was handled had been read.
    host_read: HashMap<String, std::time::Instant>,
}

pub fn spawn(app: App) {
    let (obs_tx, obs_rx) = mpsc::unbounded_channel();
    app.registry.observe(obs_tx);
    let (engine, hits_rx) = Engine::new(app);
    tokio::spawn(engine.run(obs_rx, hits_rx));
}

impl Engine {
    fn new(app: App) -> (Engine, mpsc::UnboundedReceiver<Hit>) {
        let (hits, hits_rx) = mpsc::unbounded_channel();
        let engine = Engine {
            images: Images::load(&app.db, now()),
            app,
            hits,
            machines: HashMap::new(),
            container_alerts: HashSet::new(),
            throttles: HashMap::new(),
            held: HashMap::new(),
            watchers: HashMap::new(),
            host_read: HashMap::new(),
        };
        match engine.app.db.host_positions() {
            Ok(all) => {
                for (id, log, seq) in all {
                    engine.app.registry.set_host_position(&id, Some((log, seq)));
                }
            }
            Err(e) => tracing::warn!("couldn't read the host positions: {e:#}"),
        }
        (engine, hits_rx)
    }

    async fn run(
        mut self,
        mut obs: mpsc::UnboundedReceiver<Observation>,
        mut hits: mpsc::UnboundedReceiver<Hit>,
    ) {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        let mut ticks = 0u32;
        let app = self.app.clone();
        loop {
            tokio::select! {
                Some(o) = obs.recv() => self.observed(o),
                Some(h) = hits.recv() => self.hit(h),
                _ = app.notify.changed.notified() => self.rules_changed(),
                _ = tick.tick() => {
                    self.flush();
                    ticks += 1;
                    if ticks.is_multiple_of(12) {
                        self.prune().await;
                    }
                }
            }
        }
    }

    fn observed(&mut self, o: Observation) {
        let app = self.app.clone();
        let origin = app.rp.origin.as_str();
        let cur = app.notify.current();
        let now = now();
        let id = o.machine.id.clone();
        self.host(&cur, &o);
        let st = self
            .machines
            .entry(id.clone())
            .or_insert_with(|| MachineState {
                machine: o.machine.clone(),
                online: o.online,
                offline_since: None,
                error: None,
                power_cycled: false,
                alerted: HashSet::new(),
                containers: HashMap::new(),
                listed: Vec::new(),
                seen: 0,
                rebooted: 0,
                ids: HashMap::new(),
                upgrades: Vec::new(),
            });
        st.machine = o.machine.clone();
        st.online = o.online;
        let name = o.machine.name.clone();
        let mut out = Vec::new();

        let rebooted = o.online && st.seen > 0 && o.booted_at.is_some_and(|t| t > st.seen);
        if o.online {
            let told_offline = !st.alerted.is_empty();
            if let Some(since) = st.offline_since.take() {
                for rule_id in std::mem::take(&mut st.alerted) {
                    let Some(rule) = cur.rule(rule_id) else {
                        continue;
                    };
                    if let Kind::MachineOffline { recovery: true, .. } = rule.spec.kind
                        && rule.spec.enabled
                    {
                        out.push(Message {
                            rule_id: Some(rule.id),
                            title: format!("{name} is back online"),
                            body: format!(
                                "Driftwatch can reach it again, after {}.{}",
                                duration(now - since),
                                if rebooted { " It was restarted." } else { "" }
                            ),
                            priority: rule.spec.priority.min(2),
                            tags: vec!["driftwatch".into(), "machine-online".into()],
                            url: None,
                            data: json!({ "kind": "machine_online", "machine": id, "rule": rule.spec.name }),
                        });
                    }
                }
            }
            st.error = None;
            if std::mem::take(&mut st.power_cycled) {
                // Its containers went down with it. One that fails now still
                // counts.
                for c in st.containers.values_mut() {
                    c.state = "off".into();
                }
            } else if rebooted {
                // "Offline" and "back online" said it already.
                if !told_offline && !o.expected_away {
                    out.extend(
                        cur.rules
                            .iter()
                            .filter(|r| r.spec.enabled && r.covers_machine(&id))
                            .filter(|r| tells_of_reboot(r, &st.containers, &o.containers))
                            .map(|rule| Message {
                                rule_id: Some(rule.id),
                                title: format!("{name} was restarted"),
                                body: "Its containers went down with it. You only hear about those that don't come back or fail again.".into(),
                                priority: rule.spec.priority,
                                tags: vec!["driftwatch".into(), "machine-restarted".into()],
                                url: None,
                                data: json!({ "kind": "machine_restarted", "machine": id, "rule": rule.spec.name }),
                            }),
                    );
                }
                st.rebooted = now;
                for c in st.containers.values_mut() {
                    c.uptime = None;
                }
            }
        } else {
            st.power_cycled |= o.expected_away;
            // Turned off (or on) from here: nothing to tell, and the wait only
            // starts once it should be back. What was told before stays, for
            // "back online".
            if o.expected_away && st.alerted.is_empty() {
                st.offline_since = None;
            }
            let since = match st.offline_since {
                None if o.expected_away => now,
                _ => *st.offline_since.get_or_insert(now),
            };
            st.error.clone_from(&o.error);
            for rule in cur
                .rules
                .iter()
                .filter(|r| r.spec.enabled && r.covers_machine(&id) && !o.expected_away)
            {
                let Kind::MachineOffline { after_secs, .. } = rule.spec.kind else {
                    continue;
                };
                if st.alerted.contains(&rule.id) || now - since < i64::from(after_secs) {
                    continue;
                }
                let why = o
                    .error
                    .as_deref()
                    .map(|e| format!(": {}", shorten(e, 400)))
                    .unwrap_or_default();
                let m = Message {
                    rule_id: Some(rule.id),
                    title: format!("{name} is offline"),
                    body: format!("Driftwatch can't reach it{why}"),
                    priority: rule.spec.priority,
                    tags: vec!["driftwatch".into(), "machine-offline".into()],
                    url: link(origin, &cur, &id, None),
                    data: json!({ "kind": "machine_offline", "machine": id, "rule": rule.spec.name }),
                };
                if app.notify.queue(&app.db, m) {
                    st.alerted.insert(rule.id);
                }
            }
        }

        if o.online {
            st.note_upgrades(&o.containers, now);
            let (updates, changes) = self.images.observe(&id, &o.containers, now);
            for u in updates {
                for rule in cur.rules.iter().filter(|r| {
                    r.spec.enabled
                        && matches!(r.spec.kind, Kind::ContainerUpdated {})
                        && r.covers_machine(&id)
                        && r.covers_container(&u.container)
                }) {
                    let m = Message {
                        rule_id: Some(rule.id),
                        title: format!("{} was updated on {name}", u.container),
                        body: u.body.clone(),
                        priority: rule.spec.priority,
                        tags: vec!["driftwatch".into(), "container-updated".into()],
                        url: link(origin, &cur, &id, Some(&u.container)),
                        data: json!({
                            "kind": "container_updated",
                            "machine": id,
                            "container": u.container,
                            "rule": rule.spec.name,
                        }),
                    };
                    app.notify.queue(&app.db, m);
                }
            }
            // After queueing: a crash in between tells twice, not never.
            changes.store(&app.db, &id);
        }
        // While it shuts down its containers stop too. They are compared with
        // how they were before that, should it stay on after all.
        if o.online && !o.expected_away {
            let mut next = HashMap::new();
            for c in &o.containers {
                let snap = Snap::of(c);
                let prev = st.containers.get(&c.name);
                // Not started yet after a reboot: compared again later.
                if let Some(p) = prev
                    && p.before_boot()
                    && p.id == snap.id
                    && matches!(snap.state.as_str(), "exited" | "dead" | "created")
                    && now - st.rebooted < BOOT_SECS
                {
                    next.insert(c.name.clone(), p.clone());
                    continue;
                }
                for rule in cur.rules.iter().filter(|r| {
                    r.spec.enabled
                        && matches!(r.spec.kind, Kind::Container { .. })
                        && r.covers_machine(&id)
                        && r.covers_container(&c.name)
                }) {
                    let key = (rule.id, id.clone(), c.name.clone());
                    let alerted = self.container_alerts.contains(&key);
                    if alerted && snap.well() {
                        self.container_alerts.remove(&key);
                        if let Kind::Container { recovery: true, .. } = rule.spec.kind {
                            out.push(Message {
                                rule_id: Some(rule.id),
                                title: format!("{} is running again on {name}", c.name),
                                body: format!("It has been up for {}.", c.status.trim_start_matches("Up ")),
                                priority: rule.spec.priority.min(2),
                                tags: vec!["driftwatch".into(), "container-running".into()],
                                url: None,
                                data: json!({ "kind": "container_running", "machine": id, "container": c.name, "rule": rule.spec.name }),
                            });
                        }
                        continue;
                    }
                    if alerted {
                        continue;
                    }
                    let Some(ev) = prev.and_then(|p| container_event(&rule.spec.kind, p, &snap))
                    else {
                        continue;
                    };
                    let (what, body, tag) = match ev {
                        ContainerEvent::Stopped(code) => (
                            "stopped",
                            exit_words(code, "It exited"),
                            "container-stopped",
                        ),
                        ContainerEvent::Restarting(code) => (
                            "is restarting",
                            exit_words(code, "Docker restarted it after it exited"),
                            "container-restarting",
                        ),
                        ContainerEvent::Unhealthy => (
                            "is unhealthy",
                            "Its health check is failing.".to_string(),
                            "container-unhealthy",
                        ),
                    };
                    let m = Message {
                        rule_id: Some(rule.id),
                        title: format!("{} {what} on {name}", c.name),
                        body,
                        priority: rule.spec.priority,
                        tags: vec!["driftwatch".into(), tag.into()],
                        url: None,
                        data: json!({
                            "kind": tag.replace('-', "_"),
                            "machine": id,
                            "container": c.name,
                            "rule": rule.spec.name,
                        }),
                    };
                    if app.notify.queue(
                        &app.db,
                        Message {
                            url: link(origin, &cur, &id, Some(&c.name)),
                            ..m
                        },
                    ) {
                        self.container_alerts.insert(key);
                    }
                }
                next.insert(c.name.clone(), snap);
            }
            // Gone containers are forgotten, and so is what was said of them.
            self.container_alerts
                .retain(|(_, m, c)| *m != id || next.contains_key(c));
            st.containers = next;
        }
        if o.online {
            st.listed = o.containers;
        }

        for mut m in out {
            let container = m.data["container"].as_str().map(str::to_owned);
            m.url = link(origin, &cur, &id, container.as_deref());
            app.notify.queue(&app.db, m);
        }
        self.update_watcher(&cur, &id);
    }

    /// What the machine's collector says, and host alerts that are due.
    fn host(&mut self, cur: &Current, o: &Observation) {
        let id = &o.machine.id;
        // Read before one that was handled already: its news come again.
        let host = o.host.as_ref().filter(|h| {
            self.host_read
                .get(id)
                .is_none_or(|finished| h.started >= *finished)
        });
        if let Some(h) = host {
            self.host_read.insert(id.clone(), h.finished);
        }
        let seen = super::host::Seen {
            machine: id,
            name: &o.machine.name,
            url: link(&self.app.rp.origin, cur, id, None),
            host,
            now: now(),
        };
        match self
            .app
            .db
            .host_tx(|tx| super::host::process(tx, cur, &seen))
        {
            Ok(done) => {
                if let Some(p) = done.position {
                    self.app
                        .registry
                        .set_host_position(id, Some((p.log, p.seq)));
                }
                if done.queued {
                    self.app.notify.outbox.notify_one();
                }
            }
            // The position stays, so the next poll brings the same again.
            Err(e) => tracing::warn!("couldn't handle the host state of {id}: {e:#}"),
        }
    }

    fn hit(&mut self, h: Hit) {
        let cur = self.app.notify.current();
        let Some(rule) = cur.rule(h.rule_id).cloned() else {
            return;
        };
        let Kind::Log {
            quiet_during_upgrades,
            ..
        } = rule.spec.kind
        else {
            return;
        };
        if !rule.spec.enabled {
            return;
        }
        let key = (rule.id, h.machine, h.container);
        let line = format!(
            "{}{}",
            if h.stream == StreamKind::Stderr {
                "[stderr] "
            } else {
                ""
            },
            shorten(&h.line, MAX_LINE)
        );
        let held = Held {
            at: now(),
            t: h.t.div_euclid(1_000_000),
            count: 1,
            first: line,
            last: None,
        };
        if !quiet_during_upgrades {
            self.matched(&cur, key, held);
            return;
        }
        let list = self.held.entry(key).or_default();
        match list.last_mut() {
            Some(l) if (0..HOLD_STEP).contains(&(held.t - l.t)) && held.at - l.at < HOLD_STEP => {
                l.count += 1;
                l.last = Some(held.first);
            }
            _ => list.push(held),
        }
    }

    /// Lines of one container that matched and are news: sent, or counted
    /// during the quiet time.
    fn matched(&mut self, cur: &Current, key: AlertKey, m: Held) {
        let Some(rule) = cur.rule(key.0).cloned() else {
            return;
        };
        let Kind::Log {
            cooldown_secs,
            include_line,
            ..
        } = rule.spec.kind
        else {
            return;
        };
        let now = now();
        // One that is over but still has matches to tell about is `flush`'s.
        if let Some(t) = self.throttles.get_mut(&key)
            && (now < t.until || t.pending > 0)
        {
            t.pending += m.count;
            t.last = Some(m.last.unwrap_or(m.first));
            return;
        }
        let body = if include_line {
            m.first
        } else {
            "A log line matched.".into()
        };
        self.send_log(cur, &rule, &key.1, &key.2, body);
        self.throttles.insert(
            key,
            Throttle {
                until: now + i64::from(cooldown_secs),
                pending: m.count - 1,
                last: m.last,
            },
        );
    }

    /// Passes on the held matches that no upgrade explains, once the polls
    /// since would have shown one.
    fn release(&mut self, cur: &Current) {
        let now = now();
        let mut news = Vec::new();
        for (key, list) in &mut self.held {
            let st = self.machines.get(&key.1);
            let ready = |h: &Held| {
                let age = now - h.at;
                age >= HOLD_MAX_SECS
                    || age >= HOLD_SECS && st.is_none_or(|s| s.seen >= h.at + HOLD_POLL_SECS)
            };
            for h in list.extract_if(.., |h| ready(h)) {
                match st.and_then(|s| s.upgrade_behind(&key.2, h.t)) {
                    Some(other) => tracing::info!(
                        "left out {} matching line(s) of {} on {}: {other} was being upgraded",
                        h.count,
                        key.2,
                        key.1
                    ),
                    None => news.push((key.clone(), h)),
                }
            }
        }
        self.held.retain(|_, list| !list.is_empty());
        for (key, h) in news {
            self.matched(cur, key, h);
        }
    }

    fn send_log(&self, cur: &Current, rule: &Rule, machine: &str, container: &str, body: String) {
        let machine_name = self
            .machines
            .get(machine)
            .map(|s| s.machine.name.clone())
            .unwrap_or_else(|| machine.to_string());
        self.app.notify.queue(&self.app.db, Message {
            rule_id: Some(rule.id),
            title: format!("{}: {container} on {machine_name}", rule.spec.name),
            body,
            priority: rule.spec.priority,
            tags: vec!["driftwatch".into(), "log-match".into()],
            url: link(&self.app.rp.origin, cur, machine, Some(container)),
            data: json!({ "kind": "log_match", "machine": machine, "container": container, "rule": rule.spec.name }),
        });
    }

    /// Sends what the quiet times held back.
    fn flush(&mut self) {
        let cur = self.app.notify.current();
        self.release(&cur);
        let now = now();
        let due: Vec<_> = self
            .throttles
            .iter()
            .filter(|(_, t)| now >= t.until)
            .map(|(k, _)| k.clone())
            .collect();
        for key in due {
            let Some(t) = self.throttles.remove(&key) else {
                continue;
            };
            if t.pending == 0 {
                continue;
            }
            let Some(rule) = cur.rule(key.0).cloned() else {
                continue;
            };
            let Kind::Log {
                cooldown_secs,
                include_line,
                ..
            } = rule.spec.kind
            else {
                continue;
            };
            let more = if t.pending == 1 {
                "1 more line matched".to_string()
            } else {
                format!("{} more lines matched", t.pending)
            };
            let body = match (&t.last, include_line) {
                (Some(line), true) => format!("{more}. The last:\n{line}"),
                _ => format!("{more}."),
            };
            self.send_log(&cur, &rule, &key.1, &key.2, body);
            // Still busy: keep counting.
            self.throttles.insert(
                key,
                Throttle {
                    until: now + i64::from(cooldown_secs),
                    pending: 0,
                    last: None,
                },
            );
        }
    }

    fn rules_changed(&mut self) {
        let cur = self.app.notify.current();
        let ids: Vec<String> = self.machines.keys().cloned().collect();
        for id in ids {
            self.update_watcher(&cur, &id);
        }
        // Rules that are gone, or turned off, say nothing more.
        let live = |id: i64| cur.rule(id).is_some_and(|r| r.spec.enabled);
        self.container_alerts.retain(|(r, _, _)| live(*r));
        self.throttles.retain(|(r, _, _), _| live(*r));
        self.held.retain(|(r, _, _), _| live(*r));
        for st in self.machines.values_mut() {
            st.alerted.retain(|r| live(*r));
        }
        let enabled: Vec<i64> = cur
            .rules
            .iter()
            .filter(|r| r.spec.enabled)
            .map(|r| r.id)
            .collect();
        if let Err(e) = self.app.db.keep_host_alerts(&enabled) {
            tracing::warn!("couldn't tidy the host alerts: {e:#}");
        }
    }

    /// Forgets machines that were removed.
    async fn prune(&mut self) {
        let ids: HashSet<String> = self
            .app
            .registry
            .machines()
            .await
            .into_iter()
            .map(|m| m.id.clone())
            .collect();
        self.machines.retain(|id, _| ids.contains(id));
        self.watchers.retain(|id, _| ids.contains(id));
        self.host_read.retain(|id, _| ids.contains(id));
        self.images.retain(|id| ids.contains(id));
        self.container_alerts.retain(|(_, m, _)| ids.contains(m));
        self.throttles.retain(|(_, m, _), _| ids.contains(m));
        self.held.retain(|(_, m, _), _| ids.contains(m));
    }

    /// Follows the logs the log rules need on this machine, and nothing else.
    fn update_watcher(&mut self, cur: &Current, id: &str) {
        let Some(st) = self.machines.get(id) else {
            return;
        };
        let rules: Vec<Arc<Rule>> = if cur.active() {
            cur.rules
                .iter()
                .filter(|r| {
                    r.spec.enabled
                        && matches!(r.spec.kind, Kind::Log { .. })
                        && r.covers_machine(id)
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let mut targets: Vec<(String, String)> = st
            .listed
            .iter()
            .filter(|c| matches!(c.state.as_str(), "running" | "restarting"))
            .filter(|c| rules.iter().any(|r| r.covers_container(&c.name)))
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect();
        targets.sort();
        let ids: Vec<String> = targets.iter().map(|(i, _)| i.clone()).collect();

        if ids.is_empty() {
            self.watchers.remove(id);
            return;
        }
        let since = match self.watchers.get(id) {
            Some(w)
                if Arc::ptr_eq(&w.machine, &st.machine)
                    && w.ids == ids
                    && w.version == cur.version
                    && !w.task.is_finished() =>
            {
                return;
            }
            // After the last line it saw (`since` is inclusive), or where it
            // started if it saw none, so nothing is matched twice or missed.
            Some(w) => w.last_t.load(Ordering::Relaxed) + 1,
            None => now_micros(),
        };
        let last_t = Arc::new(AtomicI64::new(since - 1));
        let names: HashMap<String, String> = targets.into_iter().collect();
        let machine = st.machine.clone();
        let hits = self.hits.clone();
        let task = {
            let (machine, last_t, ids) = (machine.clone(), last_t.clone(), ids.clone());
            tokio::spawn(async move {
                let mut events = machine.clone().logs(ids, 0, Some(since));
                while let Some(ev) = events.next().await {
                    let LogEvent::Line { c, s, t, m } = ev else {
                        continue;
                    };
                    last_t.store(t, Ordering::Relaxed);
                    let Some(name) = names.get(&c) else {
                        continue;
                    };
                    for r in &rules {
                        if r.covers_container(name)
                            && r.filter.as_ref().is_some_and(|f| f.matches(s, &m))
                        {
                            let _ = hits.send(Hit {
                                rule_id: r.id,
                                machine: machine.id.clone(),
                                container: name.clone(),
                                stream: s,
                                t,
                                line: m.clone(),
                            });
                        }
                    }
                }
            })
        };
        tracing::debug!(
            "following {} container(s) on {} for notifications",
            ids.len(),
            machine.id
        );
        self.watchers.insert(
            id.to_string(),
            Watcher {
                machine,
                ids,
                version: cur.version,
                task,
                last_t,
            },
        );
    }
}

/// Where in the UI a notification is about, if the settings ask for links.
fn link(origin: &str, cur: &Current, machine: &str, container: Option<&str>) -> Option<String> {
    cur.link.then(|| match container {
        Some(c) => format!("{origin}/#/m/{machine}/c/{c}"),
        None => format!("{origin}/#/m/{machine}"),
    })
}

fn exit_words(code: Option<i32>, lead: &str) -> String {
    match code {
        Some(137) => {
            format!("{lead} with code 137: it was killed (out of memory, or docker kill).")
        }
        Some(c) => format!("{lead} with code {c}."),
        None => format!("{lead}."),
    }
}

/// "3 minutes", "2 hours".
fn duration(secs: i64) -> String {
    let s = secs.max(0);
    let (n, unit) = match s {
        0..120 => (s, "second"),
        120..7200 => (s / 60, "minute"),
        7200..172_800 => (s / 3600, "hour"),
        _ => (s / 86_400, "day"),
    };
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::db::NotifySettingsRow;
    use crate::control::notify::Notifier;
    use crate::control::notify::rules::RuleSpec;
    use crate::control::testing;
    use crate::filter::FilterSpec;

    fn info(name: &str, state: &str, status: &str) -> ContainerInfo {
        ContainerInfo {
            id: format!("{name}-id"),
            name: name.into(),
            image: "img".into(),
            state: state.into(),
            status: status.into(),
            created: 0,
            project: None,
            service: None,
            image_id: None,
            version: None,
            revision: None,
            job: None,
        }
    }

    /// An app connected to a fake Switchboard, with these rules.
    async fn connected(rules: &[RuleSpec]) -> (testing::TestApp, testing::Inbox) {
        let (url, inbox) = testing::switchboard().await;
        let t = testing::app(Some(&url)).await;
        let app = &t.app;
        app.db
            .set_notify_settings(&NotifySettingsRow {
                token: Some("sb_good_0123456789".into()),
                enabled: true,
                link: true,
            })
            .unwrap();
        for r in rules {
            let spec = r.clone().validate(&["pi".into(), "nas".into()]).unwrap();
            app.db
                .insert_notify_rule(&serde_json::to_string(&spec).unwrap(), 100)
                .unwrap();
        }
        app.notify.reload(&app.db).unwrap();
        Notifier::spawn_sender(app.clone());
        (t, inbox)
    }

    fn rule(kind: Kind, machines: Option<&[&str]>, containers: Option<&[&str]>) -> RuleSpec {
        RuleSpec {
            name: "Rule".into(),
            enabled: true,
            priority: 4,
            machines: machines.map(|m| m.iter().map(|s| s.to_string()).collect()),
            containers: containers.map(|c| c.iter().map(|s| s.to_string()).collect()),
            kind,
        }
    }

    async fn observe(e: &mut Engine, id: &str, online: bool, containers: Vec<ContainerInfo>) {
        observe_as(e, id, online, containers, false).await;
    }

    async fn observe_as(
        e: &mut Engine,
        id: &str,
        online: bool,
        containers: Vec<ContainerInfo>,
        expected_away: bool,
    ) {
        observe_booted(e, id, online, containers, expected_away, None).await;
    }

    async fn observe_booted(
        e: &mut Engine,
        id: &str,
        online: bool,
        containers: Vec<ContainerInfo>,
        expected_away: bool,
        booted_at: Option<i64>,
    ) {
        let machine = e.app.registry.get(id).await.unwrap();
        e.observed(Observation {
            machine,
            online,
            error: (!online).then(|| "connection refused".to_string()),
            containers,
            host: None,
            expected_away,
            booted_at,
        });
    }

    /// A reboot between two polls is told once, not for each container. What
    /// fails after it still counts.
    #[tokio::test]
    async fn containers_of_a_machine_that_reboots() {
        let (t, inbox) = connected(&[rule(container(true), None, None)]).await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        let up = |n: &str, status: &str| info(n, "running", status);
        let names = ["web", "db", "late", "gone"];
        let before = || names.map(|n| up(n, "Up 2 hours")).to_vec();
        observe(&mut e, "pi", true, before()).await;
        // As if that poll was a minute ago, and the boot after it.
        e.machines.get_mut("pi").unwrap().seen -= 60;
        let down = |n: &str| info(n, "exited", "Exited (255) 1 minute ago");
        let booting = || {
            vec![
                up("web", "Up 5 seconds"),
                up("db", "Up 5 seconds"),
                down("late"),
                down("gone"),
            ]
        };
        let booted = Some(now() - 20);
        observe_booted(&mut e, "pi", true, booting(), false, booted).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["title"], "Raspberry Pi was restarted");
        assert_eq!(got[0].1["data"]["kind"], "machine_restarted");
        assert_eq!(got[0].1["url"], "http://localhost:8080/#/m/pi");

        // The same boot again, and a container that took longer.
        observe_booted(&mut e, "pi", true, booting(), false, booted).await;
        let started = |web: &str| {
            vec![
                up("web", web),
                up("db", "Up About a minute"),
                up("late", "Up 5 seconds"),
                down("gone"),
            ]
        };
        observe(&mut e, "pi", true, started("Up About a minute")).await;
        assert!(inbox.quiet().await);

        // A restart after the boot is the container's own.
        observe_booted(&mut e, "pi", true, started("Up 2 seconds"), false, booted).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["title"], "web is restarting on Raspberry Pi");

        // One that never came back.
        e.machines.get_mut("pi").unwrap().rebooted -= BOOT_SECS;
        observe(&mut e, "pi", true, started("Up 5 seconds")).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["title"], "gone stopped on Raspberry Pi");
    }

    /// Away for long enough to be told, a reboot adds no message of its own.
    /// Nor does one that was asked for here.
    #[tokio::test]
    async fn reboots_that_were_told_or_asked_for() {
        let offline = Kind::MachineOffline {
            after_secs: 0,
            recovery: true,
        };
        let rules = [
            rule(offline, Some(&["pi"]), None),
            rule(container(true), None, None),
        ];
        let (t, inbox) = connected(&rules).await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        for id in ["pi", "nas"] {
            observe(&mut e, id, true, vec![info("web", "running", "Up 2 hours")]).await;
            e.machines.get_mut(id).unwrap().seen -= 60;
        }
        let back = || vec![info("web", "running", "Up 5 seconds")];
        let booted = Some(now() - 20);

        observe(&mut e, "pi", false, vec![]).await;
        assert_eq!(inbox.wait(1).await[0].1["title"], "Raspberry Pi is offline");
        observe_booted(&mut e, "pi", true, back(), false, booted).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["title"], "Raspberry Pi is back online");
        let body = got[0].1["body"].as_str().unwrap();
        assert!(body.ends_with("It was restarted."), "{body}");

        observe_as(&mut e, "nas", false, vec![], true).await;
        observe_booted(&mut e, "nas", true, back(), false, booted).await;
        assert!(inbox.quiet().await);
    }

    #[tokio::test]
    async fn machine_offline_and_back() {
        let (t, inbox) = connected(&[rule(
            Kind::MachineOffline {
                after_secs: 0,
                recovery: true,
            },
            Some(&["pi"]),
            None,
        )])
        .await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        observe(&mut e, "pi", true, vec![]).await;
        observe(&mut e, "pi", false, vec![]).await;
        // Out of the rule's scope.
        observe(&mut e, "nas", false, vec![]).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        let (token, m) = &got[0];
        assert_eq!(token, "sb_good_0123456789");
        assert_eq!(m["title"], "Raspberry Pi is offline");
        assert_eq!(m["body"], "Driftwatch can't reach it: connection refused");
        assert_eq!(m["priority"], 4);
        assert_eq!(m["url"], "http://localhost:8080/#/m/pi");
        assert_eq!(m["data"]["kind"], "machine_offline");

        observe(&mut e, "pi", false, vec![]).await;
        observe(&mut e, "pi", true, vec![]).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "told once, then back: {got:?}");
        assert_eq!(got[0].1["title"], "Raspberry Pi is back online");
        assert_eq!(got[0].1["priority"], 2);

        let log = t.app.db.notify_log(10, true).unwrap();
        assert_eq!(log.len(), 2);
        assert!(log.iter().all(|l| l.status == "sent"), "{log:?}");
    }

    /// Turned off from Driftwatch, a machine isn't reported as offline, until
    /// it fails to come back.
    #[tokio::test]
    async fn turned_off_is_not_offline() {
        let (t, inbox) = connected(&[rule(
            Kind::MachineOffline {
                after_secs: 0,
                recovery: true,
            },
            None,
            None,
        )])
        .await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        observe(&mut e, "pi", true, vec![]).await;
        observe_as(&mut e, "pi", false, vec![], true).await;
        observe_as(&mut e, "pi", false, vec![], true).await;
        observe(&mut e, "pi", true, vec![]).await;
        assert!(inbox.quiet().await);

        // Starting, but it didn't come up in time.
        observe_as(&mut e, "pi", false, vec![], true).await;
        observe(&mut e, "pi", false, vec![]).await;
        assert_eq!(inbox.wait(1).await[0].1["title"], "Raspberry Pi is offline");
        // Started from here after that: it still says when it is back, and
        // the next time it goes away counts again.
        observe_as(&mut e, "pi", false, vec![], true).await;
        observe(&mut e, "pi", true, vec![]).await;
        assert_eq!(
            inbox.wait(1).await[0].1["title"],
            "Raspberry Pi is back online"
        );
        observe(&mut e, "pi", false, vec![]).await;
        assert_eq!(inbox.wait(1).await.len(), 1);
    }

    /// Containers stop and start with a machine that is turned off and on
    /// from Driftwatch, which is no news. One that fails after that is.
    #[tokio::test]
    async fn containers_of_a_machine_turned_off_and_on() {
        let (t, inbox) = connected(&[rule(container(true), None, None)]).await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        let up = |n: &str, status: &str| info(n, "running", status);
        let before = || vec![up("web", "Up 2 hours"), up("db", "Up 2 hours")];
        let stopping = || {
            vec![
                info("web", "exited", "Exited (137) 1 second ago"),
                up("db", "Up 2 hours"),
            ]
        };
        observe(&mut e, "pi", true, before()).await;
        observe_as(&mut e, "pi", true, stopping(), true).await;
        observe_as(&mut e, "pi", false, vec![], true).await;
        // The db hasn't been started again.
        observe(
            &mut e,
            "pi",
            true,
            vec![
                up("web", "Up 5 seconds"),
                info("db", "exited", "Exited (255) 5 minutes ago"),
            ],
        )
        .await;
        observe(
            &mut e,
            "pi",
            true,
            vec![up("web", "Up 2 minutes"), up("db", "Up 2 minutes")],
        )
        .await;
        assert!(inbox.quiet().await);

        // A restart after that counts.
        let restarted = vec![up("web", "Up 3 seconds"), up("db", "Up 3 minutes")];
        observe(&mut e, "pi", true, restarted).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["title"], "web is restarting on Raspberry Pi");

        // One that can't start after the machine is turned on does too.
        observe(&mut e, "nas", true, before()).await;
        observe_as(&mut e, "nas", false, vec![], true).await;
        let looping = vec![
            info("web", "restarting", "Restarting (1) 1 second ago"),
            up("db", "Up 5 seconds"),
        ];
        observe(&mut e, "nas", true, looping).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["data"]["kind"], "container_restarting");
        assert_eq!(got[0].1["data"]["container"], "web");
    }

    /// Asked to shut down, but it stayed on: what failed meanwhile is told.
    #[tokio::test]
    async fn containers_of_a_machine_that_stays_on() {
        let (t, inbox) = connected(&[rule(container(true), None, None)]).await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        let failed = || vec![info("web", "exited", "Exited (1) 1 minute ago")];
        observe(
            &mut e,
            "pi",
            true,
            vec![info("web", "running", "Up 2 hours")],
        )
        .await;
        observe_as(&mut e, "pi", true, failed(), true).await;
        assert!(inbox.quiet().await);
        observe(&mut e, "pi", true, failed()).await;
        assert_eq!(
            inbox.wait(1).await[0].1["title"],
            "web stopped on Raspberry Pi"
        );
    }

    /// The server stops with notifications queued; the next run sends them,
    /// in order, except the ones that are too old.
    #[tokio::test]
    async fn a_restart_sends_what_was_queued() {
        let (url, inbox) = testing::switchboard().await;
        let t = testing::app(Some(&url)).await;
        let db = &t.app.db;
        db.set_notify_settings(&NotifySettingsRow {
            token: Some("sb_good_0123456789".into()),
            enabled: true,
            link: true,
        })
        .unwrap();
        t.app.notify.reload(db).unwrap();
        // No sender runs, as if it stopped before it got to these.
        for title in ["old", "first", "second"] {
            assert!(t.app.notify.queue(
                db,
                Message {
                    rule_id: Some(7),
                    title: title.into(),
                    body: "b".into(),
                    priority: 4,
                    tags: vec!["driftwatch".into()],
                    url: Some("http://localhost:8080/#/m/pi".into()),
                    data: json!({ "machine": "pi" }),
                }
            ));
        }
        db.age_notification("old", 3700);
        // As releases before notify_queue left them.
        db.forget_queued("first");

        let t2 = testing::restarted(&t, Some(&url)).await;
        Notifier::spawn_sender(t2.app.clone());
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        let m = &got[0].1;
        assert_eq!(m["title"], "second");
        assert_eq!(m["tags"], json!(["driftwatch"]));
        assert_eq!(m["url"], "http://localhost:8080/#/m/pi");
        assert_eq!(m["data"]["machine"], "pi");
        // New ones go out after it.
        assert!(t2.app.notify.queue(
            &t2.app.db,
            Message {
                rule_id: None,
                title: "new".into(),
                body: "b".into(),
                priority: 4,
                tags: vec![],
                url: None,
                data: json!({}),
            }
        ));
        assert_eq!(inbox.wait(1).await[0].1["title"], "new");
        assert!(inbox.quiet().await, "each once");

        let log: Vec<_> = t2
            .app
            .db
            .notify_log(10, true)
            .unwrap()
            .into_iter()
            .map(|l| (l.title, l.status, l.code, l.rule_id))
            .collect();
        let row = |t: &str, s: &str, c: Option<&str>, r| {
            (t.to_string(), s.to_string(), c.map(str::to_string), r)
        };
        assert_eq!(
            log,
            [
                row("new", "sent", None, None),
                row("second", "sent", None, Some(7)),
                row("first", "failed", Some("restarted"), Some(7)),
                row("old", "failed", Some("restarted"), Some(7)),
            ]
        );
        // Nothing is left for another restart.
        let t3 = testing::restarted(&t2, Some(&url)).await;
        Notifier::spawn_sender(t3.app.clone());
        assert!(inbox.quiet().await);
    }

    #[tokio::test]
    async fn offline_waits_for_its_time() {
        let (t, inbox) = connected(&[rule(
            Kind::MachineOffline {
                after_secs: 3600,
                recovery: true,
            },
            None,
            None,
        )])
        .await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        observe(&mut e, "pi", false, vec![]).await;
        observe(&mut e, "pi", true, vec![]).await;
        assert!(inbox.quiet().await, "a blip says nothing");
    }

    #[tokio::test]
    async fn containers_that_fail() {
        let (t, inbox) = connected(&[rule(
            Kind::Container {
                stopped: true,
                only_failures: true,
                unhealthy: true,
                restarting: true,
                recovery: true,
            },
            None,
            Some(&["web*"]),
        )])
        .await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        let up = |n: &str| info(n, "running", "Up 2 hours");
        observe(&mut e, "pi", true, vec![up("web"), up("web-2"), up("db")]).await;
        observe(
            &mut e,
            "pi",
            true,
            vec![
                info("web", "exited", "Exited (1) 1 second ago"),
                // A clean stop.
                info("web-2", "exited", "Exited (143) 1 second ago"),
                // Out of scope.
                info("db", "exited", "Exited (1) 1 second ago"),
            ],
        )
        .await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["title"], "web stopped on Raspberry Pi");
        assert_eq!(got[0].1["body"], "It exited with code 1.");
        assert_eq!(got[0].1["url"], "http://localhost:8080/#/m/pi/c/web");

        // Up again, but not for long enough to count.
        observe(
            &mut e,
            "pi",
            true,
            vec![info("web", "running", "Up 5 seconds")],
        )
        .await;
        observe(
            &mut e,
            "pi",
            true,
            vec![info("web", "exited", "Exited (1) 1 second ago")],
        )
        .await;
        assert!(inbox.quiet().await, "told once until it is well");

        observe(
            &mut e,
            "pi",
            true,
            vec![info("web", "running", "Up 2 minutes")],
        )
        .await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["title"], "web is running again on Raspberry Pi");
    }

    #[tokio::test]
    async fn containers_that_are_updated() {
        let (t, inbox) = connected(&[rule(
            Kind::ContainerUpdated {},
            Some(&["pi"]),
            Some(&["web"]),
        )])
        .await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        let run = |name: &str, id: &str, digest: &str| ContainerInfo {
            id: id.into(),
            image: format!("ghcr.io/x/app:latest@sha256:{digest}"),
            ..info(name, "running", "Up 1 second")
        };
        observe(
            &mut e,
            "pi",
            true,
            vec![run("web", "a", "111"), run("db", "a", "111")],
        )
        .await;
        // Recreated from the same image, then gone for a poll.
        observe(&mut e, "pi", true, vec![run("web", "b", "111")]).await;
        observe(&mut e, "pi", true, vec![]).await;
        assert!(inbox.quiet().await);

        // Another image; db is out of scope.
        let new = vec![run("web", "c", "222"), run("db", "c", "222")];
        observe(&mut e, "pi", true, new.clone()).await;
        observe(&mut e, "pi", true, new).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        let m = &got[0].1;
        assert_eq!(m["title"], "web was updated on Raspberry Pi");
        assert_eq!(m["body"], "Image: ghcr.io/x/app:latest\nDigest: 111 → 222");
        assert_eq!(m["data"]["kind"], "container_updated");
        assert_eq!(m["url"], "http://localhost:8080/#/m/pi/c/web");
        assert!(inbox.quiet().await, "once");

        // Updated while the control server was down, as its own is.
        let (url, inbox) = testing::switchboard().await;
        let t2 = testing::restarted(&t, Some(&url)).await;
        Notifier::spawn_sender(t2.app.clone());
        let (mut e, _hits) = Engine::new(t2.app.clone());
        observe(&mut e, "pi", true, vec![run("web", "d", "333")]).await;
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(
            got[0].1["body"],
            "Image: ghcr.io/x/app:latest\nDigest: 222 → 333"
        );

        // Forgotten with its agent.
        t2.app.db.delete_agent("pi").unwrap();
        assert!(t2.app.db.container_images().unwrap().is_empty());
    }

    #[tokio::test]
    async fn log_lines_and_quiet_time() {
        let (t, inbox) = connected(&[rule(
            Kind::Log {
                filter: FilterSpec {
                    pattern: "panic".into(),
                    ..Default::default()
                },
                cooldown_secs: 60,
                include_line: true,
                quiet_during_upgrades: false,
            },
            None,
            None,
        )])
        .await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        observe(
            &mut e,
            "pi",
            true,
            vec![info("web", "running", "Up 2 hours")],
        )
        .await;
        let rule_id = t.app.notify.current().rules[0].id;
        let hit = |line: &str| Hit {
            rule_id,
            machine: "pi".into(),
            container: "web".into(),
            stream: StreamKind::Stderr,
            t: now_micros(),
            line: line.into(),
        };
        e.hit(hit("thread 'main' panicked at 1"));
        e.hit(hit("thread 'main' panicked at 2"));
        e.hit(hit("thread 'main' panicked at 3"));
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["title"], "Rule: web on Raspberry Pi");
        assert_eq!(got[0].1["body"], "[stderr] thread 'main' panicked at 1");

        e.flush();
        assert!(inbox.quiet().await, "still quiet");
        for t in e.throttles.values_mut() {
            t.until = 0;
        }
        e.flush();
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(
            got[0].1["body"],
            "2 more lines matched. The last:\n[stderr] thread 'main' panicked at 3"
        );

        // A match after the quiet time, but before what it held back is sent.
        e.hit(hit("thread 'main' panicked at 4"));
        for t in e.throttles.values_mut() {
            t.until = 0;
        }
        e.hit(hit("thread 'main' panicked at 5"));
        assert!(inbox.quiet().await);
        e.flush();
        let got = inbox.wait(1).await;
        assert_eq!(
            got[0].1["body"],
            "2 more lines matched. The last:\n[stderr] thread 'main' panicked at 5"
        );
    }

    #[tokio::test]
    async fn quiet_during_upgrades() {
        let (t, inbox) = connected(&[rule(
            Kind::Log {
                filter: FilterSpec {
                    pattern: "error".into(),
                    ..Default::default()
                },
                cooldown_secs: 60,
                include_line: true,
                quiet_during_upgrades: true,
            },
            None,
            None,
        )])
        .await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        let rule_id = t.app.notify.current().rules[0].id;
        let start = now();
        let hit = |container: &str, t: i64, line: &str| Hit {
            rule_id,
            machine: "pi".into(),
            container: container.into(),
            stream: StreamKind::Stdout,
            t: t * 1_000_000,
            line: line.into(),
        };
        // As if the hold was over, and a poll had come since.
        fn waited(e: &mut Engine) {
            for h in e.held.values_mut().flatten() {
                h.at -= HOLD_SECS;
            }
            e.flush();
        }
        let up = |n: &str| info(n, "running", "Up 2 hours");
        observe(&mut e, "pi", true, vec![up("proxy"), up("app")]).await;

        // Nothing was upgraded: held, then sent, with what came along.
        e.hit(hit("proxy", start, "error 1"));
        e.hit(hit("proxy", start, "error 2"));
        e.flush();
        assert!(inbox.quiet().await, "held");
        waited(&mut e);
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["body"], "error 1");
        assert!(e.held.is_empty());
        assert_eq!(e.throttles.values().next().unwrap().pending, 1);
        e.throttles.clear();

        // The app is replaced, and a poll sees it missing in between.
        e.hit(hit("proxy", start + 1, "error: refused"));
        e.hit(hit("app", start + 1, "error: new version"));
        e.hit(hit("proxy", start + UPGRADE_AFTER_SECS + 1, "error: still"));
        observe(&mut e, "pi", true, vec![up("proxy")]).await;
        let new = ContainerInfo {
            id: "app-id-2".into(),
            created: start,
            ..info("app", "running", "Up 1 second")
        };
        observe(&mut e, "pi", true, vec![up("proxy"), new]).await;
        waited(&mut e);
        let mut got: Vec<_> = inbox
            .wait(2)
            .await
            .into_iter()
            .map(|(_, m)| m["body"].as_str().unwrap().to_string())
            .collect();
        got.sort();
        assert_eq!(got, ["error: new version", "error: still"]);
        assert!(inbox.quiet().await);

        // Without a poll since, it waits longer, but not forever.
        e.throttles.clear();
        e.hit(hit("proxy", start + 1000, "error: offline"));
        e.machines.get_mut("pi").unwrap().seen = 0;
        waited(&mut e);
        assert!(inbox.quiet().await);
        for h in e.held.values_mut().flatten() {
            h.at -= HOLD_MAX_SECS;
        }
        e.flush();
        assert_eq!(inbox.wait(1).await[0].1["body"], "error: offline");
    }

    #[tokio::test]
    async fn nothing_without_a_token() {
        let (t, inbox) = connected(&[rule(
            Kind::MachineOffline {
                after_secs: 0,
                recovery: true,
            },
            None,
            None,
        )])
        .await;
        t.app
            .db
            .set_notify_settings(&NotifySettingsRow {
                token: None,
                enabled: true,
                link: true,
            })
            .unwrap();
        t.app.notify.reload(&t.app.db).unwrap();
        let (mut e, _hits) = Engine::new(t.app.clone());
        observe(&mut e, "pi", false, vec![]).await;
        assert!(inbox.quiet().await);
        assert!(e.machines["pi"].alerted.is_empty(), "so it tells once on");
    }

    #[tokio::test]
    async fn follows_logs_only_for_log_rules() {
        let log_rule = rule(
            Kind::Log {
                filter: FilterSpec {
                    pattern: "x".into(),
                    ..Default::default()
                },
                cooldown_secs: 60,
                include_line: true,
                quiet_during_upgrades: false,
            },
            Some(&["pi"]),
            Some(&["web"]),
        );
        let (t, _inbox) = connected(&[log_rule]).await;
        let (mut e, _hits) = Engine::new(t.app.clone());
        let list = vec![
            info("web", "running", "Up 2 hours"),
            info("db", "running", "Up 2 hours"),
        ];
        observe(&mut e, "pi", true, list.clone()).await;
        observe(&mut e, "nas", true, list.clone()).await;
        assert_eq!(e.watchers.len(), 1);
        assert_eq!(e.watchers["pi"].ids, ["web-id"]);

        // Stopped: no longer followed.
        observe(
            &mut e,
            "pi",
            true,
            vec![info("web", "exited", "Exited (0) 1 second ago")],
        )
        .await;
        assert!(e.watchers.is_empty());

        // Notifications off: nothing is followed.
        observe(&mut e, "pi", true, list).await;
        assert_eq!(e.watchers.len(), 1);
        t.app
            .db
            .set_notify_settings(&NotifySettingsRow {
                token: Some("sb_good_0123456789".into()),
                enabled: false,
                link: true,
            })
            .unwrap();
        t.app.notify.reload(&t.app.db).unwrap();
        e.rules_changed();
        assert!(e.watchers.is_empty());
    }

    fn snap(id: &str, state: &str, status: &str) -> Snap {
        Snap::of(&ContainerInfo {
            id: id.into(),
            name: "x".into(),
            image: "img".into(),
            state: state.into(),
            status: status.into(),
            created: 0,
            project: None,
            service: None,
            image_id: None,
            version: None,
            revision: None,
            job: None,
        })
    }

    fn container(only_failures: bool) -> Kind {
        Kind::Container {
            stopped: true,
            only_failures,
            unhealthy: true,
            restarting: true,
            recovery: true,
        }
    }

    #[test]
    fn container_events() {
        let up = snap("a", "running", "Up 2 hours");
        let k = container(true);
        assert_eq!(
            container_event(&k, &up, &snap("a", "exited", "Exited (1) 1 second ago")),
            Some(ContainerEvent::Stopped(Some(1)))
        );
        assert_eq!(
            container_event(&k, &up, &snap("a", "exited", "Exited (143) 1 second ago")),
            None,
            "a clean stop"
        );
        assert_eq!(
            container_event(
                &container(false),
                &up,
                &snap("a", "exited", "Exited (0) 1 second ago")
            ),
            Some(ContainerEvent::Stopped(Some(0)))
        );
        assert_eq!(
            container_event(&k, &up, &snap("b", "exited", "Exited (1) 1 second ago")),
            None,
            "recreated: another id"
        );
        assert_eq!(
            container_event(
                &k,
                &up,
                &snap("a", "restarting", "Restarting (1) 1 second ago")
            ),
            Some(ContainerEvent::Restarting(Some(1)))
        );
        assert_eq!(
            container_event(&k, &up, &snap("a", "running", "Up 3 seconds")),
            Some(ContainerEvent::Restarting(None)),
            "restarted between polls"
        );
        assert_eq!(
            container_event(&k, &up, &snap("a", "running", "Up 2 hours")),
            None
        );
        assert_eq!(
            container_event(&k, &up, &snap("a", "running", "Up 2 hours (unhealthy)")),
            Some(ContainerEvent::Unhealthy)
        );
        let sick = snap("a", "running", "Up 2 hours (unhealthy)");
        assert_eq!(container_event(&k, &sick, &sick), None, "only the change");
        assert!(!sick.well());
        assert!(up.well());
        assert!(!snap("a", "running", "Up 5 seconds").well());
    }

    #[test]
    fn durations() {
        assert_eq!(duration(1), "1 second");
        assert_eq!(duration(90), "90 seconds");
        assert_eq!(duration(600), "10 minutes");
        assert_eq!(duration(3 * 3600), "3 hours");
        assert_eq!(duration(3 * 86_400), "3 days");
    }
}
