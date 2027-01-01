//! SQLite storage for the control server: CA, agents, passkeys, linked OIDC
//! identities, sessions, invites, notification settings and rules, MCP
//! keys, jobs and the machines' usage history. Queries are tiny, so a mutex-guarded
//! connection is plenty.
//!
//! The schema only ever grows with `CREATE TABLE IF NOT EXISTS`, so opening an
//! older database adds the new tables and leaves existing rows untouched.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::power::{Control, Phase, PowerView};
use super::usage::HistoryPoint;

pub mod host;
pub mod jobs;

pub struct Db(Mutex<Connection>);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRow {
    pub id: String,
    pub name: String,
    pub address: String,
    pub port: u16,
    pub fingerprint: String,
    pub created_at: i64,
    pub cert_issued_at: i64,
}

#[derive(Debug, Clone)]
pub struct PasskeyRow {
    pub id: Vec<u8>,
    pub name: String,
    /// COSE public key; set only for passkeys registered before webauthn-rs.
    pub public_key: Vec<u8>,
    /// The counter of the last sign-in. webauthn-rs keeps its own in
    /// `credential`; this one is what a passkey from before webauthn-rs
    /// starts from.
    pub sign_count: u32,
    /// webauthn-rs's `Passkey` as JSON, once registered or converted.
    pub credential: Option<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct IdentityRow {
    pub id: i64,
    pub issuer: String,
    pub subject: String,
    pub name: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

/// Who a session belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    Passkey(Vec<u8>),
    Identity(i64),
}

pub fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS agents (
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL,
    address        TEXT NOT NULL,
    port           INTEGER NOT NULL,
    fingerprint    TEXT NOT NULL,
    created_at     INTEGER NOT NULL,
    cert_issued_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS passkeys (
    id           BLOB PRIMARY KEY,
    name         TEXT NOT NULL,
    public_key   BLOB NOT NULL,
    sign_count   INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER
);
CREATE TABLE IF NOT EXISTS sessions (
    token_hash BLOB PRIMARY KEY,
    passkey_id BLOB NOT NULL REFERENCES passkeys(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS invites (
    token_hash BLOB PRIMARY KEY,
    expires_at INTEGER NOT NULL
);
-- OpenID Connect identities linked to the owner, keyed by (issuer, sub).
CREATE TABLE IF NOT EXISTS oidc_identities (
    id           INTEGER PRIMARY KEY,
    issuer       TEXT NOT NULL,
    subject      TEXT NOT NULL,
    name         TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER,
    UNIQUE (issuer, subject)
);
-- webauthn-rs's Passkey (JSON, public key only) for each passkey. Passkeys
-- registered before webauthn-rs have no row here until their first sign-in
-- converts them; `passkeys.public_key` holds their COSE key.
CREATE TABLE IF NOT EXISTS passkey_credentials (
    passkey_id BLOB PRIMARY KEY REFERENCES passkeys(id) ON DELETE CASCADE,
    passkey    TEXT NOT NULL
);
-- Sessions started through single sign-on. Kept apart from `sessions`, whose
-- passkey_id column is NOT NULL, so that table needs no migration.
CREATE TABLE IF NOT EXISTS oidc_sessions (
    token_hash  BLOB PRIMARY KEY,
    identity_id INTEGER NOT NULL REFERENCES oidc_identities(id) ON DELETE CASCADE,
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL
);
-- Notifications through Switchboard, one set for the whole account. The
-- address is DRIFTWATCH_SWITCHBOARD_URL; the source token is only ever sent
-- to it, never back to the browser.
CREATE TABLE IF NOT EXISTS notify_settings (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    token      TEXT,
    enabled    INTEGER NOT NULL,
    link       INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
-- One rule each: notify::rules::RuleSpec as JSON.
CREATE TABLE IF NOT EXISTS notify_rules (
    id         INTEGER PRIMARY KEY,
    spec       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
-- What was sent, newest kept. status: pending | sent | failed.
CREATE TABLE IF NOT EXISTS notify_log (
    id       INTEGER PRIMARY KEY,
    at       INTEGER NOT NULL,
    rule_id  INTEGER,
    title    TEXT NOT NULL,
    body     TEXT NOT NULL,
    priority INTEGER NOT NULL,
    status   TEXT NOT NULL,
    code     TEXT
);
-- Notifications in notify_log that the sender isn't done with, so a restart
-- doesn't lose them. message: as it is sent (JSON). Host alerts have notify_outbox.
CREATE TABLE IF NOT EXISTS notify_queue (
    log_id  INTEGER PRIMARY KEY,
    message TEXT NOT NULL
);
-- The image each container was last seen with (notify::images), as JSON.
CREATE TABLE IF NOT EXISTS container_images (
    machine TEXT NOT NULL,
    name    TEXT NOT NULL,
    seen    TEXT NOT NULL,
    PRIMARY KEY (machine, name)
) WITHOUT ROWID;
-- MCP keys for AI agents: only the SHA-256 of the key is stored, and each
-- expires. permissions: mcp::keys::Permissions as JSON.
CREATE TABLE IF NOT EXISTS mcp_keys (
    id           INTEGER PRIMARY KEY,
    name         TEXT NOT NULL,
    token_hash   BLOB NOT NULL UNIQUE,
    hint         TEXT NOT NULL,
    permissions  TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    last_used_at INTEGER
);
-- One row per tool call, kept 30 days.
CREATE TABLE IF NOT EXISTS mcp_audit (
    id      INTEGER PRIMARY KEY,
    key_id  INTEGER NOT NULL REFERENCES mcp_keys(id) ON DELETE CASCADE,
    at      INTEGER NOT NULL,
    tool    TEXT NOT NULL,
    ok      INTEGER NOT NULL,
    summary TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS mcp_audit_key ON mcp_audit(key_id, id);
-- The machines' own usage, one row a minute each, kept
-- DRIFTWATCH_USAGE_HISTORY_DAYS. cpu: percent; rates: bytes per second.
CREATE TABLE IF NOT EXISTS usage_history (
    machine   TEXT NOT NULL,
    at        INTEGER NOT NULL,
    cpu       REAL,
    mem_used  INTEGER,
    mem_total INTEGER,
    rx_rate   INTEGER,
    tx_rate   INTEGER,
    PRIMARY KEY (machine, at)
) WITHOUT ROWID;
-- Host alerts (notify::host). How far each machine's events were handled; a
-- row also means that the machine has had host data.
CREATE TABLE IF NOT EXISTS host_position (
    machine      TEXT PRIMARY KEY,
    log          TEXT NOT NULL,
    seq          INTEGER NOT NULL,
    failed_total INTEGER NOT NULL,
    first_at     INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);
-- Logins seen, one row per combination. '' is "not given" and never matches
-- an approval. kind: ssh | console; source: an address, or the console's tty.
CREATE TABLE IF NOT EXISTS host_logins (
    id       INTEGER PRIMARY KEY,
    machine  TEXT NOT NULL,
    kind     TEXT NOT NULL,
    user     TEXT NOT NULL,
    key      TEXT NOT NULL,
    source   TEXT NOT NULL,
    method   TEXT NOT NULL,
    first_at INTEGER NOT NULL,
    last_at  INTEGER NOT NULL,
    count    INTEGER NOT NULL,
    UNIQUE (machine, kind, user, key, source, method)
);
-- Approved SSH logins; source is a network (CIDR).
CREATE TABLE IF NOT EXISTS host_known_logins (
    id         INTEGER PRIMARY KEY,
    machine    TEXT NOT NULL,
    user       TEXT NOT NULL,
    key        TEXT NOT NULL,
    source     TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE (machine, user, key, source)
);
-- What each rule has said about a machine, so a restart doesn't repeat it,
-- and what its quiet time holds back.
CREATE TABLE IF NOT EXISTS host_alerts (
    rule_id INTEGER NOT NULL,
    machine TEXT NOT NULL,
    subject TEXT NOT NULL,
    since   INTEGER NOT NULL,
    last_at INTEGER NOT NULL,
    pending INTEGER NOT NULL,
    PRIMARY KEY (rule_id, machine, subject)
) WITHOUT ROWID;
-- Host alerts Switchboard hasn't taken yet. message: as it is sent (JSON).
CREATE TABLE IF NOT EXISTS notify_outbox (
    id         INTEGER PRIMARY KEY,
    machine    TEXT NOT NULL,
    rule_id    INTEGER NOT NULL,
    log_id     INTEGER,
    message    TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    attempts   INTEGER NOT NULL,
    next_at    INTEGER NOT NULL,
    skipped    INTEGER NOT NULL
);
-- How to turn a machine on and off. control: power::Control as JSON, with its
-- credentials, which never go back to the browser. phase: power::Phase.
CREATE TABLE IF NOT EXISTS machine_power (
    machine  TEXT PRIMARY KEY,
    control  TEXT NOT NULL,
    phase    TEXT,
    phase_at INTEGER
);
-- Which notify_log rows are host alerts: the MCP tools leave those out.
CREATE TABLE IF NOT EXISTS notify_log_host (
    log_id INTEGER PRIMARY KEY
);
-- Keys that may submit jobs, like mcp_keys. AUTOINCREMENT: a new key never
-- gets the id of a deleted one, and with it that one's jobs.
CREATE TABLE IF NOT EXISTS job_keys (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    name         TEXT NOT NULL,
    token_hash   BLOB NOT NULL UNIQUE,
    hint         TEXT NOT NULL,
    permissions  TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    last_used_at INTEGER
);
-- settings: jobs::MachineSettings as JSON. turned_on_at: when a job turned the
-- machine on, unless somebody has pressed in the UI since. It may be off again.
CREATE TABLE IF NOT EXISTS job_machines (
    machine      TEXT PRIMARY KEY,
    settings     TEXT NOT NULL,
    turned_on_at INTEGER
);
-- Machines that a job turned on and that weren't seen online since. As long as
-- there is a row, no job turns the machine on. job: NULL if it was a press in
-- the UI that may not have worked.
CREATE TABLE IF NOT EXISTS job_starts (
    machine TEXT PRIMARY KEY,
    job     TEXT,
    at      INTEGER NOT NULL
);
-- Machines that Driftwatch turned off after their jobs, or tried to. Counts
-- only for the start at turned_on_at, as in job_machines: a machine is turned
-- off once at most for each time that a job turned it on.
CREATE TABLE IF NOT EXISTS job_stops (
    machine      TEXT PRIMARY KEY,
    turned_on_at INTEGER NOT NULL,
    at           INTEGER NOT NULL
);
-- Jobs, kept 30 days. spec: what the submitter asked for, with the names of
-- its variables but never their values, and without the arguments once the
-- agent has them. outcome: how it ends, stored before anything is removed.
-- spec.got: the CPUs, memory and run time that it got when it started.
-- spec.pressedAt: when it turned its machine on.
-- removed: nothing of it is left on the worker.
CREATE TABLE IF NOT EXISTS jobs (
    id          TEXT PRIMARY KEY,
    key_id      INTEGER NOT NULL,
    key_name    TEXT NOT NULL,
    machine     TEXT NOT NULL,
    spec        TEXT NOT NULL,
    image_id    TEXT,
    state       TEXT NOT NULL,
    outcome     TEXT,
    port        INTEGER,
    export_path TEXT,
    resume_hash BLOB NOT NULL,
    agent_hash  BLOB,
    created_at  INTEGER NOT NULL,
    started_at  INTEGER,
    ended_at    INTEGER,
    removed     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS jobs_open ON jobs(removed, created_at);
CREATE INDEX IF NOT EXISTS jobs_ended ON jobs(ended_at);
-- The end of each job's log, as jobs/logs.rs writes it. start_cut: there was
-- more before it. end_missing: it couldn't be read up to its end. text: NULL
-- once it had to make room for newer ones, and the last column, so that the
-- others are read without it.
CREATE TABLE IF NOT EXISTS job_logs (
    job         TEXT PRIMARY KEY,
    bytes       INTEGER NOT NULL,
    start_cut   INTEGER NOT NULL,
    end_missing INTEGER NOT NULL,
    stored_at   INTEGER NOT NULL,
    text        BLOB
);
-- Logins for private registries. scope: a registry and a path, such as
-- ghcr.io/example. login: user name and password as JSON, which go to the
-- agent with a job and nowhere else. AUTOINCREMENT: keys have the ids.
CREATE TABLE IF NOT EXISTS registry_logins (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    scope      TEXT NOT NULL UNIQUE,
    login      TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    changed_at INTEGER NOT NULL
);
"#;

/// Without the reason: it could quote the credentials.
fn parse_control(machine: &str, json: &str) -> Option<Control> {
    let c = serde_json::from_str(json).ok();
    if c.is_none() {
        tracing::warn!("the power control settings of {machine} can't be read; set it up again");
    }
    c
}

/// How long MCP activity is kept.
const AUDIT_KEEP: i64 = 30 * 86_400;
/// How many sent notifications are kept.
const NOTIFY_LOG_KEEP: i64 = 500;

#[derive(Debug, Clone)]
pub struct NotifySettingsRow {
    pub token: Option<String>,
    pub enabled: bool,
    pub link: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyLogRow {
    pub id: i64,
    pub at: i64,
    pub rule_id: Option<i64>,
    pub title: String,
    pub body: String,
    pub priority: u8,
    pub status: String,
    pub code: Option<String>,
}

/// A machine's usage over one stretch of time: averages, except the peaks.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBucket {
    /// Unix seconds: where the stretch starts.
    pub at: i64,
    pub cpu: Option<f64>,
    pub cpu_max: Option<f64>,
    pub mem_used: Option<u64>,
    pub mem_total: Option<u64>,
    pub rx_rate: Option<u64>,
    pub tx_rate: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct McpKeyRow {
    pub id: i64,
    pub name: String,
    pub hint: String,
    pub permissions: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpAuditRow {
    pub id: i64,
    pub at: i64,
    pub tool: String,
    pub ok: bool,
    pub summary: String,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Db(Mutex::new(conn)))
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- agents ----

    fn agent_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentRow> {
        Ok(AgentRow {
            id: r.get(0)?,
            name: r.get(1)?,
            address: r.get(2)?,
            port: r.get(3)?,
            fingerprint: r.get(4)?,
            created_at: r.get(5)?,
            cert_issued_at: r.get(6)?,
        })
    }

    pub fn agents(&self) -> Result<Vec<AgentRow>> {
        let c = self.conn();
        let mut st = c.prepare(
            "SELECT id, name, address, port, fingerprint, created_at, cert_issued_at FROM agents ORDER BY name COLLATE NOCASE",
        )?;
        let rows = st
            .query_map([], Self::agent_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn agent(&self, id: &str) -> Result<Option<AgentRow>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, name, address, port, fingerprint, created_at, cert_issued_at FROM agents WHERE id = ?1",
                [id],
                Self::agent_from_row,
            )
            .optional()?)
    }

    pub fn insert_agent(&self, a: &AgentRow) -> Result<()> {
        self.conn().execute(
            "INSERT INTO agents (id, name, address, port, fingerprint, created_at, cert_issued_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![a.id, a.name, a.address, a.port, a.fingerprint, a.created_at, a.cert_issued_at],
        )?;
        Ok(())
    }

    pub fn update_agent(&self, id: &str, name: &str, address: &str, port: u16) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE agents SET name = ?2, address = ?3, port = ?4 WHERE id = ?1",
            params![id, name, address, port],
        )? > 0)
    }

    pub fn set_agent_fingerprint(&self, id: &str, fingerprint: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE agents SET fingerprint = ?2, cert_issued_at = ?3 WHERE id = ?1",
            params![id, fingerprint, now()],
        )? > 0)
    }

    pub fn delete_agent(&self, id: &str) -> Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "DELETE FROM job_logs WHERE job IN (SELECT id FROM jobs WHERE machine = ?1)",
            [id],
        )?;
        // A new agent may get the same id: it shouldn't inherit the history,
        // nor approved logins. Alerts still waiting in the outbox are sent.
        for table in [
            "usage_history",
            "host_position",
            "host_logins",
            "host_known_logins",
            "host_alerts",
            "container_images",
            "machine_power",
            "job_machines",
            "job_starts",
            "job_stops",
            "jobs",
        ] {
            tx.execute(&format!("DELETE FROM {table} WHERE machine = ?1"), [id])?;
        }
        let n = tx.execute("DELETE FROM agents WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    // ---- power control ----

    pub fn power_control(&self, machine: &str) -> Result<Option<Control>> {
        let json: Option<String> = self
            .conn()
            .query_row(
                "SELECT control FROM machine_power WHERE machine = ?1",
                [machine],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json.and_then(|j| parse_control(machine, &j)))
    }

    /// Every machine with power control, with the phase stored last.
    pub fn power_controls(&self) -> Result<Vec<(String, PowerView)>> {
        let c = self.conn();
        let mut q = c.prepare("SELECT machine, control, phase, phase_at FROM machine_power")?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (machine, control, phase, since) = row?;
            let Some(control) = parse_control(&machine, &control) else {
                continue;
            };
            let phase = phase.as_deref().and_then(Phase::parse);
            let view = PowerView {
                kind: control.kind(),
                phase,
                since: phase.and(since),
            };
            out.push((machine, view));
        }
        Ok(out)
    }

    pub fn set_power_control(&self, machine: &str, control: &Control) -> Result<()> {
        self.conn().execute(
            "INSERT INTO machine_power (machine, control) VALUES (?1, ?2)
             ON CONFLICT(machine) DO UPDATE SET control = excluded.control",
            params![machine, serde_json::to_string(control)?],
        )?;
        Ok(())
    }

    /// Jobs don't turn it on or off either, until that is switched on again.
    pub fn delete_power_control(&self, machine: &str) -> Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE job_machines SET settings = json_remove(settings, '$.turnOn', '$.turnOff')
             WHERE machine = ?1 AND json_valid(settings)",
            [machine],
        )?;
        let n = tx.execute("DELETE FROM machine_power WHERE machine = ?1", [machine])?;
        tx.commit()?;
        Ok(n > 0)
    }

