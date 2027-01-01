//! Alerts about the hosts: logins that aren't approved, a collector that
//! stopped, failed logins, and things to do (a restart, updates, services).
//!
//! [`process`] handles one poll of a machine inside one transaction: it moves
//! the read position, records logins and what was said, and puts messages in
//! the outbox. If anything fails nothing is stored, and the next poll brings
//! the same events again.
//!
//! What the machine says is untrusted. Someone who tries to log in chooses
//! the user name, so text goes into a notification only through [`plain`].

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use anyhow::Result;
use serde_json::json;

use super::rules::{Kind, Rule};
use super::{Current, MAX_BODY, MAX_TITLE, Message, shorten};
use crate::control::auth;
use crate::control::db::host::{AlertRow, HostTx, KnownRow, LoginRow, Outgoing, Position};
use crate::control::machines::{HostObservation, HostReading};
use crate::hostwatch::{
    CUT, Event, FailedLogin, HostData, HostReport, HostStatus, REPLACED, Restart,
};

/// How long the beat may stand still while the machine is online.
pub const STILL_SECS: u64 = 120;
/// How long something must be well before it can be news again. A service
/// that a timer starts looks well each time it runs, just before it fails.
const WELL_SECS: i64 = 600;
/// At most one alert in this time about a history that is reset or has gaps.
const HISTORY_QUIET: i64 = 3600;
const LISTS_OLD_SECS: i64 = 3 * 86_400;
const MAX_LINES: usize = 10;
/// Users and addresses listed in an alert about failed logins.
const MAX_FAILED_LINES: usize = 5;

pub struct Seen<'a> {
    pub machine: &'a str,
    pub name: &'a str,
    pub url: Option<String>,
    /// `None` while the machine is offline.
    pub host: Option<&'a HostObservation>,
    pub now: i64,
}

#[derive(Default)]
pub struct Done {
    /// Where to read on from, if it moved.
    pub position: Option<Position>,
    pub queued: bool,
}

/// An address range: `10.0.0.0/8`, or a single address.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Net {
    addr: IpAddr,
    prefix: u8,
}

fn bits(ip: IpAddr) -> (u128, u8) {
    match ip.to_canonical() {
        IpAddr::V4(a) => (u128::from(u32::from(a)) << 96, 32),
        IpAddr::V6(a) => (u128::from(a), 128),
    }
}

fn mask(prefix: u8) -> u128 {
    match prefix {
        0 => 0,
        p => u128::MAX << (128 - u32::from(p)),
    }
}

impl Net {
    pub fn parse(s: &str) -> Option<Net> {
        let (addr, prefix) = match s.trim().split_once('/') {
            Some((a, p)) => (a.parse::<IpAddr>().ok()?, Some(p.parse::<u8>().ok()?)),
            None => (s.trim().parse::<IpAddr>().ok()?, None),
        };
        // `::ffff:1.2.3.4/120` would mean another prefix than it says.
        if prefix.is_some() && addr.to_canonical() != addr {
            return None;
        }
        let addr = addr.to_canonical();
        let (value, width) = bits(addr);
        let prefix = prefix.unwrap_or(width);
        if prefix > width {
            return None;
        }
        let start = value & mask(prefix);
        let addr = if width == 32 {
            IpAddr::V4(((start >> 96) as u32).into())
        } else {
            IpAddr::V6(start.into())
        };
        Some(Net { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ((a, width_a), (b, width_b)) = (bits(self.addr), bits(ip));
        width_a == width_b && (a ^ b) & mask(self.prefix) == 0
    }
}

impl std::fmt::Display for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// Whether a login can be approved at all: over SSH with a key, from an
/// address, and with nothing missing, cut or replaced.
pub fn approvable(l: &LoginRow) -> bool {
    let whole = |s: &str| !s.is_empty() && !s.contains([REPLACED, CUT]);
    l.kind == "ssh"
        && l.method == "publickey"
        && whole(&l.user)
        && whole(&l.key)
        && l.source.parse::<IpAddr>().is_ok()
}

/// User, key and address must all match one approval.
pub fn is_known(l: &LoginRow, known: &[KnownRow]) -> bool {
    let Ok(ip) = l.source.parse::<IpAddr>() else {
        return false;
    };
    approvable(l)
        && known.iter().any(|k| {
            k.machine == l.machine
                && k.user == l.user
                && k.key == l.key
                && Net::parse(&k.source).is_some_and(|n| n.contains(ip))
        })
}

/// Untrusted text for a notification, which may end up in Discord or as
/// Markdown: no markup, links or mentions.
fn plain(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " _.-:+/=~$@\\…".contains(c) {
                c
            } else {
                '?'
            }
        })
        .collect();
    let s = s
        .replace("://", ":??")
        .replace("@everyone", "?everyone")
        .replace("@here", "?here");
    shorten(&s, 120)
}

fn or_unknown(s: &str) -> String {
    if s.is_empty() {
        "(not given)".into()
    } else {
        plain(s)
    }
}

fn when(at: i64) -> String {
    match time::OffsetDateTime::from_unix_timestamp(at) {
        Ok(t) => format!("{} {:02}:{:02} UTC", t.date(), t.hour(), t.minute()),
        Err(_) => "at an unknown time".into(),
    }
}

