//! What a collector on the host says about it: logins, waiting updates, a
//! needed restart, failed services. It writes two files to a directory that
//! is mounted read-only (`DRIFTWATCH_HOST_STATE`), described in
//! docs/HOST-ALERTS.md:
//!
//! - `state.json`, replaced whenever something changed.
//! - `beat`, a number that goes up every few seconds while it runs.
//!
//! Both are untrusted: whoever controls the server can write them. Everything
//! is bounded, and text is cleaned both here on the agent and again on the
//! control server ([`HostReport::cleaned`]), since the agent is no more
//! trustworthy than its server. Reasons given for a bad file never quote it.

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "state.json";
const BEAT_FILE: &str = "beat";
const MAX_FILE: u64 = 512 * 1024;
const MAX_EVENTS: usize = 500;
const MAX_ITEMS: usize = 100;
const MAX_FAILED: usize = 20;
/// Characters per string.
const MAX_TEXT: usize = 256;
/// The largest integer JSON readers agree on; also fits SQLite.
const MAX_INT: u64 = (1 << 53) - 1;

/// Stands for a character that was taken out.
pub const REPLACED: char = '\u{FFFD}';
/// Ends a text that was cut.
pub const CUT: char = '…';

/// The answer of `GET /v1/host`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum HostReport {
    /// No `DRIFTWATCH_HOST_STATE`.
    NotSetUp,
    /// It is set, but there is no file.
    Missing,
    Invalid {
        reason: String,
    },
    Ok(Box<HostData>),
    /// From a newer agent.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostData {
    /// `None` if the beat can't be read.
    pub beat: Option<u64>,
    pub log: String,
    pub written_at: i64,
    pub last_seq: u64,
    /// The first event still kept (`last_seq + 1` without any), whether or
    /// not it is in `events`.
    pub oldest_seq: u64,
    /// Those after the position asked for.
    pub events: Vec<Event>,
    pub failed_logins: FailedLogins,
    pub status: HostStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub seq: u64,
    #[serde(default)]
    pub at: i64,
    /// `login` or `console_login`; others are ignored.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub tty: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedLogins {
    /// Only goes up within one `log`.
    pub total: u64,
    #[serde(default)]
    pub recent: Vec<FailedLogin>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedLogin {
    #[serde(default)]
    pub at: i64,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

/// `None` everywhere means the collector couldn't tell.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HostStatus {
    pub restart_needed: Option<Restart>,
    pub updates: Option<Vec<Update>>,
    /// When the package lists were last refreshed.
    pub lists_updated_at: Option<i64>,
    pub failed_units: Option<Vec<String>>,
}

/// `false`, or an object that says more.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Restart {
    Plain(bool),
    Needed {
        #[serde(default)]
        since: Option<i64>,
        #[serde(default)]
        packages: Vec<String>,
    },
}

impl Restart {
    pub fn needed(&self) -> bool {
        !matches!(self, Restart::Plain(false))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    #[serde(default)]
    pub group: String,
    pub package: String,
    #[serde(default)]
    pub installed: String,
    pub available: String,
}

/// `state.json` as written.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateFile {
    version: u32,
    log: String,
    #[serde(default)]
    written_at: i64,
    last_seq: u64,
    #[serde(default)]
    events: Vec<serde_json::Value>,
    #[serde(default)]
    failed_logins: FailedLogins,
    #[serde(default)]
    status: HostStatus,
}

#[derive(Deserialize)]
struct EventHead {
    seq: u64,
    #[serde(rename = "type")]
    kind: String,
}

/// Changes the order in which text is shown, or can't be seen.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
            | '\u{E0000}'..='\u{E007F}')
}

/// Characters are replaced, not dropped: `ub\u{7}untu` must not turn into
/// `ubuntu`, which may be an approved login. A cut text is marked.
fn clean(s: &mut String) {
    if s.chars().any(hidden) {
        *s = s
            .chars()
            .map(|c| if hidden(c) { REPLACED } else { c })
            .collect();
    }
    if let Some((end, _)) = s.char_indices().nth(MAX_TEXT)
        && s.chars().nth(MAX_TEXT + 1).is_some()
    {
        s.truncate(end);
        s.push(CUT);
    }
}