    /// Writes only a change.
    pub fn save_power_phase(&self, machine: &str, phase: Option<(Phase, i64)>) -> Result<()> {
        self.conn().execute(
            "UPDATE machine_power SET phase = ?2, phase_at = ?3
             WHERE machine = ?1 AND (phase IS NOT ?2 OR phase_at IS NOT ?3)",
            params![machine, phase.map(|p| p.0.name()), phase.map(|p| p.1)],
        )?;
        Ok(())
    }

    // ---- passkeys ----

    fn passkey_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PasskeyRow> {
        Ok(PasskeyRow {
            id: r.get(0)?,
            name: r.get(1)?,
            public_key: r.get(2)?,
            sign_count: r.get(3)?,
            credential: r.get(4)?,
            created_at: r.get(5)?,
            last_used_at: r.get(6)?,
        })
    }

    pub fn passkeys(&self) -> Result<Vec<PasskeyRow>> {
        let c = self.conn();
        let mut st = c.prepare(
            "SELECT p.id, p.name, p.public_key, p.sign_count, c.passkey, p.created_at, p.last_used_at FROM passkeys p LEFT JOIN passkey_credentials c ON c.passkey_id = p.id ORDER BY p.created_at",
        )?;
        let rows = st
            .query_map([], Self::passkey_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn passkey_count(&self) -> Result<i64> {
        Ok(self
            .conn()
            .query_row("SELECT COUNT(*) FROM passkeys", [], |r| r.get(0))?)
    }

    pub fn passkey(&self, id: &[u8]) -> Result<Option<PasskeyRow>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT p.id, p.name, p.public_key, p.sign_count, c.passkey, p.created_at, p.last_used_at FROM passkeys p LEFT JOIN passkey_credentials c ON c.passkey_id = p.id WHERE p.id = ?1",
                [id],
                Self::passkey_from_row,
            )
            .optional()?)
    }

    /// Stores a new passkey; `credential` is webauthn-rs's `Passkey` as JSON.
    /// `public_key` stays empty: only passkeys from before webauthn-rs use it.
    pub fn insert_passkey(&self, id: &[u8], name: &str, credential: &str) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO passkeys (id, name, public_key, sign_count, created_at, last_used_at) VALUES (?1, ?2, x'', 0, ?3, ?3)",
            params![id, name, now()],
        )?;
        tx.execute(
            "INSERT INTO passkey_credentials (passkey_id, passkey) VALUES (?1, ?2)",
            params![id, credential],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Records a sign-in: the new counter and the updated (or, for a passkey
    /// from before webauthn-rs, newly converted) `Passkey` JSON.
    pub fn passkey_used(&self, id: &[u8], sign_count: u32, credential: &str) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE passkeys SET sign_count = ?2, last_used_at = ?3 WHERE id = ?1",
            params![id, sign_count, now()],
        )?;
        tx.execute(
            "INSERT INTO passkey_credentials (passkey_id, passkey) VALUES (?1, ?2)
             ON CONFLICT (passkey_id) DO UPDATE SET passkey = excluded.passkey",
            params![id, credential],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn rename_passkey(&self, id: &[u8], name: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE passkeys SET name = ?2 WHERE id = ?1",
            params![id, name],
        )? > 0)
    }

    /// Deletes a passkey (and its sessions) unless it is the last way to sign
    /// in. Identities only count when they belong to `issuer`, the currently
    /// configured provider; `sso_open` (auto-register on) means single sign-on
    /// always is a way in.
    pub fn delete_passkey(
        &self,
        id: &[u8],
        issuer: Option<&str>,
        sso_open: bool,
    ) -> Result<Result<(), &'static str>> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM passkeys", [], |r| r.get(0))?;
        let identities: i64 = tx.query_row(
            "SELECT COUNT(*) FROM oidc_identities WHERE issuer = ?1",
            [issuer.unwrap_or_default()],
            |r| r.get(0),
        )?;
        if count <= 1 && identities == 0 && !sso_open {
            return Ok(Err("you cannot delete your last passkey"));
        }
        let n = tx.execute("DELETE FROM passkeys WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(if n > 0 {
            Ok(())
        } else {
            Err("no such passkey")
        })
    }

    // ---- sessions ----

    pub fn create_session(
        &self,
        token_hash: &[u8],
        passkey_id: &[u8],
        ttl_secs: i64,
    ) -> Result<()> {
        let now = now();
        let c = self.conn();
        c.execute("DELETE FROM sessions WHERE expires_at < ?1", [now])?;
        c.execute(
            "INSERT INTO sessions (token_hash, passkey_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![token_hash, passkey_id, now, now + ttl_secs],
        )?;
        Ok(())
    }

    pub fn create_identity_session(
        &self,
        token_hash: &[u8],
        identity_id: i64,
        ttl_secs: i64,
    ) -> Result<()> {
        let now = now();
        let c = self.conn();
        c.execute("DELETE FROM oidc_sessions WHERE expires_at < ?1", [now])?;
        c.execute(
            "INSERT INTO oidc_sessions (token_hash, identity_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![token_hash, identity_id, now, now + ttl_secs],
        )?;
        Ok(())
    }

    /// Returns who a valid session belongs to.
    pub fn session(&self, token_hash: &[u8]) -> Result<Option<Principal>> {
        let c = self.conn();
        let now = now();
        let passkey: Option<Vec<u8>> = c
            .query_row(
                "SELECT passkey_id FROM sessions WHERE token_hash = ?1 AND expires_at > ?2",
                params![token_hash, now],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = passkey {
            return Ok(Some(Principal::Passkey(id)));
        }
        let identity: Option<i64> = c
            .query_row(
                "SELECT identity_id FROM oidc_sessions WHERE token_hash = ?1 AND expires_at > ?2",
                params![token_hash, now],
                |r| r.get(0),
            )
            .optional()?;
        Ok(identity.map(Principal::Identity))
    }

    pub fn delete_session(&self, token_hash: &[u8]) -> Result<()> {
        let c = self.conn();
        c.execute("DELETE FROM sessions WHERE token_hash = ?1", [token_hash])?;
        c.execute(
            "DELETE FROM oidc_sessions WHERE token_hash = ?1",
            [token_hash],
        )?;
        Ok(())
    }

    // ---- OIDC identities ----

    fn identity_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<IdentityRow> {
        Ok(IdentityRow {
            id: r.get(0)?,
            issuer: r.get(1)?,
            subject: r.get(2)?,
            name: r.get(3)?,
            created_at: r.get(4)?,
            last_used_at: r.get(5)?,
        })
    }

    pub fn identities(&self) -> Result<Vec<IdentityRow>> {
        let c = self.conn();
        let mut st = c.prepare(
            "SELECT id, issuer, subject, name, created_at, last_used_at FROM oidc_identities ORDER BY created_at",
        )?;
        let rows = st
            .query_map([], Self::identity_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn identity_count(&self, issuer: &str) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*) FROM oidc_identities WHERE issuer = ?1",
            [issuer],
            |r| r.get(0),
        )?)
    }

    /// Looks up a linked identity by issuer and subject (never by email).
    pub fn identity(&self, issuer: &str, subject: &str) -> Result<Option<IdentityRow>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, issuer, subject, name, created_at, last_used_at FROM oidc_identities WHERE issuer = ?1 AND subject = ?2",
                params![issuer, subject],
                Self::identity_from_row,
            )
            .optional()?)
    }

    /// Links an identity, or refreshes its display name if it is already
    /// linked. Returns its id.
    pub fn link_identity(&self, issuer: &str, subject: &str, name: &str) -> Result<i64> {
        let now = now();
        Ok(self.conn().query_row(
            "INSERT INTO oidc_identities (issuer, subject, name, created_at, last_used_at) VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(issuer, subject) DO UPDATE SET name = excluded.name, last_used_at = excluded.last_used_at
             RETURNING id",
            params![issuer, subject, name, now],
            |r| r.get(0),
        )?)
    }

    /// Links an identity and starts a session for it in one transaction
    /// (auto-register on first sign-in). Returns the identity's id.
    pub fn register_identity(
        &self,
        issuer: &str,
        subject: &str,
        name: &str,
        token_hash: &[u8],
        ttl_secs: i64,
    ) -> Result<i64> {
        let now = now();
        let mut c = self.conn();
        let tx = c.transaction()?;
        let id: i64 = tx.query_row(
            "INSERT INTO oidc_identities (issuer, subject, name, created_at, last_used_at) VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(issuer, subject) DO UPDATE SET name = excluded.name, last_used_at = excluded.last_used_at
             RETURNING id",
            params![issuer, subject, name, now],
            |r| r.get(0),
        )?;
        tx.execute("DELETE FROM oidc_sessions WHERE expires_at < ?1", [now])?;
        tx.execute(
            "INSERT INTO oidc_sessions (token_hash, identity_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![token_hash, id, now, now + ttl_secs],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn identity_used(&self, id: i64, name: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE oidc_identities SET name = ?2, last_used_at = ?3 WHERE id = ?1",
            params![id, name, now()],
        )?;
        Ok(())
    }

    /// Unlinks an identity (and ends its sessions) unless that would leave no
    /// way to sign in. Only identities of `issuer` count as a way to sign in;
    /// `sso_open` (auto-register on) means single sign-on always is one.
    pub fn delete_identity(
        &self,
        id: i64,
        issuer: Option<&str>,
        sso_open: bool,
    ) -> Result<Result<(), &'static str>> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let passkeys: i64 = tx.query_row("SELECT COUNT(*) FROM passkeys", [], |r| r.get(0))?;
        let others: i64 = tx.query_row(
            "SELECT COUNT(*) FROM oidc_identities WHERE issuer = ?1 AND id != ?2",
            params![issuer.unwrap_or_default(), id],
            |r| r.get(0),
        )?;
        if passkeys == 0 && others == 0 && !sso_open {
            return Ok(Err(
                "you cannot unlink your last way to sign in; add a passkey first",
            ));
        }
        let n = tx.execute("DELETE FROM oidc_identities WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(if n > 0 {
            Ok(())
        } else {
            Err("no such identity")
        })
    }

    // ---- invites ----

    pub fn create_invite(&self, token_hash: &[u8], ttl_secs: i64) -> Result<i64> {
        let now = now();
        let c = self.conn();
        c.execute("DELETE FROM invites WHERE expires_at < ?1", [now])?;
        c.execute(
            "INSERT INTO invites (token_hash, expires_at) VALUES (?1, ?2)",
            params![token_hash, now + ttl_secs],
        )?;
        Ok(now + ttl_secs)
    }

    pub fn invite_valid(&self, token_hash: &[u8]) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM invites WHERE token_hash = ?1 AND expires_at > ?2",
                params![token_hash, now()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Atomically uses up an invite. Returns false if it was invalid or already used.
    pub fn consume_invite(&self, token_hash: &[u8]) -> Result<bool> {
        Ok(self.conn().execute(
            "DELETE FROM invites WHERE token_hash = ?1 AND expires_at > ?2",
            params![token_hash, now()],
        )? > 0)
    }
}