fn list(lines: Vec<String>) -> String {
    let more = lines.len().saturating_sub(MAX_LINES);
    let mut out = lines
        .into_iter()
        .take(MAX_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    if more > 0 {
        out.push_str(&format!("\nand {more} more; see Driftwatch."));
    }
    out
}

fn login_of(machine: &str, e: &Event) -> Option<LoginRow> {
    let text = |s: &Option<String>| s.clone().unwrap_or_default();
    let (kind, source) = match e.kind.as_str() {
        "login" => ("ssh", text(&e.source)),
        "console_login" => ("console", text(&e.tty)),
        _ => return None,
    };
    Some(LoginRow {
        id: 0,
        machine: machine.into(),
        kind: kind.into(),
        user: text(&e.user),
        key: text(&e.key),
        source,
        method: text(&e.method),
        first_at: e.at,
        last_at: e.at,
        count: 0,
    })
}

/// One line of a notification. `times`: how often since the last alert.
fn login_line(l: &LoginRow, times: i64, details: bool) -> String {
    let user = or_unknown(&l.user);
    let mut s = match (l.kind.as_str(), details) {
        ("console", true) => format!("{user} on the console ({})", or_unknown(&l.source)),
        ("console", false) => format!("{user} on the console"),
        (_, true) => {
            let how = if l.key.is_empty() {
                format!("by {}", or_unknown(&l.method))
            } else {
                format!("with the key {}", plain(&l.key))
            };
            format!("{user} from {} {how}", or_unknown(&l.source))
        }
        (_, false) => format!("{user} over SSH"),
    };
    s.push_str(&format!(", {}", when(l.last_at)));
    if times > 1 {
        s.push_str(&format!(" ({times} times)"));
    }
    s
}

/// `total` attempts failed since `before`, the last alert. `untold` are those
/// of them that are still known, the newest last.
fn failed_body(
    total: i64,
    before: Option<&AlertRow>,
    untold: &[FailedLogin],
    details: bool,
) -> String {
    let more = if before.is_some() { " more" } else { "" };
    let s = if total == 1 { "" } else { "s" };
    let mut body = format!("{total}{more} login attempt{s} failed");
    // An attempt without a time has 0.
    let times = || untold.iter().map(|f| f.at).filter(|at| *at > 0);
    let span = times().min().map(when).zip(times().max().map(when));
    let all = times().count() as i64 == total;
    let one_time = all && span.as_ref().is_some_and(|(first, last)| first == last);
    match (before, &span) {
        (Some(_), Some(_)) => body.push_str(" since the last alert,"),
        (Some(a), None) => body.push_str(&format!(" since the last alert ({})", when(a.last_at))),
        (None, _) => {}
    }
    match &span {
        Some((_, last)) if one_time => body.push_str(&format!(" at {last}")),
        Some((first, last)) if all => body.push_str(&format!(" between {first} and {last}")),
        Some((_, last)) => body.push_str(&format!(" the latest at {last}")),
        None => {}
    }
    body.push('.');
    if before.is_some_and(|a| a.pending > 0) {
        body.push_str(" Held back until now by the rule's quiet time.");
    }
    if !details {
        return body;
    }

    // Per user and address, the latest first: how often, and when last.
    let mut who: Vec<(String, i64, i64)> = Vec::new();
    for f in untold.iter().rev() {
        let text = format!(
            "{} from {}",
            or_unknown(f.user.as_deref().unwrap_or_default()),
            or_unknown(f.source.as_deref().unwrap_or_default())
        );
        match who.iter_mut().find(|(t, ..)| *t == text) {
            Some((_, n, at)) => {
                *n += 1;
                *at = f.at.max(*at);
            }
            None => who.push((text, 1, f.at)),
        }
    }
    who.truncate(MAX_FAILED_LINES);
    let mut rest = total;
    for (text, n, at) in &who {
        rest -= n;
        body.push_str(&format!("\n{text}"));
        if !one_time && *at > 0 {
            body.push_str(&format!(", {}", when(*at)));
        }
        if *n > 1 {
            body.push_str(&format!(" ({n} times)"));
        }
    }
    if rest > 0 && !who.is_empty() {
        body.push_str(&format!("\nand {rest} more."));
    }
    body
}

/// The rules' side of one poll.
struct Poll<'a, 'b> {
    tx: &'a HostTx<'b>,
    seen: &'a Seen<'a>,
    queued: bool,
}

impl Poll<'_, '_> {
    fn send(
        &mut self,
        rule: &Rule,
        kind: &str,
        tag: &str,
        title: String,
        body: String,
    ) -> Result<()> {
        let title = shorten(&title, MAX_TITLE);
        // Room for what the outbox may add.
        let body = shorten(&body, MAX_BODY - 200);
        let m = Message {
            rule_id: Some(rule.id),
            title,
            body,
            priority: rule.spec.priority,
            tags: vec!["driftwatch".into(), tag.into(), kind.replace('_', "-")],
            url: self.seen.url.clone(),
            data: json!({
                "kind": kind,
                "machine": self.seen.machine,
                "rule": rule.spec.name,
                "alertId": auth::random_token(),
            }),
        };
        self.tx.enqueue(&Outgoing {
            machine: self.seen.machine,
            rule_id: rule.id,
            title: &m.title,
            body: &m.body,
            priority: m.priority,
            message: &serde_json::to_string(&m)?,
        })?;
        self.queued = true;
        Ok(())
    }

    fn alerts(&self, rule: &Rule) -> Result<BTreeMap<String, AlertRow>> {
        Ok(self
            .tx
            .alerts(rule.id, self.seen.machine)?
            .into_iter()
            .map(|a| (a.subject.clone(), a))
            .collect())
    }

    fn set(&self, rule: &Rule, subject: &str, last_at: i64, pending: i64) -> Result<()> {
        self.tx.set_alert(
            rule.id,
            self.seen.machine,
            &AlertRow {
                subject: subject.into(),
                last_at,
                pending,
            },
        )
    }

    fn clear(&self, rule: &Rule, subject: &str) -> Result<()> {
        self.tx.clear_alert(rule.id, self.seen.machine, subject)
    }

    /// `new`: logins of this poll that aren't known, with how many of each.
    fn logins(
        &mut self,
        rule: &Rule,
        new: &BTreeMap<i64, (LoginRow, i64)>,
        known: &[KnownRow],
        quiet: i64,
        details: bool,
    ) -> Result<()> {
        let now = self.seen.now;
        let mut said = self.alerts(rule)?;
        let mut first = Vec::new();
        let mut again = Vec::new();
        for (id, (login, n)) in new {
            let subject = format!("login:{id}");
            match said.remove(&subject) {
                Some(a) if now - a.last_at < quiet => {
                    self.set(rule, &subject, a.last_at, a.pending + n)?;
                }
                before => {
                    let n = n + before.as_ref().map_or(0, |a| a.pending);
                    self.set(rule, &subject, now, 0)?;
                    first.push((login.clone(), n));
                }
            }
        }
        // What the quiet times held back.
        for (subject, a) in said {
            let Some(id) = subject.strip_prefix("login:").and_then(|s| s.parse().ok()) else {
                continue;
            };
            if now - a.last_at < quiet {
                continue;
            }
            let login = self.tx.login(id)?.filter(|l| !is_known(l, known));
            match login {
                Some(l) if a.pending > 0 => {
                    self.set(rule, &subject, now, 0)?;
                    again.push((l, a.pending));
                }
                _ => self.clear(rule, &subject)?,
            }
        }
        let name = self.seen.name;
        let title = match (&first[..], &again[..]) {
            ([], []) => return Ok(()),
            ([(l, _)], []) if l.kind == "console" => format!("Console login on {name}"),
            ([_], []) => format!("Unknown login on {name}"),
            ([], _) => format!("More unknown logins on {name}"),
            _ => format!("{} unknown logins on {name}", first.len() + again.len()),
        };
        let mut lines: Vec<String> = first
            .iter()
            .chain(&again)
            .map(|(l, n)| login_line(l, *n, details))
            .collect();
        if !details && lines.len() <= MAX_LINES {
            lines.push("The address and key are in Driftwatch.".into());
        }
        self.send(rule, "host_login", "security", title, list(lines))
    }

    fn failed(
        &mut self,
        rule: &Rule,
        delta: u64,
        data: Option<&HostData>,
        quiet: i64,
        details: bool,
    ) -> Result<()> {
        let now = self.seen.now;
        let before = self.alerts(rule)?.remove("failed");
        let total = delta as i64 + before.as_ref().map_or(0, |a| a.pending);
        if let Some(a) = &before
            && now - a.last_at < quiet
        {
            if delta > 0 {
                self.set(rule, "failed", a.last_at, total)?;
            }
            return Ok(());
        }
        if total == 0 {
            if before.is_some() {
                self.clear(rule, "failed")?;
            }
            return Ok(());
        }
        self.set(rule, "failed", now, 0)?;
        // `recent` has one entry per attempt, the newest last, so those not
        // told yet are its last `total`, or all of it if it was cut.
        let recent = data.map_or(&[][..], |d| &d.failed_logins.recent);
        let untold = usize::try_from(total).unwrap_or(usize::MAX);
        let untold = &recent[recent.len().saturating_sub(untold)..];
        let body = failed_body(total, before.as_ref(), untold, details);
        let title = format!("Failed logins on {}", self.seen.name);
        self.send(rule, "host_failed_logins", "security", title, body)
    }

    /// The collector itself. `had`: there was host data before.
    fn watch(&mut self, rule: &Rule, had: bool, broken: Option<(&str, String)>) -> Result<()> {
        let Some(host) = self.seen.host else {
            return Ok(());
        };
        let now = self.seen.now;
        let name = self.seen.name;
        let said = self.alerts(rule)?;
        if host.moving {
            if said.contains_key("silent") {
                self.clear(rule, "silent")?;
            }
        } else if had && host.still.as_secs() >= STILL_SECS && !said.contains_key("silent") {
            let why = match &host.reading {
                HostReading::Report(HostReport::Ok(_)) => {
                    "Its collector has stopped: the beat hasn't moved for 2 minutes.".to_string()
                }
                HostReading::Report(HostReport::Missing) => "Its state file is gone.".into(),
                HostReading::Report(HostReport::Invalid { reason }) => {
                    format!("Its state file can't be used: {}.", plain(reason))
                }
                HostReading::Report(HostReport::NotSetUp) => {
                    "DRIFTWATCH_HOST_STATE is no longer set there.".into()
                }
                HostReading::Report(HostReport::Unknown) => {
                    "Its agent gives an answer that this release doesn't know.".into()
                }
                HostReading::OldAgent => "Its agent is from before host alerts.".into(),
                HostReading::Failed => "Its agent doesn't answer for it.".into(),
            };
            self.set(rule, "silent", now, 0)?;
            self.send(
                rule,
                "host_silent",
                "security",
                format!("{name} is no longer watched"),
                format!("{why} Logins and failures there aren't seen until it is back."),
            )?;
        }
        if let Some((subject, text)) = broken {
            let before = said.get(subject);
            if let Some(a) = before
                && now - a.last_at < HISTORY_QUIET
            {
                return self.set(rule, subject, a.last_at, a.pending + 1);
            }
            let again = match before.map_or(0, |a| a.pending) {
                0 => String::new(),
                n => format!(" It happened {n} more times since the last alert."),
            };
            self.set(rule, subject, now, 0)?;
            self.send(
                rule,
                "host_history",
                "security",
                format!("The login history of {name} has a gap"),
                format!("{text}{again}"),
            )?;
        }
        Ok(())
    }

    fn attention(&mut self, rule: &Rule, status: &HostStatus) -> Result<()> {
        let Kind::HostAttention {
            restart,
            updates,
            units,
            lists,
        } = rule.spec.kind
        else {
            return Ok(());
        };
        let now = self.seen.now;
        // What is the case, per prefix that could be told: subject → text.
        let mut told: Vec<&str> = Vec::new();
        let mut present: Vec<(String, String)> = Vec::new();
        if let Some(r) = status.restart_needed.as_ref().filter(|_| restart) {
            told.push("restart");
            if r.needed() {
                let packages = match r {
                    Restart::Needed { packages, .. } if !packages.is_empty() => {
                        let names: Vec<String> =
                            packages.iter().take(5).map(|p| plain(p)).collect();
                        format!(", for {}", names.join(", "))
                    }
                    _ => String::new(),
                };
                present.push(("restart".into(), format!("It needs a restart{packages}.")));
            }
        }
        if let Some(all) = status.updates.as_ref().filter(|_| updates) {
            told.push("update:");
            for u in all {
                present.push((
                    format!("update:{}:{}:{}", u.group, u.package, u.available),
                    format!(
                        "Update waiting: {} {} (installed: {})",
                        plain(&u.package),
                        plain(&u.available),
                        or_unknown(&u.installed)
                    ),
                ));
            }
        }
        if let Some(all) = status.failed_units.as_ref().filter(|_| units) {
            told.push("unit:");
            for u in all {
                present.push((format!("unit:{u}"), format!("Service failed: {}", plain(u))));
            }
        }
        if let Some(at) = status.lists_updated_at.filter(|_| lists) {
            told.push("lists");
            if now.saturating_sub(at) > LISTS_OLD_SECS {
                present.push((
                    "lists".into(),
                    format!(
                        "Its package lists were last refreshed {}, so updates may be missed.",
                        when(at)
                    ),
                ));
            }
        }

        let said = self.alerts(rule)?;
        let current: BTreeSet<&str> = present.iter().map(|(s, _)| s.as_str()).collect();
        // For these, `pending` is since when it has been well (0: it isn't).
        for (subject, a) in &said {
            if !told.iter().any(|t| subject.starts_with(t)) {
                continue;
            }
            if current.contains(subject.as_str()) {
                if a.pending != 0 {
                    self.set(rule, subject, a.last_at, 0)?;
                }
            } else if a.pending == 0 {
                self.set(rule, subject, a.last_at, now)?;
            } else if now - a.pending >= WELL_SECS {
                self.clear(rule, subject)?;
            }
        }
        let mut lines = Vec::new();
        let mut new = BTreeSet::new();
        for (subject, text) in &present {
            if !said.contains_key(subject) && new.insert(subject) {
                self.set(rule, subject, now, 0)?;
                lines.push(text.clone());
            }
        }
        if lines.is_empty() {
            return Ok(());
        }
        let title = format!("{} needs attention", self.seen.name);
        self.send(rule, "host_attention", "maintenance", title, list(lines))
    }
}

pub fn process(tx: &HostTx<'_>, cur: &Current, seen: &Seen<'_>) -> Result<Done> {
    let before = tx.position(seen.machine)?;
    let data = match seen.host.map(|h| &h.reading) {
        Some(HostReading::Report(HostReport::Ok(d))) => Some(&**d),
        _ => None,
    };

    let mut position = None;
    let mut broken = None;
    let mut failed = 0;
    // Logins of this poll by row id, with how many of each.
    let mut new: BTreeMap<i64, (LoginRow, i64)> = BTreeMap::new();
    let known = tx.known(seen.machine)?;
    if let Some(d) = data {
        let mut from = 0;
        if let Some(b) = &before {
            if b.log != d.log || d.last_seq < b.seq {
                broken = Some((
                    "reset",
                    "Its history was reset, so logins just before that may be missing.".to_string(),
                ));
            } else {
                from = b.seq;
                if d.oldest_seq > b.seq + 1 {
                    let n = d.oldest_seq - b.seq - 1;
                    broken = Some((
                        "lost",
                        format!("Events were lost: {n} were dropped before Driftwatch read them."),
                    ));
                }
                failed = d.failed_logins.total.saturating_sub(b.failed_total);
            }
        }
        for e in d.events.iter().filter(|e| e.seq > from) {
            let Some(l) = login_of(seen.machine, e) else {
                continue;
            };
            let row = tx.record_login(&l)?;
            if !is_known(&row, &known) {
                let n = new.get(&row.id).map_or(0, |(_, n)| *n);
                new.insert(row.id, (row, n + 1));
            }
        }
        let next = Position {
            log: d.log.clone(),
            seq: d.last_seq,
            failed_total: d.failed_logins.total,
        };
        if before.as_ref() != Some(&next) {
            tx.set_position(seen.machine, &next)?;
            position = Some(next);
        }
    }

    let mut poll = Poll {
        tx,
        seen,
        queued: false,
    };
    // While notifications are off nothing is said, nor marked as said.
    if cur.active() {
        for rule in cur
            .rules
            .iter()
            .filter(|r| r.spec.enabled && r.covers_machine(seen.machine))
        {
            match rule.spec.kind {
                Kind::HostLogin {
                    cooldown_secs,
                    include_details,
                } => poll.logins(rule, &new, &known, cooldown_secs.into(), include_details)?,
                Kind::HostFailedLogins {
                    cooldown_secs,
                    include_details,
                } => poll.failed(rule, failed, data, cooldown_secs.into(), include_details)?,
                Kind::HostWatch {} => {
                    poll.watch(rule, before.is_some() || data.is_some(), broken.clone())?;
                }
                Kind::HostAttention { .. } => {
                    if let Some(d) = data {
                        poll.attention(rule, &d.status)?;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(Done {
        position,
        queued: poll.queued,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::*;
    use crate::control::App;
    use crate::control::db::NotifySettingsRow;
    use crate::control::notify::outbox;
    use crate::control::notify::rules::RuleSpec;
    use crate::control::testing::{self, TestApp};
    use crate::hostwatch::{FailedLogins, Update};

    const KEY: &str = "SHA256:abc";
    const T0: i64 = 1_800_000_000;

    fn login_rule(include_details: bool) -> Kind {
        Kind::HostLogin {
            cooldown_secs: 3600,
            include_details,
        }
    }

    fn all_attention() -> Kind {
        Kind::HostAttention {
            restart: true,
            updates: true,
            units: true,
            lists: true,
        }
    }

    fn connect(app: &App, enabled: bool) {
        app.db
            .set_notify_settings(&NotifySettingsRow {
                token: Some("sb_good_0123456789".into()),
                enabled,
                link: true,
            })
            .unwrap();
        app.notify.reload(&app.db).unwrap();
    }

    async fn with_rules(url: &str, kinds: &[Kind]) -> TestApp {
        let t = testing::app(Some(url)).await;
        for kind in kinds {
            let spec = RuleSpec {
                name: "Rule".into(),
                enabled: true,
                priority: 5,
                machines: None,
                containers: None,
                kind: kind.clone(),
            };
            t.app
                .db
                .insert_notify_rule(&serde_json::to_string(&spec).unwrap(), 100)
                .unwrap();
        }
        connect(&t.app, true);
        t
    }

    fn login(seq: u64, user: &str, source: &str, key: &str) -> Event {
        Event {
            seq,
            at: T0,
            kind: "login".into(),
            user: Some(user.into()),
            source: Some(source.into()),
            method: Some("publickey".into()),
            key: Some(key.into()),
            tty: None,
        }
    }

    fn data(events: Vec<Event>) -> HostData {
        HostData {
            beat: Some(1),
            log: "log-1".into(),
            written_at: T0,
            last_seq: events.last().map_or(0, |e| e.seq),
            oldest_seq: events.first().map_or(1, |e| e.seq),
            events,
            failed_logins: FailedLogins::default(),
            status: HostStatus::default(),
        }
    }

    fn observation(reading: HostReading, moving: bool, still: u64) -> HostObservation {
        HostObservation {
            reading,
            moving,
            still: Duration::from_secs(still),
            started: Instant::now(),
            finished: Instant::now(),
        }
    }

    fn poll_with(app: &App, host: Option<&HostObservation>, now: i64) {
        let seen = Seen {
            machine: "pi",
            name: "Raspberry Pi",
            url: None,
            host,
            now,
        };
        let cur = app.notify.current();
        app.db.host_tx(|tx| process(tx, &cur, &seen)).unwrap();
    }

    fn poll(app: &App, d: &HostData, now: i64) {
        let r = HostReading::Report(HostReport::Ok(Box::new(d.clone())));
        poll_with(app, Some(&observation(r, true, 0)), now);
    }

    /// Takes what waits in the outbox, oldest first.
    fn waiting(app: &App) -> Vec<Value> {
        let mut out = Vec::new();
        while let Some(m) = app.db.outbox_due(i64::MAX).unwrap() {
            out.push(serde_json::from_str(&m.message).unwrap());
            app.db.outbox_sent(&m).unwrap();
        }
        out
    }

    fn one(app: &App) -> Value {
        let mut all = waiting(app);
        assert_eq!(all.len(), 1, "{all:?}");
        all.remove(0)
    }

    #[test]
    fn networks() {
        let has = |n: &str, ip: &str| Net::parse(n).unwrap().contains(ip.parse().unwrap());
        assert!(has("100.64.0.1", "100.64.0.1"));
        assert!(!has("100.64.0.1", "100.64.0.2"));
        assert!(has("100.64.0.0/10", "100.127.255.255"));
        assert!(!has("100.64.0.0/10", "100.128.0.0"));
        assert!(has("0.0.0.0/0", "8.8.8.8"));
        assert!(!has("0.0.0.0/0", "2001:db8::1"));
        assert!(!has("::/0", "8.8.8.8"));
        assert!(has("2001:db8::/64", "2001:db8::ffff"));
        assert!(!has("2001:db8::/64", "2001:db8:0:1::1"));
        assert!(has("1.2.3.4", "::ffff:1.2.3.4"));
        assert_eq!(Net::parse("10.1.2.3/8").unwrap().to_string(), "10.0.0.0/8");
        for bad in [
            "",
            "x",
            "1.2.3.4/33",
            "1.2.3.4/-1",
            "::1/129",
            "::ffff:1.2.3.4/96",
        ] {
            assert_eq!(Net::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn text_in_notifications() {
        assert_eq!(plain("ubuntu"), "ubuntu");
        assert_eq!(plain("@everyone"), "?everyone");
        assert_eq!(
            plain("[x](https://evil.example)"),
            "?x??https:??evil.example?"
        );
        assert_eq!(plain("<@123> `a`\n*b*"), "?@123? ?a???b?");
        assert_eq!(plain("getty@tty1.service"), "getty@tty1.service");
        assert!(plain(&"a".repeat(500)).len() <= 120);
    }

    #[tokio::test]
    async fn approved_logins_and_near_misses() {
        let t = with_rules("http://127.0.0.1:9", &[login_rule(true)]).await;
        let app = &t.app;
        poll(app, &data(vec![login(1, "ubuntu", "100.64.0.1", KEY)]), T0);
        let m = one(app);
        assert_eq!(m["title"], "Unknown login on Raspberry Pi");
        assert_eq!(
            m["body"],
            "ubuntu from 100.64.0.1 with the key SHA256:abc, 2027-01-15 08:00 UTC"
        );
        assert_eq!(m["tags"], json!(["driftwatch", "security", "host-login"]));
        assert!(m["data"]["alertId"].is_string());

        app.db
            .approve_login("pi", "ubuntu", KEY, "100.64.0.1/32")
            .unwrap();
        app.db
            .approve_login("nas", "root", KEY, "0.0.0.0/0")
            .unwrap();
        // Long after the quiet time.
        let later = T0 + 10 * 3600;
        poll(
            app,
            &data(vec![login(2, "ubuntu", "100.64.0.1", KEY)]),
            later,
        );
        assert!(waiting(app).is_empty(), "approved");

        let mut no_key = login(7, "ubuntu", "100.64.0.1", KEY);
        no_key.key = None;
        let mut password = login(8, "ubuntu", "100.64.0.1", KEY);
        password.method = Some("password".into());
        let near = [
            login(3, "ubuntu", "100.64.0.2", KEY),
            login(4, "ubuntu", "100.64.0.1", "SHA256:abd"),
            login(5, "root", "100.64.0.1", KEY),
            login(6, "ub\u{FFFD}ntu", "100.64.0.1", KEY),
            no_key,
            password,
            login(9, "ubuntu", "100.64.0.1 ", KEY),
            Event {
                seq: 10,
                kind: "console_login".into(),
                user: Some("ubuntu".into()),
                tty: Some("ttyS0".into()),
                ..Default::default()
            },
        ];
        for e in near {
            let what = format!("{e:?}");
            poll(app, &data(vec![e]), later);
            assert_eq!(waiting(app).len(), 1, "{what}");
        }
    }

    #[tokio::test]
    async fn repeats_are_counted_for_an_hour() {
        let t = with_rules("http://127.0.0.1:9", &[login_rule(false)]).await;
        let app = &t.app;
        let l = |seq| login(seq, "ubuntu", "203.0.113.9", KEY);
        poll(app, &data(vec![l(1)]), T0);
        let body = one(app)["body"].as_str().unwrap().to_string();
        assert!(
            !body.contains("203.0.113.9") && !body.contains(KEY),
            "{body}"
        );

        poll(app, &data(vec![l(1), l(2)]), T0 + 10);
        // The same file again brings nothing new.
        poll(app, &data(vec![l(1), l(2)]), T0 + 20);
        poll(app, &data(vec![l(1), l(2), l(3)]), T0 + 30);
        assert!(waiting(app).is_empty());
        assert_eq!(app.db.host_logins(Some("pi")).unwrap()[0].count, 3);
        // Said when the hour is over, also while the machine is offline.
        poll_with(app, None, T0 + 3600);
        let m = one(app);
        assert_eq!(m["title"], "More unknown logins on Raspberry Pi");
        assert!(m["body"].as_str().unwrap().contains("(2 times)"), "{m}");
        poll_with(app, None, T0 + 3 * 3600);
        assert!(waiting(app).is_empty());

        // Another login isn't held back by this one.
        poll(
            app,
            &data(vec![l(4), login(5, "ubuntu", "203.0.113.10", KEY)]),
            T0 + 3 * 3600,
        );
        assert_eq!(one(app)["title"], "2 unknown logins on Raspberry Pi");
    }

    #[tokio::test]
    async fn while_notifications_are_off() {
        let t = with_rules("http://127.0.0.1:9", &[login_rule(true)]).await;
        let app = &t.app;
        connect(app, false);
        poll(app, &data(vec![login(1, "a", "10.0.0.1", KEY)]), T0);
        connect(app, true);
        poll(app, &data(vec![login(1, "a", "10.0.0.1", KEY)]), T0);
        assert!(waiting(app).is_empty(), "not sent later");
        assert_eq!(app.db.host_logins(None).unwrap().len(), 1, "but listed");
    }

    #[tokio::test]
    async fn history_reset_and_lost() {
        let t = with_rules("http://127.0.0.1:9", &[Kind::HostWatch {}]).await;
        let app = &t.app;
        let l = |seq| login(seq, "a", "10.0.0.1", KEY);
        poll(app, &data(vec![l(5), l(6)]), T0);
        assert!(waiting(app).is_empty(), "the first look");
        poll(app, &data(vec![l(10)]), T0);
        assert!(
            one(app)["body"]
                .as_str()
                .unwrap()
                .contains("3 were dropped")
        );
        poll(app, &data(vec![l(4)]), T0);
        assert!(
            one(app)["body"].as_str().unwrap().contains("reset"),
            "went back"
        );
        let mut d = data(vec![l(4)]);
        d.log = "log-2".into();
        poll(app, &d, T0 + 10);
        assert!(waiting(app).is_empty(), "quiet for an hour");
        d.log = "log-3".into();
        poll(app, &d, T0 + 3700);
        assert!(one(app)["body"].as_str().unwrap().contains("1 more times"));
    }

    #[tokio::test]
    async fn a_collector_that_stops() {
        let t = with_rules("http://127.0.0.1:9", &[Kind::HostWatch {}]).await;
        let app = &t.app;
        let missing = |still| observation(HostReading::Report(HostReport::Missing), false, still);
        let old = observation(HostReading::OldAgent, false, 9999);
        poll_with(app, Some(&missing(9999)), T0);
        poll_with(app, Some(&old), T0);
        assert!(waiting(app).is_empty(), "never had a collector");

        poll(app, &data(vec![]), T0);
        let ok = HostReading::Report(HostReport::Ok(Box::new(data(vec![]))));
        poll_with(app, Some(&observation(ok.clone(), false, 119)), T0);
        assert!(waiting(app).is_empty());
        poll_with(app, Some(&observation(ok, false, 120)), T0);
        let m = one(app);
        assert_eq!(m["title"], "Raspberry Pi is no longer watched");
        assert!(m["body"].as_str().unwrap().contains("beat hasn't moved"));
        poll_with(app, Some(&missing(500)), T0);
        assert!(waiting(app).is_empty(), "said already");
        poll(app, &data(vec![]), T0);
        for r in [missing(130), old] {
            poll_with(app, Some(&r), T0);
            assert_eq!(waiting(app).len(), 1, "{r:?}");
            poll(app, &data(vec![]), T0);
        }
    }

    fn failed_rule(include_details: bool) -> Kind {
        Kind::HostFailedLogins {
            cooldown_secs: 3600,
            include_details,
        }
    }

    fn attempt(at: i64, user: &str) -> FailedLogin {
        FailedLogin {
            at,
            user: Some(user.into()),
            source: Some("203.0.113.9".into()),
        }
    }

    /// `total` attempts so far, of which the collector keeps the latest 20.
    fn failed(total: u64, attempts: &[FailedLogin]) -> HostData {
        let mut d = data(vec![]);
        d.failed_logins = FailedLogins {
            total,
            recent: attempts[attempts.len().saturating_sub(20)..].to_vec(),
        };
        d
    }

    #[tokio::test]
    async fn failed_logins() {
        let t = with_rules("http://127.0.0.1:9", &[failed_rule(true)]).await;
        let app = &t.app;
        let mut all = vec![attempt(T0 - 500, "old")];
        poll(app, &failed(100, &all), T0);
        assert!(waiting(app).is_empty(), "from before");
        all.push(attempt(T0, "@everyone"));
        poll(app, &failed(101, &all), T0);
        assert_eq!(
            one(app)["body"],
            "1 login attempt failed at 2027-01-15 08:00 UTC.\n?everyone from 203.0.113.9"
        );
        // Nothing held back: nothing to say, and the next is a first again.
        poll(app, &failed(101, &all), T0 + 3600);
        assert!(waiting(app).is_empty());
        all.push(attempt(T0 + 3660, "root"));
        poll(app, &failed(102, &all), T0 + 3660);
        assert_eq!(
            one(app)["body"],
            "1 login attempt failed at 2027-01-15 09:01 UTC.\nroot from 203.0.113.9"
        );
    }

    #[tokio::test]
    async fn failed_logins_held_back() {
        let kinds = [failed_rule(true), failed_rule(false)];
        let t = with_rules("http://127.0.0.1:9", &kinds).await;
        let app = &t.app;
        let mut all = vec![attempt(T0, "root")];
        poll(app, &failed(0, &[]), T0);
        poll(app, &failed(1, &all), T0);
        assert_eq!(waiting(app).len(), 2);
        all.push(attempt(T0 + 3, "admin"));
        poll(app, &failed(2, &all), T0 + 10);
        poll(app, &failed(2, &all), T0 + 3599);
        assert!(waiting(app).is_empty(), "held back");
        poll(app, &failed(2, &all), T0 + 3600);
        let said = "1 more login attempt failed since the last alert, at 2027-01-15 08:00 UTC. \
                    Held back until now by the rule's quiet time.";
        let m = waiting(app);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0]["body"], format!("{said}\nadmin from 203.0.113.9"));
        assert_eq!(m[1]["body"], said, "no names or addresses");
    }

    #[tokio::test]
    async fn many_failed_logins_held_back() {
        let t = with_rules("http://127.0.0.1:9", &[failed_rule(true)]).await;
        let app = &t.app;
        let mut all = vec![attempt(T0, "first")];
        poll(app, &failed(0, &[]), T0);
        poll(app, &failed(1, &all), T0);
        one(app);

        // The same user and address is one line, with how often.
        all.extend([
            attempt(T0 + 60, "root"),
            attempt(T0 + 120, "admin"),
            attempt(T0 + 180, "root"),
        ]);
        poll(app, &failed(4, &all), T0 + 200);
        poll(app, &failed(4, &all), T0 + 3600);
        assert_eq!(
            one(app)["body"],
            "3 more login attempts failed since the last alert, \
             between 2027-01-15 08:01 UTC and 2027-01-15 08:03 UTC. \
             Held back until now by the rule's quiet time.\n\
             root from 203.0.113.9, 2027-01-15 08:03 UTC (2 times)\n\
             admin from 203.0.113.9, 2027-01-15 08:02 UTC"
        );

        // More than the collector keeps: when the first was isn't known.
        all.extend((1..=30).map(|n| attempt(T0 + 3600 + n * 60, "root")));
        poll(app, &failed(34, &all), T0 + 5400);
        poll(app, &failed(34, &all), T0 + 7200);
        assert_eq!(
            one(app)["body"],
            "30 more login attempts failed since the last alert, \
             the latest at 2027-01-15 09:30 UTC. \
             Held back until now by the rule's quiet time.\n\
             root from 203.0.113.9, 2027-01-15 09:30 UTC (20 times)\n\
             and 10 more."
        );

        // Seven users: five lines.
        all.extend((1..=7).map(|n| attempt(T0 + 7210, &format!("user{n}"))));
        poll(app, &failed(41, &all), T0 + 7220);
        poll(app, &failed(41, &all), T0 + 10_800);
        let body = one(app)["body"].as_str().unwrap().to_string();
        assert_eq!(body.lines().count(), 7, "{body}");
        assert!(body.contains("\nuser7 from") && !body.contains("user2"));
        assert!(body.ends_with("\nand 2 more."), "{body}");

        // The machine is offline when the quiet time ends.
        all.push(attempt(T0 + 10_810, "root"));
        poll(app, &failed(42, &all), T0 + 10_820);
        poll_with(app, None, T0 + 14_400);
        assert_eq!(
            one(app)["body"],
            "1 more login attempt failed since the last alert (2027-01-15 11:00 UTC). \
             Held back until now by the rule's quiet time."
        );
    }

    #[tokio::test]
    async fn things_to_do_are_said_once() {
        let t = with_rules("http://127.0.0.1:9", &[all_attention()]).await;
        let app = &t.app;
        let status = |units: Option<&[&str]>, version: &str| {
            let mut d = data(vec![]);
            d.status = HostStatus {
                restart_needed: Some(Restart::Plain(true)),
                updates: Some(vec![Update {
                    group: "docker".into(),
                    package: "docker-ce".into(),
                    installed: "1".into(),
                    available: version.into(),
                }]),
                lists_updated_at: Some(T0 - 86_400),
                failed_units: units.map(|u| u.iter().map(|s| s.to_string()).collect()),
            };
            d
        };
        poll(app, &status(Some(&["a.service"]), "2"), T0);
        let body = one(app)["body"].as_str().unwrap().to_string();
        assert_eq!(body.lines().count(), 3, "{body}");
        poll(app, &status(Some(&["a.service"]), "2"), T0 + 10);
        assert!(waiting(app).is_empty());

        // Over a restart of the control server too.
        let t2 = testing::restarted(&t, Some("http://127.0.0.1:9")).await;
        poll(&t2.app, &status(Some(&["a.service"]), "2"), T0 + 20);
        assert!(waiting(&t2.app).is_empty());

        // Well for a moment (a timer runs it again), or not known: no news.
        poll(app, &status(Some(&[]), "2"), T0 + 30);
        poll(app, &status(Some(&["a.service"]), "2"), T0 + 40);
        poll(app, &status(None, "2"), T0 + 5000);
        poll(app, &status(Some(&["a.service"]), "2"), T0 + 5010);
        assert!(waiting(app).is_empty());
        // Well for long enough, then failed again.
        poll(app, &status(Some(&[]), "2"), T0 + 6000);
        poll(app, &status(Some(&[]), "2"), T0 + 6600);
        poll(app, &status(Some(&["a.service"]), "2"), T0 + 6610);
        assert_eq!(one(app)["body"], "Service failed: a.service");

        poll(app, &status(Some(&["a.service"]), "3"), T0 + 6620);
        assert!(one(app)["body"].as_str().unwrap().contains("docker-ce 3"));
        // Three days without fresh lists.
        poll(app, &status(Some(&["a.service"]), "3"), T0 + 3 * 86_400);
        assert!(one(app)["body"].as_str().unwrap().contains("package lists"));
    }

    #[tokio::test]
    async fn a_failure_stores_nothing() {
        let t = with_rules("http://127.0.0.1:9", &[login_rule(true)]).await;
        let app = &t.app;
        let d = data(vec![login(1, "a", "10.0.0.1", KEY)]);
        let host = observation(
            HostReading::Report(HostReport::Ok(Box::new(d.clone()))),
            true,
            0,
        );
        let seen = Seen {
            machine: "pi",
            name: "Pi",
            url: None,
            host: Some(&host),
            now: T0,
        };
        let cur = app.notify.current();
        let r: Result<()> = app.db.host_tx(|tx| {
            process(tx, &cur, &seen)?;
            anyhow::bail!("the disk is full")
        });
        assert!(r.is_err());
        assert!(app.db.host_positions().unwrap().is_empty());
        assert!(waiting(app).is_empty());
        poll(app, &d, T0);
        assert_eq!(waiting(app).len(), 1, "the next poll brings it again");
    }

    #[tokio::test]
    async fn a_flood_is_bounded() {
        let t = with_rules("http://127.0.0.1:9", &[login_rule(true)]).await;
        let app = &t.app;
        for i in 1..=600u64 {
            let ip = format!("10.0.{}.{}", i / 256, i % 256);
            poll(app, &data(vec![login(i, "a", &ip, KEY)]), T0);
        }
        assert_eq!(app.db.host_logins(None).unwrap().len(), 500);
        let mut n = 0;
        let mut skipped = 0;
        while let Some(m) = app.db.outbox_due(i64::MAX).unwrap() {
            n += 1;
            skipped += m.skipped;
            app.db.outbox_sent(&m).unwrap();
        }
        assert_eq!((n, skipped), (200, 400));
    }

    /// Switchboard is down when the login happens, the control server is
    /// restarted, and only then is Switchboard back.
    #[tokio::test]
    async fn a_login_alert_survives_an_outage_and_a_restart() {
        // An address of its own: on 127.0.0.1, somebody else may have the port by the time it is needed again.
        let [a, b, c] = rand::random::<[u8; 3]>();
        let own = std::net::SocketAddr::from(([127, a, b, c.clamp(2, 250)], 0));
        let listener = tokio::net::TcpListener::bind(own).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        drop(listener);

        let t = with_rules(&url, &[login_rule(true), Kind::HostWatch {}]).await;
        outbox::spawn(t.app.clone());
        let d = data(vec![login(1, "ubuntu", "203.0.113.9", KEY)]);
        poll(&t.app, &d, T0);
        t.app.notify.outbox.notify_one();
        for _ in 0..500 {
            if t.app.db.notify_log(1, true).unwrap()[0].code.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let log = &t.app.db.notify_log(1, true).unwrap()[0];
        assert_eq!(
            (log.status.as_str(), log.code.as_deref()),
            ("pending", Some("unavailable"))
        );
        // Off, so only the new server sends from here on.
        connect(&t.app, false);

        let t2 = testing::restarted(&t, Some(&url)).await;
        connect(&t2.app, true);
        poll(&t2.app, &d, T0 + 10);
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let inbox = testing::serve_switchboard(listener);
        outbox::spawn(t2.app.clone());
        let got = inbox.wait(1).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1["title"], "Unknown login on Raspberry Pi");
        assert!(inbox.quiet().await, "once");
        assert_eq!(t2.app.db.notify_log(1, true).unwrap()[0].status, "sent");
        assert_eq!(t2.app.db.outbox_next().unwrap(), None);
        // And MCP's list doesn't have it.
        assert!(t2.app.db.notify_log(10, false).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_refused_token_keeps_the_alert() {
        let (url, inbox) = testing::switchboard().await;
        let t = with_rules(&url, &[login_rule(true)]).await;
        let app = &t.app;
        let token = |s: &str| {
            app.db
                .set_notify_settings(&NotifySettingsRow {
                    token: Some(s.into()),
                    enabled: true,
                    link: true,
                })
                .unwrap();
            app.notify.reload(&app.db).unwrap();
        };
        token("sb_bad_0123456789");
        outbox::spawn(app.clone());
        poll(app, &data(vec![login(1, "a", "10.0.0.1", KEY)]), T0);
        app.notify.outbox.notify_one();
        assert!(inbox.quiet().await);
        assert!(app.db.outbox_next().unwrap().is_some());
        token("sb_good_0123456789");
        assert_eq!(inbox.wait(1).await.len(), 1, "at once with a new token");
    }

    #[tokio::test]
    async fn a_removed_agent_leaves_no_approvals() {
        let t = with_rules("http://127.0.0.1:9", &[login_rule(true)]).await;
        let app = &t.app;
        poll(app, &data(vec![login(1, "a", "10.0.0.1", KEY)]), T0);
        app.db.approve_login("pi", "a", KEY, "10.0.0.1/32").unwrap();
        app.db.delete_agent("pi").unwrap();
        assert!(app.db.known_logins(None).unwrap().is_empty());
        assert!(app.db.host_logins(None).unwrap().is_empty());
        assert!(app.db.host_positions().unwrap().is_empty());
        assert_eq!(waiting(app).len(), 1, "what waited is still sent");
    }
}