fn clean_opt(s: &mut Option<String>) {
    if let Some(s) = s {
        clean(s);
    }
}

impl HostData {
    /// Bounded and cleaned, or why it can't be used.
    fn checked(mut self) -> Result<HostData, &'static str> {
        if !(1..=64).contains(&self.log.len())
            || !self
                .log
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("its log id isn't 1 to 64 letters, digits, - or _");
        }
        if self.last_seq > MAX_INT || self.failed_logins.total > MAX_INT {
            return Err("a number in it is too large");
        }
        if self.events.len() > MAX_EVENTS {
            return Err("it has too many events");
        }
        if self.events.windows(2).any(|w| w[0].seq >= w[1].seq)
            || self.events.last().is_some_and(|e| e.seq > self.last_seq)
            || self.oldest_seq > self.last_seq + 1
        {
            return Err("its events are out of order");
        }
        for e in &mut self.events {
            clean(&mut e.kind);
            for s in [
                &mut e.user,
                &mut e.source,
                &mut e.method,
                &mut e.key,
                &mut e.tty,
            ] {
                clean_opt(s);
            }
        }
        // The newest are last.
        let recent = &mut self.failed_logins.recent;
        recent.drain(..recent.len().saturating_sub(MAX_FAILED));
        for f in recent {
            clean_opt(&mut f.user);
            clean_opt(&mut f.source);
        }
        if let Some(Restart::Needed { packages, .. }) = &mut self.status.restart_needed {
            packages.truncate(MAX_ITEMS);
            packages.iter_mut().for_each(clean);
        }
        if let Some(updates) = &mut self.status.updates {
            updates.truncate(MAX_ITEMS);
            for u in updates {
                for s in [
                    &mut u.group,
                    &mut u.package,
                    &mut u.installed,
                    &mut u.available,
                ] {
                    clean(s);
                }
            }
        }
        if let Some(units) = &mut self.status.failed_units {
            units.truncate(MAX_ITEMS);
            units.iter_mut().for_each(clean);
        }
        Ok(self)
    }
}

impl HostReport {
    fn invalid(reason: &str) -> HostReport {
        HostReport::Invalid {
            reason: reason.into(),
        }
    }

    /// Checked again on the control server.
    pub fn cleaned(self) -> HostReport {
        match self {
            HostReport::Ok(d) => match d.checked() {
                Ok(d) => HostReport::Ok(Box::new(d)),
                Err(e) => HostReport::invalid(e),
            },
            HostReport::Invalid { mut reason } => {
                clean(&mut reason);
                HostReport::Invalid { reason }
            }
            other => other,
        }
    }
}

fn parse(json: &[u8]) -> Result<HostData, &'static str> {
    const SHAPE: &str = "it isn't JSON in the expected format";
    let f: StateFile = serde_json::from_slice(json).map_err(|_| SHAPE)?;
    if f.version != 1 {
        return Err("its version isn't 1");
    }
    if f.events.len() > MAX_EVENTS {
        return Err("it has too many events");
    }
    let mut events = Vec::with_capacity(f.events.len());
    for v in f.events {
        let head = EventHead::deserialize(&v).map_err(|_| SHAPE)?;
        // Of an unknown type only the number counts: its fields may differ.
        events.push(match head.kind.as_str() {
            "login" | "console_login" => serde_json::from_value(v).map_err(|_| SHAPE)?,
            _ => Event {
                seq: head.seq,
                kind: head.kind,
                ..Default::default()
            },
        });
    }
    if f.last_seq > MAX_INT {
        return Err("a number in it is too large");
    }
    HostData {
        beat: None,
        log: f.log,
        written_at: f.written_at,
        last_seq: f.last_seq,
        oldest_seq: events.first().map_or(f.last_seq + 1, |e| e.seq),
        events,
        failed_logins: f.failed_logins,
        status: f.status,
    }
    .checked()
}

