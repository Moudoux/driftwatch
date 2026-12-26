//! Notification rules: what to be told about, on which machines and
//! containers, and how loudly.
//!
//! A rule is stored as JSON ([`RuleSpec`]) in `notify_rules.spec`. One that
//! no longer parses (say, written by a newer release) never fires, and the
//! settings page shows it as unreadable.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::filter::{self, FilterSpec, LineFilter};

pub const MAX_RULES: i64 = 100;
const MAX_NAME: usize = 64;
const MAX_MACHINES: usize = 100;
const MAX_CONTAINERS: usize = 50;
pub const MIN_COOLDOWN: u32 = 10;
const MAX_SECS: u32 = 7 * 86_400;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuleSpec {
    pub name: String,
    pub enabled: bool,
    /// Switchboard's 1 (noise) to 5 (urgent).
    pub priority: u8,
    /// Machine ids; `None` for every machine, including ones added later.
    pub machines: Option<Vec<String>>,
    /// Container name patterns (`*`, `?`); `None` for every container. Not
    /// used by machine and host rules.
    pub containers: Option<Vec<String>>,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Kind {
    /// The control server can't reach the machine (or its Docker).
    MachineOffline {
        /// How long it must stay unreachable first, so a blip says nothing.
        after_secs: u32,
        /// Also say when it is back.
        recovery: bool,
    },
    /// A container's state changed for the worse.
    Container {
        /// It stopped (exited or died).
        stopped: bool,
        /// With `stopped`: only when the exit code isn't 0 or 143 (a clean
        /// stop, as from `docker stop`).
        only_failures: bool,
        /// Its health check started failing.
        unhealthy: bool,
        /// Docker is restarting it, or it restarted since the last look.
        restarting: bool,
        /// Also say when it runs (healthily) again.
        recovery: bool,
    },
    /// A container was replaced by one that runs another image
    /// (`super::images`).
    ContainerUpdated {},
    /// A log line matched.
    Log {
        filter: FilterSpec,
        /// After a notification, further matches of the same container are
        /// counted for this long and sent as one.
        cooldown_secs: u32,
        /// Put the line itself in the notification. Off: only that one matched.
        include_line: bool,
        /// Wait a little with each match, and leave it out if another
        /// container on the machine was replaced around then. Rules stored
        /// before this existed have it on.
        #[serde(default = "on")]
        quiet_during_upgrades: bool,
    },
    // The rest are about what the machine's collector says (`super::host`).
    /// An SSH login that isn't approved, or any login on the console.
    HostLogin {
        /// More of the same login are counted for this long and sent as one.
        cooldown_secs: u32,
        /// Put the address and key in the notification.
        include_details: bool,
    },
    /// The collector stopped or is gone, or its history was reset.
    HostWatch {},
    /// Attempts to log in that failed.
    HostFailedLogins {
        cooldown_secs: u32,
        /// Put the latest user names and addresses in the notification.
        include_details: bool,
    },
    /// Something to do on the machine; each is said once.
    HostAttention {
        restart: bool,
        updates: bool,
        /// Services that failed.
        units: bool,
        /// The package lists are more than 3 days old.
        lists: bool,
    },
}

fn on() -> bool {
    true
}

impl Kind {
    pub fn is_host(&self) -> bool {
        matches!(
            self,
            Kind::HostLogin { .. }
                | Kind::HostWatch {}
                | Kind::HostFailedLogins { .. }
                | Kind::HostAttention { .. }
        )
    }
}

fn check_cooldown(secs: u32) -> Result<()> {
    if !(MIN_COOLDOWN..=MAX_SECS).contains(&secs) {
        bail!("the quiet time must be between {MIN_COOLDOWN} seconds and a week");
    }
    Ok(())
}

/// A rule that parsed, ready to use.
#[derive(Debug, Clone)]
pub struct Rule {
    pub id: i64,
    pub spec: RuleSpec,
    /// For log rules.
    pub filter: Option<LineFilter>,
}

impl Rule {
    pub fn compile(id: i64, spec: RuleSpec) -> Result<Rule> {
        let filter = match &spec.kind {
            Kind::Log { filter, .. } => Some(LineFilter::new(filter)?),
            _ => None,
        };
        Ok(Rule { id, spec, filter })
    }

    pub fn covers_machine(&self, id: &str) -> bool {
        self.spec
            .machines
            .as_ref()
            .is_none_or(|m| m.iter().any(|x| x == id))
    }

    pub fn covers_container(&self, name: &str) -> bool {
        filter::in_scope(self.spec.containers.as_deref(), name)
    }
}

fn clean_list(
    list: Option<Vec<String>>,
    max: usize,
    what: &str,
    ok: impl Fn(&str) -> Result<()>,
) -> Result<Option<Vec<String>>> {
    let Some(mut list) = list else {
        return Ok(None);
    };
    for x in &mut list {
        *x = x.trim().to_string();
    }
    list.sort_unstable();
    list.dedup();
    if list.is_empty() {
        bail!("choose at least one {what}, or all of them");
    }
    if list.len() > max {
        bail!("a rule can name at most {max} {what}s");
    }
    for x in &list {
        ok(x)?;
    }
    Ok(Some(list))
}

impl RuleSpec {
    /// Checked and normalised. `machines` are the ids that exist.
    pub fn validate(mut self, machines: &[String]) -> Result<RuleSpec> {
        self.name = self.name.trim().to_string();
        if self.name.is_empty()
            || self.name.chars().count() > MAX_NAME
            || self.name.chars().any(char::is_control)
        {
            bail!("give the rule a name of 1 to {MAX_NAME} characters");
        }
        if !(1..=5).contains(&self.priority) {
            bail!("the priority must be 1 to 5");
        }
        self.machines = clean_list(self.machines, MAX_MACHINES, "machine", |m| {
            if machines.iter().any(|x| x == m) {
                Ok(())
            } else {
                bail!("unknown machine: {m}")
            }
        })?;
        self.containers = clean_list(self.containers, MAX_CONTAINERS, "container", |c| {
            if filter::valid_glob(c) {
                Ok(())
            } else {
                bail!(
                    "container patterns may only hold letters, digits, _ . - and the wildcards * ?"
                )
            }
        })?;
        match &mut self.kind {
            Kind::MachineOffline { after_secs, .. } => {
                self.containers = None;
                if *after_secs > MAX_SECS {
                    bail!("wait at most a week before saying a machine is offline");
                }
            }
            Kind::Container {
                stopped,
                only_failures,
                unhealthy,
                restarting,
                ..
            } => {
                if !(*stopped || *unhealthy || *restarting) {
                    bail!("choose what to be told about: stopped, unhealthy or restarting");
                }
                if !*stopped {
                    *only_failures = false;
                }
            }
            Kind::Log {
                filter,
                cooldown_secs,
                ..
            } => {
                if filter.pattern.trim().is_empty() {
                    bail!("give the text or pattern to look for");
                }
                filter.validate()?;
                check_cooldown(*cooldown_secs)?;
            }
            Kind::ContainerUpdated {} => {}
            Kind::HostLogin { cooldown_secs, .. }
            | Kind::HostFailedLogins { cooldown_secs, .. } => {
                self.containers = None;
                check_cooldown(*cooldown_secs)?;
            }
            Kind::HostWatch {} => self.containers = None,
            Kind::HostAttention {
                restart,
                updates,
                units,
                lists,
            } => {
                self.containers = None;
                if !(*restart || *updates || *units || *lists) {
                    bail!(
                        "choose what to be told about: a restart, updates, services or old package lists"
                    );
                }
            }
        }
        Ok(self)
    }
}

// ---- reading Docker's container status ----
// `/containers/json` gives a human status, such as "Up 3 hours (unhealthy)",
// "Exited (1) 2 minutes ago" or "Restarting (1) 1 second ago" (Docker 29,
// checked against a real daemon).

/// The exit code in "Exited (137) 5 minutes ago" or "Restarting (1) …".
pub fn exit_code(status: &str) -> Option<i32> {
    let rest = status
        .strip_prefix("Exited (")
        .or_else(|| status.strip_prefix("Restarting ("))?;
    rest.split_once(')')?.0.trim().parse().ok()
}

/// A failure, not a clean stop: anything but 0 and 143 (SIGTERM, as sent by
/// `docker stop`). 137 counts: it is SIGKILL, also what the kernel's
/// out-of-memory killer sends.
pub fn is_failure(code: Option<i32>) -> bool {
    !matches!(code, Some(0) | Some(143))
}

pub fn is_unhealthy(status: &str) -> bool {
    status.ends_with("(unhealthy)")
}

/// Roughly how long it has been up, from "Up 3 hours", rounded down as
/// Docker rounds it, or `None` if it isn't up.
pub fn uptime_secs(status: &str) -> Option<u64> {
    let rest = status.strip_prefix("Up ")?;
    let rest = rest.split(" (").next().unwrap_or(rest).trim();
    if rest.starts_with("Less than a second") {
        return Some(0);
    }
    let (n, unit) = match rest.split_once(' ') {
        Some(("About", unit)) => (1, unit.trim_start_matches("a ").trim_start_matches("an ")),
        Some((n, unit)) => (n.parse::<u64>().ok()?, unit),
        None => return None,
    };
    let unit = unit.trim_end_matches('s');
    let secs = match unit {
        "second" => 1,
        "minute" => 60,
        "hour" => 3600,
        "day" => 86_400,
        "week" => 7 * 86_400,
        "month" => 30 * 86_400,
        "year" => 365 * 86_400,
        _ => return None,
    };
    Some(n * secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_rule() -> RuleSpec {
        RuleSpec {
            name: " Errors ".into(),
            enabled: true,
            priority: 4,
            machines: Some(vec!["pi".into(), "pi".into()]),
            containers: Some(vec!["cashpulse*".into()]),
            kind: Kind::Log {
                filter: FilterSpec {
                    pattern: "error".into(),
                    ..Default::default()
                },
                cooldown_secs: 300,
                include_line: true,
                quiet_during_upgrades: true,
            },
        }
    }

    #[test]
    fn validation() {
        let known = ["pi".to_string(), "local".to_string()];
        let r = log_rule().validate(&known).unwrap();
        assert_eq!(r.name, "Errors");
        assert_eq!(r.machines.as_deref(), Some(&["pi".to_string()][..]));

        let mut bad = log_rule();
        bad.machines = Some(vec!["nas".into()]);
        assert!(bad.validate(&known).is_err(), "unknown machine");
        let mut bad = log_rule();
        bad.machines = Some(vec![]);
        assert!(bad.validate(&known).is_err(), "empty list");
        let mut bad = log_rule();
        bad.containers = Some(vec!["a b".into()]);
        assert!(bad.validate(&known).is_err(), "bad pattern");
        let mut bad = log_rule();
        bad.priority = 6;
        assert!(bad.validate(&known).is_err());
        let mut bad = log_rule();
        bad.kind = Kind::Log {
            filter: FilterSpec::default(),
            cooldown_secs: 300,
            include_line: true,
            quiet_during_upgrades: true,
        };
        assert!(bad.validate(&known).is_err(), "no pattern");
        let mut bad = log_rule();
        bad.kind = Kind::Log {
            filter: FilterSpec {
                pattern: "x".into(),
                ..Default::default()
            },
            cooldown_secs: 0,
            include_line: true,
            quiet_during_upgrades: true,
        };
        assert!(bad.validate(&known).is_err(), "no quiet time");

        let mut nothing = log_rule();
        nothing.kind = Kind::Container {
            stopped: false,
            only_failures: true,
            unhealthy: false,
            restarting: false,
            recovery: true,
        };
        assert!(nothing.validate(&known).is_err());

        let mut offline = log_rule();
        offline.kind = Kind::MachineOffline {
            after_secs: 60,
            recovery: true,
        };
        assert_eq!(offline.validate(&known).unwrap().containers, None);
    }

    #[test]
    fn host_rules() {
        let parse = |kind: &str| {
            let mut r = log_rule();
            r.machines = None;
            r.kind = serde_json::from_str(kind).unwrap();
            r.validate(&[])
        };
        let ok = parse(r#"{"type":"hostWatch"}"#).unwrap();
        assert!(ok.kind.is_host());
        assert_eq!(ok.containers, None);
        assert_eq!(
            serde_json::to_value(&ok.kind).unwrap(),
            serde_json::json!({"type": "hostWatch"})
        );
        for t in ["hostLogin", "hostFailedLogins"] {
            let k =
                |secs| format!(r#"{{"type":"{t}","cooldownSecs":{secs},"includeDetails":true}}"#);
            assert!(parse(&k(3600)).is_ok());
            assert!(parse(&k(1)).is_err());
        }
        let k = |on| {
            format!(
                r#"{{"type":"hostAttention","restart":{on},"updates":false,"units":false,"lists":false}}"#
            )
        };
        assert!(parse(&k(true)).is_ok());
        assert!(parse(&k(false)).is_err());
    }

    #[test]
    fn json_shape() {
        let v = serde_json::to_value(log_rule()).unwrap();
        assert_eq!(v["kind"]["type"], "log");
        assert_eq!(v["kind"]["cooldownSecs"], 300);
        assert_eq!(v["kind"]["filter"]["caseSensitive"], false);
        assert_eq!(v["kind"]["filter"]["streams"], "any");
        assert_eq!(v["kind"]["quietDuringUpgrades"], true);
        let back: RuleSpec = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(back, log_rule());
        // As releases before the option stored it.
        let mut old = v;
        let kind = old["kind"].as_object_mut().unwrap();
        kind.remove("quietDuringUpgrades");
        let old: RuleSpec = serde_json::from_value(old).unwrap();
        assert_eq!(old, log_rule());
        let offline: RuleSpec = serde_json::from_str(
            r#"{"name":"x","enabled":true,"priority":5,"machines":null,"containers":null,
                "kind":{"type":"machineOffline","afterSecs":60,"recovery":true}}"#,
        )
        .unwrap();
        assert!(matches!(
            offline.kind,
            Kind::MachineOffline {
                after_secs: 60,
                recovery: true
            }
        ));
    }

    #[test]
    fn statuses() {
        assert_eq!(exit_code("Exited (137) 8 seconds ago"), Some(137));
        assert_eq!(exit_code("Restarting (1) 1 second ago"), Some(1));
        assert_eq!(exit_code("Up 3 hours"), None);
        assert!(is_failure(Some(1)) && is_failure(Some(137)) && is_failure(None));
        assert!(!is_failure(Some(0)) && !is_failure(Some(143)));
        assert!(is_unhealthy("Up 9 seconds (unhealthy)"));
        assert!(!is_unhealthy("Up 9 seconds (healthy)"));
        assert!(!is_unhealthy("Up 9 seconds (health: starting)"));
        for (s, want) in [
            ("Up Less than a second", Some(0)),
            ("Up 9 seconds (unhealthy)", Some(9)),
            ("Up About a minute", Some(60)),
            ("Up 3 minutes", Some(180)),
            ("Up About an hour (healthy)", Some(3600)),
            ("Up 2 hours", Some(7200)),
            ("Up 3 days", Some(3 * 86_400)),
            ("Exited (0) 2 minutes ago", None),
            ("Created", None),
        ] {
            assert_eq!(uptime_secs(s), want, "{s}");
        }
    }
}
