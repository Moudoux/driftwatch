//! Storage of the host alerts: read positions, logins, what was said, and
//! the outbox. What one poll brings is handled in one [`HostTx`], so an alert
//! is stored if and only if the position moves past what it is about.

use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;

use super::{Db, now};

/// Logins remembered per machine; approvals are kept apart.
const MAX_LOGINS: i64 = 500;
/// Alerts waiting per machine; further ones are only counted.
pub const MAX_WAITING: i64 = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct Position {
    pub log: String,
    pub seq: u64,
    pub failed_total: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginRow {
    pub id: i64,
    pub machine: String,
    pub kind: String,
    pub user: String,
    pub key: String,
    pub source: String,
    pub method: String,
    pub first_at: i64,
    pub last_at: i64,
    pub count: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownRow {
    pub id: i64,
    pub machine: String,
    pub user: String,
    pub key: String,
    pub source: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlertRow {
    pub subject: String,
    pub last_at: i64,
    pub pending: i64,
}

#[derive(Debug, Clone)]
pub struct OutboxRow {
    pub id: i64,
    pub log_id: Option<i64>,
    pub message: String,
    pub attempts: u32,
    pub skipped: i64,
}

const LOGIN: &str = "SELECT id, machine, kind, user, key, source, method, first_at, last_at, count FROM host_logins";
const KNOWN: &str = "SELECT id, machine, user, key, source, created_at FROM host_known_logins";

fn login_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LoginRow> {
    Ok(LoginRow {
        id: r.get(0)?,
        machine: r.get(1)?,
        kind: r.get(2)?,
        user: r.get(3)?,
        key: r.get(4)?,
        source: r.get(5)?,
        method: r.get(6)?,
        first_at: r.get(7)?,
        last_at: r.get(8)?,
        count: r.get(9)?,
    })
}

fn known_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<KnownRow> {
    Ok(KnownRow {
        id: r.get(0)?,
        machine: r.get(1)?,
        user: r.get(2)?,
        key: r.get(3)?,
        source: r.get(4)?,
        created_at: r.get(5)?,
    })
}

/// A message to put in the outbox.
pub struct Outgoing<'a> {
    pub machine: &'a str,
    pub rule_id: i64,
    pub title: &'a str,
    pub body: &'a str,
    pub priority: u8,
    pub message: &'a str,
}

pub struct HostTx<'a>(Transaction<'a>);

impl HostTx<'_> {
    pub fn position(&self, machine: &str) -> Result<Option<Position>> {
        Ok(self
            .0
            .query_row(
                "SELECT log, seq, failed_total FROM host_position WHERE machine = ?1",
                [machine],
                |r| {
                    Ok(Position {
                        log: r.get(0)?,
                        seq: r.get::<_, i64>(1)? as u64,
                        failed_total: r.get::<_, i64>(2)? as u64,
                    })
                },
            )
            .optional()?)
    }

    pub fn set_position(&self, machine: &str, p: &Position) -> Result<()> {
        self.0.execute(
            "INSERT INTO host_position (machine, log, seq, failed_total, first_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(machine) DO UPDATE SET log = excluded.log, seq = excluded.seq,
                 failed_total = excluded.failed_total, updated_at = excluded.updated_at",
            params![machine, p.log, p.seq as i64, p.failed_total as i64, now()],
        )?;
        Ok(())
    }

    /// Counts a login and returns its row. `l.id` and `l.count` aren't used.
    pub fn record_login(&self, l: &LoginRow) -> Result<LoginRow> {
        let row = self.0.query_row(
            "INSERT INTO host_logins (machine, kind, user, key, source, method, first_at, last_at, count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1)
             ON CONFLICT(machine, kind, user, key, source, method) DO UPDATE SET
                 last_at = MAX(last_at, excluded.last_at), count = count + 1
             RETURNING id, machine, kind, user, key, source, method, first_at, last_at, count",
            params![l.machine, l.kind, l.user, l.key, l.source, l.method, l.first_at, l.last_at],
            login_row,
        )?;
        if row.count == 1 {
            // By id, not by the machine's own times, which it can make up.
            self.0.execute(
                "DELETE FROM host_logins WHERE machine = ?1 AND id NOT IN
                     (SELECT id FROM host_logins WHERE machine = ?1 ORDER BY id DESC LIMIT ?2)",
                params![l.machine, MAX_LOGINS],
            )?;
        }
        Ok(row)
    }

    pub fn login(&self, id: i64) -> Result<Option<LoginRow>> {
        Ok(self
            .0
            .query_row(&format!("{LOGIN} WHERE id = ?1"), [id], login_row)
            .optional()?)
    }

    pub fn known(&self, machine: &str) -> Result<Vec<KnownRow>> {
        let mut st = self.0.prepare(&format!("{KNOWN} WHERE machine = ?1"))?;
        let rows = st.query_map([machine], known_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn alerts(&self, rule: i64, machine: &str) -> Result<Vec<AlertRow>> {
        let mut st = self.0.prepare(
            "SELECT subject, last_at, pending FROM host_alerts WHERE rule_id = ?1 AND machine = ?2",
        )?;
        let rows = st.query_map(params![rule, machine], |r| {
            Ok(AlertRow {
                subject: r.get(0)?,
                last_at: r.get(1)?,
                pending: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_alert(&self, rule: i64, machine: &str, a: &AlertRow) -> Result<()> {
        self.0.execute(
            "INSERT INTO host_alerts (rule_id, machine, subject, since, last_at, pending)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5)
             ON CONFLICT(rule_id, machine, subject) DO UPDATE SET
                 last_at = excluded.last_at, pending = excluded.pending",
            params![rule, machine, a.subject, a.last_at, a.pending],
        )?;
        Ok(())
    }

    pub fn clear_alert(&self, rule: i64, machine: &str, subject: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM host_alerts WHERE rule_id = ?1 AND machine = ?2 AND subject = ?3",
            params![rule, machine, subject],
        )?;
        Ok(())
    }

    pub fn enqueue(&self, m: &Outgoing<'_>) -> Result<()> {
        let (waiting, newest): (i64, Option<i64>) = self.0.query_row(
            "SELECT COUNT(*), MAX(id) FROM notify_outbox WHERE machine = ?1",
            [m.machine],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if waiting >= MAX_WAITING {
            self.0.execute(
                "UPDATE notify_outbox SET skipped = skipped + 1 WHERE id = ?1",
                [newest],
            )?;
            return Ok(());
        }
        let log_id = Db::add_notify_log(&self.0, Some(m.rule_id), m.title, m.body, m.priority)?;
        self.0
            .execute("INSERT INTO notify_log_host (log_id) VALUES (?1)", [log_id])?;
        self.0.execute(
            "DELETE FROM notify_log_host WHERE log_id < (SELECT MIN(id) FROM notify_log)",
            [],
        )?;
        self.0.execute(
            "INSERT INTO notify_outbox (machine, rule_id, log_id, message, created_at, attempts, next_at, skipped)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 0)",
            params![m.machine, m.rule_id, log_id, m.message, now()],
        )?;
        Ok(())
    }
}

impl Db {
    /// Everything `f` stores, or nothing if it fails.
    pub fn host_tx<T>(&self, f: impl FnOnce(&HostTx<'_>) -> Result<T>) -> Result<T> {
        let mut c = self.conn();
        let tx = HostTx(c.transaction()?);
        let out = f(&tx)?;
        tx.0.commit()?;
        Ok(out)
    }

    /// (machine, log, seq) of every machine.
    pub fn host_positions(&self) -> Result<Vec<(String, String, u64)>> {
        let c = self.conn();
        let mut st = c.prepare("SELECT machine, log, seq FROM host_position")?;
        let rows = st.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether this machine has sent host data, and is expected to go on.
    pub fn expects_host(&self, machine: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM host_position WHERE machine = ?1)",
            [machine],
            |r| r.get(0),
        )?)
    }

    /// Whether anybody has logged in since, as far as it is stored yet.
    pub fn login_since(&self, machine: &str, since: i64) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM host_logins WHERE machine = ?1 AND last_at >= ?2)",
            params![machine, since],
            |r| r.get(0),
        )?)
    }

    /// No longer expects host data from this machine. Logins stay.
    pub fn forget_host(&self, machine: &str) -> Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM host_alerts WHERE machine = ?1", [machine])?;
        let n = tx.execute("DELETE FROM host_position WHERE machine = ?1", [machine])?;
        tx.commit()?;
        Ok(n > 0)
    }

    /// Forgets what rules that aren't `live` have said.
    pub fn keep_host_alerts(&self, live: &[i64]) -> Result<()> {
        let c = self.conn();
        let rules: Vec<i64> = c
            .prepare("SELECT DISTINCT rule_id FROM host_alerts")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in rules.iter().filter(|id| !live.contains(id)) {
            c.execute("DELETE FROM host_alerts WHERE rule_id = ?1", [id])?;
        }
        Ok(())
    }

    /// Newest first, of one machine or all.
    pub fn host_logins(&self, machine: Option<&str>) -> Result<Vec<LoginRow>> {
        let c = self.conn();
        let mut st = c.prepare(&format!(
            "{LOGIN} WHERE ?1 IS NULL OR machine = ?1 ORDER BY last_at DESC, id DESC"
        ))?;
        let rows = st.query_map([machine], login_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn host_login(&self, id: i64) -> Result<Option<LoginRow>> {
        Ok(self
            .conn()
            .query_row(&format!("{LOGIN} WHERE id = ?1"), [id], login_row)
            .optional()?)
    }

    pub fn known_logins(&self, machine: Option<&str>) -> Result<Vec<KnownRow>> {
        let c = self.conn();
        let mut st = c.prepare(&format!(
            "{KNOWN} WHERE ?1 IS NULL OR machine = ?1 ORDER BY machine, user, id"
        ))?;
        let rows = st.query_map([machine], known_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn approve_login(&self, machine: &str, user: &str, key: &str, source: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO host_known_logins (machine, user, key, source, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
            params![machine, user, key, source, now()],
        )?;
        Ok(())
    }

    pub fn delete_known_login(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM host_known_logins WHERE id = ?1", [id])?
            > 0)
    }

    // ---- outbox ----

    /// The oldest message that is due.
    pub fn outbox_due(&self, now: i64) -> Result<Option<OutboxRow>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, log_id, message, attempts, skipped FROM notify_outbox
                 WHERE next_at <= ?1 ORDER BY id LIMIT 1",
                [now],
                |r| {
                    Ok(OutboxRow {
                        id: r.get(0)?,
                        log_id: r.get(1)?,
                        message: r.get(2)?,
                        attempts: r.get(3)?,
                        skipped: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// When the next message is due, if any waits.
    pub fn outbox_next(&self) -> Result<Option<i64>> {
        Ok(self
            .conn()
            .query_row("SELECT MIN(next_at) FROM notify_outbox", [], |r| r.get(0))?)
    }

    /// Switchboard took it. It stays if more were counted onto it meanwhile,
    /// and is sent again with that number.
    pub fn outbox_sent(&self, m: &OutboxRow) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "DELETE FROM notify_outbox WHERE id = ?1 AND skipped = ?2",
            params![m.id, m.skipped],
        )?;
        tx.execute(
            "UPDATE notify_log SET status = 'sent', code = NULL WHERE id = ?1",
            [m.log_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Tried without luck: again at `next_at`.
    pub fn outbox_failed(&self, m: &OutboxRow, code: &str, next_at: i64) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE notify_outbox SET attempts = attempts + 1, next_at = ?2 WHERE id = ?1",
            params![m.id, next_at],
        )?;
        tx.execute(
            "UPDATE notify_log SET code = ?2 WHERE id = ?1",
            params![m.log_id, code],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Everything that waits is due now.
    pub fn outbox_retry(&self) -> Result<()> {
        self.conn().execute(
            "UPDATE notify_outbox SET next_at = 0, attempts = 0 WHERE next_at > 0",
            [],
        )?;
        Ok(())
    }
}