/// Reads a regular file: not a link, and never waiting for a pipe's writer.
fn read_file(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut out = Vec::new();
    f.take(max + 1).read_to_end(&mut out)?;
    Ok(out)
}

/// What the collector says, with the events after `after` (a log id and a
/// sequence number) or, if that isn't a place in this log, all of them.
fn read_sync(dir: &Path, after: Option<(&str, u64)>) -> HostReport {
    let json = match read_file(&dir.join(STATE_FILE), MAX_FILE) {
        Ok(j) => j,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HostReport::Missing,
        Err(_) => return HostReport::invalid("it can't be read"),
    };
    if json.len() as u64 > MAX_FILE {
        return HostReport::invalid("it is too large");
    }
    let mut data = match parse(&json) {
        Ok(d) => d,
        Err(e) => return HostReport::invalid(e),
    };
    if let Some((log, seq)) = after
        && log == data.log
        && seq <= data.last_seq
    {
        data.events.retain(|e| e.seq > seq);
    }
    data.beat = read_file(&dir.join(BEAT_FILE), 32)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.trim().parse().ok())
        .filter(|b| *b <= MAX_INT);
    HostReport::Ok(Box::new(data))
}

pub async fn read(dir: Option<PathBuf>, after: Option<(String, u64)>) -> HostReport {
    let Some(dir) = dir else {
        return HostReport::NotSetUp;
    };
    tokio::task::spawn_blocking(move || {
        read_sync(&dir, after.as_ref().map(|(l, s)| (l.as_str(), *s)))
    })
    .await
    .unwrap_or_else(|_| HostReport::invalid("it can't be read"))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn state() -> Value {
        json!({
            "version": 1, "log": "abc", "writtenAt": 100, "lastSeq": 3, "cursor": "s=1",
            "events": [
                {"seq": 1, "at": 90, "type": "login", "user": "ubuntu", "source": "100.64.0.1",
                 "method": "publickey", "key": "SHA256:x", "new": {"a": 1}},
                // From a newer collector, with a field of another type.
                {"seq": 2, "type": "sudo", "user": ["root"]},
                {"seq": 3, "at": 95, "type": "console_login", "user": "ubuntu", "tty": "ttyS0"},
            ],
            "failedLogins": {"total": 7, "recent": [{"at": 1, "user": "root", "source": "203.0.113.9"}]},
            "status": {
                "restartNeeded": {"since": 5, "packages": ["linux"]},
                "updates": [{"group": "docker", "package": "docker-ce", "installed": "1", "available": "2"}],
                "listsUpdatedAt": 50, "failedUnits": ["x.service"],
            },
        })
    }

    fn parsed(v: &Value) -> Result<HostData, &'static str> {
        parse(&serde_json::to_vec(v).unwrap())
    }

    #[test]
    fn a_good_file() {
        let d = parsed(&state()).unwrap();
        assert_eq!((d.last_seq, d.oldest_seq, d.events.len()), (3, 1, 3));
        assert_eq!(d.events[0].key.as_deref(), Some("SHA256:x"));
        assert_eq!(d.events[1].user, None);
        assert!(d.status.restart_needed.as_ref().unwrap().needed());

        let d = parsed(&json!({"version": 1, "log": "a", "lastSeq": 9,
            "status": {"restartNeeded": false, "failedUnits": []}}))
        .unwrap();
        assert_eq!(d.oldest_seq, 10);
        assert!(!d.status.restart_needed.unwrap().needed());
        assert_eq!(d.status.updates, None, "not known");
        assert_eq!(d.status.failed_units, Some(vec![]), "none");
    }

    #[test]
    fn hostile_files() {
        for bad in [
            &b""[..],
            b"null",
            b"[]",
            b"\xff\xfe",
            b"{\"version\":1}",
            &b"[".repeat(400_000),
        ] {
            assert!(parse(bad).is_err());
        }
        let change = |path: &str, v: Value| {
            let mut s = state();
            *s.pointer_mut(path).unwrap() = v;
            parsed(&s)
        };
        assert!(change("/version", json!(2)).is_err());
        assert!(change("/log", json!("a\nb")).is_err());
        assert!(change("/log", json!("a".repeat(65))).is_err());
        assert!(change("/lastSeq", json!(2)).is_err(), "before its events");
        assert!(change("/lastSeq", json!(-1)).is_err());
        assert!(change("/lastSeq", json!(u64::MAX)).is_err());
        assert!(change("/events/1/seq", json!(1)).is_err(), "twice");
        assert!(change("/failedLogins/total", json!(u64::MAX)).is_err());
        assert!(change("/events/0/user", json!(5)).is_err());
        let many: Vec<Value> = (1..=501)
            .map(|i| json!({"seq": i, "type": "login"}))
            .collect();
        assert!(change("/events", json!(many)).is_err());
        let units = vec!["u"; 5000];
        let d = change("/status/failedUnits", json!(units)).unwrap();
        assert_eq!(d.status.failed_units.unwrap().len(), MAX_ITEMS);
    }

    #[test]
    fn text_is_cleaned_but_stays_different() {
        let user = |u: &str| {
            let mut s = state();
            s["events"][0]["user"] = json!(u);
            parsed(&s).unwrap().events[0].user.clone().unwrap()
        };
        assert_eq!(user("ub\u{7}untu"), "ub\u{FFFD}untu");
        assert_eq!(user("root\u{202E}\n"), "root\u{FFFD}\u{FFFD}");
        let long = user(&"å".repeat(5000));
        assert!(long.ends_with(CUT) && long.chars().count() == MAX_TEXT + 1);
        // Cleaning twice (agent, then control server) changes nothing more.
        let mut again = long.clone();
        clean(&mut again);
        assert_eq!(again, long);
    }

    #[test]
    fn reading() {
        let dir = std::env::temp_dir().join(format!("driftwatch-host-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read_sync(&dir, None), HostReport::Missing);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_sync(&dir, None), HostReport::Missing);
        let path = dir.join(STATE_FILE);
        std::fs::write(&path, state().to_string()).unwrap();

        let data = |after| match read_sync(&dir, after) {
            HostReport::Ok(d) => *d,
            r => panic!("{r:?}"),
        };
        assert_eq!(data(None).beat, None, "no beat file");
        std::fs::write(dir.join(BEAT_FILE), "42\n").unwrap();
        assert_eq!(data(None).beat, Some(42));
        std::fs::write(dir.join(BEAT_FILE), "9".repeat(100)).unwrap();
        assert_eq!(data(None).beat, None);

        let d = data(Some(("abc", 2)));
        assert_eq!((d.events.len(), d.oldest_seq), (1, 1));
        assert_eq!(data(Some(("abc", 3))).events.len(), 0);
        assert_eq!(data(Some(("other", 2))).events.len(), 3, "another log");
        assert_eq!(data(Some(("abc", 9))).events.len(), 3, "it went back");

        std::fs::write(&path, vec![b' '; MAX_FILE as usize + 1]).unwrap();
        assert!(matches!(read_sync(&dir, None), HostReport::Invalid { .. }));
        // A link could point at another file in the container.
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(dir.join(BEAT_FILE), &path).unwrap();
        assert!(matches!(read_sync(&dir, None), HostReport::Invalid { .. }));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(read_sync(&dir, None), HostReport::Invalid { .. }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn json_shape() {
        let r: HostReport = serde_json::from_str(r#"{"state":"somethingNew","x":1}"#).unwrap();
        assert_eq!(r, HostReport::Unknown);
        assert_eq!(
            serde_json::to_value(HostReport::NotSetUp).unwrap(),
            json!({"state": "notSetUp"})
        );
        let ok = HostReport::Ok(Box::new(parsed(&state()).unwrap()));
        let back: HostReport = serde_json::from_slice(&serde_json::to_vec(&ok).unwrap()).unwrap();
        assert_eq!(back.cleaned(), ok);
    }
}