impl Db {
    // ---- notifications ----

    pub fn notify_settings(&self) -> Result<NotifySettingsRow> {
        Ok(self
            .conn()
            .query_row(
                "SELECT token, enabled, link FROM notify_settings WHERE id = 1",
                [],
                |r| {
                    Ok(NotifySettingsRow {
                        token: r.get(0)?,
                        enabled: r.get(1)?,
                        link: r.get(2)?,
                    })
                },
            )
            .optional()?
            .unwrap_or(NotifySettingsRow {
                token: None,
                enabled: true,
                link: true,
            }))
    }

    pub fn set_notify_settings(&self, s: &NotifySettingsRow) -> Result<()> {
        self.conn().execute(
            "INSERT INTO notify_settings (id, token, enabled, link, updated_at) VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET token = excluded.token, enabled = excluded.enabled,
                 link = excluded.link, updated_at = excluded.updated_at",
            params![s.token, s.enabled, s.link, now()],
        )?;
        Ok(())
    }

    /// Every rule as (id, spec JSON), oldest first.
    pub fn notify_rules(&self) -> Result<Vec<(i64, String)>> {
        let c = self.conn();
        let mut st = c.prepare("SELECT id, spec FROM notify_rules ORDER BY id")?;
        let rows = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// `None` if there are `max` rules already.
    pub fn insert_notify_rule(&self, spec: &str, max: i64) -> Result<Option<i64>> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let n: i64 = tx.query_row("SELECT COUNT(*) FROM notify_rules", [], |r| r.get(0))?;
        if n >= max {
            return Ok(None);
        }
        // Never the id of a deleted rule (SQLite reuses the highest one): the
        // history would show what that rule sent as the new one's.
        let id: i64 = tx.query_row(
            "SELECT MAX(COALESCE((SELECT MAX(id) FROM notify_rules), 0),
                        COALESCE((SELECT MAX(rule_id) FROM notify_log), 0)) + 1",
            [],
            |r| r.get(0),
        )?;
        let now = now();
        tx.execute(
            "INSERT INTO notify_rules (id, spec, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
            params![id, spec, now],
        )?;
        tx.commit()?;
        Ok(Some(id))
    }

    pub fn update_notify_rule(&self, id: i64, spec: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE notify_rules SET spec = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, spec, now()],
        )? > 0)
    }

    pub fn delete_notify_rule(&self, id: i64) -> Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM host_alerts WHERE rule_id = ?1", [id])?;
        let n = tx.execute("DELETE FROM notify_rules WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    /// Records a notification that is about to be sent. `message`: as it is
    /// sent, kept until [`Db::notify_done`].
    pub fn queue_notification(
        &self,
        rule_id: Option<i64>,
        title: &str,
        body: &str,
        priority: u8,
        message: &str,
    ) -> Result<i64> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let id = Self::add_notify_log(&tx, rule_id, title, body, priority)?;
        tx.execute(
            "INSERT INTO notify_queue (log_id, message) VALUES (?1, ?2)",
            params![id, message],
        )?;
        tx.execute(
            "DELETE FROM notify_queue WHERE log_id <= ?1",
            [id - NOTIFY_LOG_KEEP],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// What a restart left unsent, oldest first: (log id, rule id, message).
    /// Those from before `since`, and those an earlier release didn't store,
    /// are marked as failed instead. Only for before the sender starts.
    pub fn unsent_notifications(&self, since: i64) -> Result<Vec<(i64, Option<i64>, String)>> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE notify_log SET status = 'failed', code = 'restarted'
             WHERE status = 'pending'
               AND id NOT IN (SELECT log_id FROM notify_log_host)
               AND (at < ?1 OR id NOT IN (SELECT log_id FROM notify_queue))",
            [since],
        )?;
        tx.execute(
            "DELETE FROM notify_queue
             WHERE log_id NOT IN (SELECT id FROM notify_log WHERE status = 'pending')",
            [],
        )?;
        let rows = tx
            .prepare(
                "SELECT q.log_id, l.rule_id, q.message FROM notify_queue q
                 JOIN notify_log l ON l.id = q.log_id ORDER BY q.log_id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(rows)
    }

    fn add_notify_log(
        c: &Connection,
        rule_id: Option<i64>,
        title: &str,
        body: &str,
        priority: u8,
    ) -> Result<i64> {
        c.execute(
            "INSERT INTO notify_log (at, rule_id, title, body, priority, status) VALUES (?1, ?2, ?3, ?4, ?5, 'pending')",
            params![now(), rule_id, title, body, priority],
        )?;
        let id = c.last_insert_rowid();
        c.execute(
            "DELETE FROM notify_log WHERE id <= ?1",
            [id - NOTIFY_LOG_KEEP],
        )?;
        Ok(id)
    }

    /// The sender is done with it: sent, or given up on.
    pub fn notify_done(&self, id: i64, status: &str, code: Option<&str>) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE notify_log SET status = ?2, code = ?3 WHERE id = ?1",
            params![id, status, code],
        )?;
        tx.execute("DELETE FROM notify_queue WHERE log_id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// (machine, container name, `notify::images`' JSON)
    pub fn container_images(&self) -> Result<Vec<(String, String, String)>> {
        let c = self.conn();
        let mut st = c.prepare("SELECT machine, name, seen FROM container_images")?;
        let rows = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn save_container_images(
        &self,
        machine: &str,
        set: &[(String, String)],
        gone: &[String],
    ) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        for (name, seen) in set {
            tx.execute(
                "INSERT INTO container_images (machine, name, seen) VALUES (?1, ?2, ?3)
                 ON CONFLICT (machine, name) DO UPDATE SET seen = excluded.seen",
                params![machine, name, seen],
            )?;
        }
        for name in gone {
            tx.execute(
                "DELETE FROM container_images WHERE machine = ?1 AND name = ?2",
                [machine, name],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// `host`: with the host alerts, which only the UI shows.
    pub fn notify_log(&self, limit: i64, host: bool) -> Result<Vec<NotifyLogRow>> {
        let c = self.conn();
        let mut st = c.prepare(
            "SELECT id, at, rule_id, title, body, priority, status, code FROM notify_log
             WHERE ?2 OR id NOT IN (SELECT log_id FROM notify_log_host)
             ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = st
            .query_map(params![limit, host], |r| {
                Ok(NotifyLogRow {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    rule_id: r.get(2)?,
                    title: r.get(3)?,
                    body: r.get(4)?,
                    priority: r.get(5)?,
                    status: r.get(6)?,
                    code: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    #[cfg(test)]
    pub fn age_notification(&self, title: &str, secs: i64) {
        self.conn()
            .execute(
                "UPDATE notify_log SET at = at - ?2 WHERE title = ?1",
                params![title, secs],
            )
            .unwrap();
    }

    #[cfg(test)]
    pub fn forget_queued(&self, title: &str) {
        self.conn()
            .execute(
                "DELETE FROM notify_queue WHERE log_id = (SELECT id FROM notify_log WHERE title = ?1)",
                [title],
            )
            .unwrap();
    }

    // ---- MCP keys ----

    fn mcp_key_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<McpKeyRow> {
        Ok(McpKeyRow {
            id: r.get(0)?,
            name: r.get(1)?,
            hint: r.get(2)?,
            permissions: r.get(3)?,
            created_at: r.get(4)?,
            expires_at: r.get(5)?,
            last_used_at: r.get(6)?,
        })
    }

    /// An unexpired key.
    pub fn mcp_key_by_hash(&self, token_hash: &[u8]) -> Result<Option<McpKeyRow>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, name, hint, permissions, created_at, expires_at, last_used_at FROM mcp_keys
                 WHERE token_hash = ?1 AND expires_at > ?2",
                params![token_hash, now()],
                Self::mcp_key_from_row,
            )
            .optional()?)
    }

    pub fn mcp_keys(&self) -> Result<Vec<McpKeyRow>> {
        let c = self.conn();
        let mut st = c.prepare(
            "SELECT id, name, hint, permissions, created_at, expires_at, last_used_at FROM mcp_keys ORDER BY created_at, id",
        )?;
        let rows = st
            .query_map([], Self::mcp_key_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// `None` if there are `max` keys already. Keys expired for more than a
    /// month are removed first.
    pub fn insert_mcp_key(
        &self,
        name: &str,
        token_hash: &[u8],
        hint: &str,
        permissions: &str,
        expires_at: i64,
        max: i64,
    ) -> Result<Option<i64>> {
        let now = now();
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "DELETE FROM mcp_keys WHERE expires_at < ?1",
            [now - AUDIT_KEEP],
        )?;
        let n: i64 = tx.query_row("SELECT COUNT(*) FROM mcp_keys", [], |r| r.get(0))?;
        if n >= max {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO mcp_keys (name, token_hash, hint, permissions, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![name, token_hash, hint, permissions, now, expires_at],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Some(id))
    }

    pub fn update_mcp_key(&self, id: i64, name: &str, permissions: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE mcp_keys SET name = ?2, permissions = ?3 WHERE id = ?1",
            params![id, name, permissions],
        )? > 0)
    }

    pub fn delete_mcp_key(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM mcp_keys WHERE id = ?1", [id])?
            > 0)
    }

    #[cfg(test)]
    pub fn expire_mcp_keys(&self) {
        self.conn()
            .execute("UPDATE mcp_keys SET expires_at = 1", [])
            .unwrap();
    }

    pub fn touch_mcp_key(&self, id: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE mcp_keys SET last_used_at = ?2 WHERE id = ?1",
            params![id, now()],
        )?;
        Ok(())
    }

    pub fn insert_mcp_audit(&self, key_id: i64, tool: &str, ok: bool, summary: &str) -> Result<()> {
        let now = now();
        let c = self.conn();
        c.execute(
            "INSERT INTO mcp_audit (key_id, at, tool, ok, summary) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![key_id, now, tool, ok, summary],
        )?;
        c.execute("DELETE FROM mcp_audit WHERE at < ?1", [now - AUDIT_KEEP])?;
        Ok(())
    }

    /// A key's calls, newest first, older than `before` (an entry id).
    pub fn mcp_audit(
        &self,
        key_id: i64,
        before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<McpAuditRow>> {
        let c = self.conn();
        let mut st = c.prepare(
            "SELECT id, at, tool, ok, summary FROM mcp_audit WHERE key_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = st
            .query_map(params![key_id, before.unwrap_or(i64::MAX), limit], |r| {
                Ok(McpAuditRow {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    tool: r.get(2)?,
                    ok: r.get(3)?,
                    summary: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- usage history ----

    pub fn insert_usage(&self, machine: &str, p: &HistoryPoint) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO usage_history (machine, at, cpu, mem_used, mem_total, rx_rate, tx_rate)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                machine,
                p.at,
                p.cpu,
                p.mem.map(|m| m.used as i64),
                p.mem.map(|m| m.total as i64),
                p.rx_rate.map(|r| r as i64),
                p.tx_rate.map(|r| r as i64),
            ],
        )?;
        Ok(())
    }

    /// Forgets usage from before `before` (Unix seconds).
    pub fn prune_usage(&self, before: i64) -> Result<()> {
        self.conn()
            .execute("DELETE FROM usage_history WHERE at < ?1", [before])?;
        Ok(())
    }

    /// A machine's usage since `since`, in stretches of `step` seconds.
    pub fn usage(&self, machine: &str, since: i64, step: i64) -> Result<Vec<UsageBucket>> {
        let c = self.conn();
        let mut st = c.prepare(
            "SELECT (at / ?3) * ?3 AS t, AVG(cpu), MAX(cpu), AVG(mem_used), MAX(mem_total),
                    AVG(rx_rate), AVG(tx_rate)
             FROM usage_history WHERE machine = ?1 AND at >= ?2 GROUP BY t ORDER BY t",
        )?;
        let round = |v: Option<f64>| v.map(|v| v.round() as u64);
        let rows = st
            .query_map(params![machine, since, step.max(1)], |r| {
                Ok(UsageBucket {
                    at: r.get(0)?,
                    cpu: r
                        .get::<_, Option<f64>>(1)?
                        .map(|v| (v * 10.0).round() / 10.0),
                    cpu_max: r.get(2)?,
                    mem_used: round(r.get(3)?),
                    mem_total: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                    rx_rate: round(r.get(5)?),
                    tx_rate: round(r.get(6)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Calls per key in the last `secs` seconds.
    pub fn mcp_audit_counts(&self, secs: i64) -> Result<std::collections::HashMap<i64, i64>> {
        let c = self.conn();
        let mut st =
            c.prepare("SELECT key_id, COUNT(*) FROM mcp_audit WHERE at >= ?1 GROUP BY key_id")?;
        let rows = st
            .query_map([now() - secs], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deleted rule's id isn't given to the next one, which would inherit
    /// its history.
    #[test]
    fn rule_ids_are_not_reused() {
        let dir = std::env::temp_dir().join(format!(
            "driftwatch-db-ids-{}",
            crate::control::auth::random_token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("driftwatch.db")).unwrap();
        let a = db.insert_notify_rule("{}", 10).unwrap().unwrap();
        let b = db.insert_notify_rule("{}", 10).unwrap().unwrap();
        assert!(b > a);
        db.queue_notification(Some(b), "t", "b", 3, "{}").unwrap();
        assert!(db.delete_notify_rule(b).unwrap());
        let c = db.insert_notify_rule("{}", 10).unwrap().unwrap();
        assert!(c > b, "{c} reuses {b}");
        // One that sent nothing may come back: nothing refers to it.
        assert!(db.delete_notify_rule(c).unwrap());
        assert_eq!(db.insert_notify_rule("{}", 10).unwrap().unwrap(), c);
        assert!(
            db.insert_notify_rule("{}", 2).unwrap().is_none(),
            "the cap holds"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Usage history comes back averaged over stretches, and goes away with
    /// age and with its agent.
    #[test]
    fn usage_history() {
        use crate::model::MemUsage;
        let dir = std::env::temp_dir().join(format!(
            "driftwatch-db-usage-{}",
            crate::control::auth::random_token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("driftwatch.db")).unwrap();
        let point = |at: i64, cpu: f64, used: u64| HistoryPoint {
            at,
            cpu: Some(cpu),
            mem: Some(MemUsage { used, total: 1000 }),
            rx_rate: Some(used),
            tx_rate: None,
        };
        for (at, cpu, used) in [(600, 10.0, 100), (660, 30.0, 300), (720, 50.0, 500)] {
            db.insert_usage("pi", &point(at, cpu, used)).unwrap();
        }
        db.insert_usage("other", &point(600, 99.0, 999)).unwrap();
        let b = db.usage("pi", 0, 120).unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(
            (b[0].at, b[0].cpu, b[0].cpu_max),
            (600, Some(20.0), Some(30.0))
        );
        assert_eq!((b[0].mem_used, b[0].mem_total), (Some(200), Some(1000)));
        assert_eq!((b[0].rx_rate, b[0].tx_rate), (Some(200), None));
        assert_eq!((b[1].at, b[1].cpu), (720, Some(50.0)));
        assert_eq!(db.usage("pi", 700, 60).unwrap().len(), 1);

        db.prune_usage(650).unwrap();
        assert_eq!(db.usage("pi", 0, 60).unwrap().len(), 2);
        assert!(db.usage("other", 0, 60).unwrap().is_empty());
        db.delete_agent("pi").unwrap();
        assert!(db.usage("pi", 0, 60).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A database from before single sign-on keeps its CA, passkeys and
    /// sessions when it is opened by this version.
    #[test]
    fn upgrade_keeps_existing_rows() {
        let dir = std::env::temp_dir().join(format!(
            "driftwatch-db-{}",
            crate::control::auth::random_token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("driftwatch.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE passkeys (id BLOB PRIMARY KEY, name TEXT NOT NULL, public_key BLOB NOT NULL,
                     sign_count INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, last_used_at INTEGER);
                 CREATE TABLE sessions (token_hash BLOB PRIMARY KEY,
                     passkey_id BLOB NOT NULL REFERENCES passkeys(id) ON DELETE CASCADE,
                     created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL);
                 INSERT INTO meta VALUES ('ca_cert', 'CERT');
                 INSERT INTO passkeys VALUES (x'01', 'Laptop', x'02', 5, 1, NULL);
                 INSERT INTO sessions VALUES (x'aa', x'01', 1, 99999999999);",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.meta_get("ca_cert").unwrap().as_deref(), Some("CERT"));
        assert_eq!(db.passkeys().unwrap()[0].sign_count, 5);
        assert_eq!(
            db.session(&[0xaa]).unwrap(),
            Some(Principal::Passkey(vec![1]))
        );
        assert!(db.identities().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
