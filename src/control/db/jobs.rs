//! Storage of jobs: the keys that may submit them, the machines that run them, and the jobs themselves.
//!
//! What may grow is JSON, since a table can't get new columns (see `db.rs`).

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{Db, now};
use crate::control::jobs::limits::Got;
use crate::control::jobs::logs::JobLog;
use crate::control::jobs::{MachineSettings, Outcome, Spec};
use crate::control::power::Phase;
use crate::jobs::JobId;
use driftwatch_proto::State;

/// How long a job and its log are kept after its end, and a key after it expired.
const KEEP: i64 = 30 * 86_400;
/// All stored logs together.
const MAX_LOGS: i64 = 100 << 20;

#[derive(Debug, Clone)]
pub struct JobKeyRow {
    pub id: i64,
    pub name: String,
    pub hint: String,
    /// `jobs::keys::Permissions` as JSON.
    pub permissions: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub last_used_at: Option<i64>,
}

/// A login for a registry. Not `Debug`, so it can't end up in a log.
pub struct LoginRow {
    pub id: i64,
    /// Such as `ghcr.io/example`.
    pub scope: String,
    /// `jobs::logins::Stored` as JSON.
    pub login: String,
    pub created_at: i64,
    pub changed_at: i64,
}

/// Why a login can't be added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoLogin {
    Exists,
    Full,
}

#[derive(Debug, Clone)]
pub struct JobRow {
    pub id: JobId,
    pub key_id: i64,
    pub machine: String,
    pub spec: Spec,
    pub state: State,
    /// How it ends, or has ended. Stored before its containers are removed, so that a restart doesn't forget why.
    pub outcome: Option<Outcome>,
    /// Since it was given to the agent.
    pub port: Option<u16>,
    pub export_path: Option<String>,
    /// Also since then, but not if an older version gave it to the agent.
    pub got: Option<Got>,
    /// It has turned its machine on, which a job does once at most.
    pub pressed: bool,
    /// Of the machine, by Driftwatch itself (`jobs/probe.rs`). No list has it, and its row goes once nothing of it is left.
    pub test: bool,
    pub resume_hash: Vec<u8>,
    pub created_at: i64,
    pub started_at: Option<i64>,
}

/// Why a machine can't be tested now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoTest {
    /// It has a job or a test, or something of one.
    Busy,
    Stopping,
}

/// A machine that was turned on for a job, and wasn't seen since.
#[derive(Debug, Clone, PartialEq)]
pub struct JobStart {
    /// `None`: in the UI, and it isn't known whether that worked.
    pub job: Option<String>,
    pub at: i64,
}

/// A job for the web UI.
#[derive(Debug)]
pub struct ListedJob {
    pub id: JobId,
    pub key_name: String,
    pub machine: String,
    pub spec: Spec,
    /// As in `JobRow`.
    pub got: Option<Got>,
    pub image_id: Option<String>,
    pub state: State,
    /// Also of a job that isn't over yet, once it is decided.
    pub outcome: Option<Outcome>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    /// Nothing of it is left on its machine.
    pub removed: bool,
    pub log: Option<LogInfo>,
    /// Its place among those that have ended.
    pub place: Place,
}

/// What is known of a stored log without reading it.
#[derive(Debug, Clone, PartialEq)]
pub struct LogInfo {
    pub bytes: i64,
    pub start_cut: bool,
    pub end_missing: bool,
    /// It had to make room for newer ones.
    pub dropped: bool,
}

/// When a job ended, and its row, since several can end in one second.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place(pub i64, pub i64);

/// What is stored right before the agent gets a job.
pub struct Given<'a> {
    pub port: u16,
    pub export_path: &'a str,
    pub agent_hash: &'a [u8],
    pub got: Got,
}

/// What `jobs.spec` has next to the `Spec`, which ignores it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Extra {
    #[serde(default)]
    got: Option<Got>,
    #[serde(default)]
    pressed_at: Option<i64>,
    #[serde(default)]
    test: bool,
}

const KEY: &str =
    "SELECT id, name, hint, permissions, created_at, expires_at, last_used_at FROM job_keys";
const JOB: &str = "SELECT id, key_id, machine, spec, state, outcome, port, export_path, resume_hash, created_at, started_at FROM jobs";

const LISTED: &str = "SELECT jobs.id, key_name, machine, spec, image_id, state, outcome, created_at, started_at, ended_at, removed,
    jobs.rowid, bytes, start_cut, end_missing, text IS NULL FROM jobs LEFT JOIN job_logs ON job = jobs.id
    WHERE CASE WHEN json_valid(spec) THEN json_extract(spec, '$.test') END IS NULL";

fn key_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobKeyRow> {
    Ok(JobKeyRow {
        id: r.get(0)?,
        name: r.get(1)?,
        hint: r.get(2)?,
        permissions: r.get(3)?,
        created_at: r.get(4)?,
        expires_at: r.get(5)?,
        last_used_at: r.get(6)?,
    })
}

fn json<T: DeserializeOwned>(column: usize, text: &str) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|_| {
        // Without serde's message, which can quote an argument.
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            "a stored job can't be read".into(),
        )
    })
}

fn listed_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ListedJob> {
    let outcome: Option<String> = r.get(6)?;
    let ended_at: Option<i64> = r.get(9)?;
    let bytes: Option<i64> = r.get(12)?;
    let log = match bytes {
        None => None,
        Some(bytes) => Some(LogInfo {
            bytes,
            start_cut: r.get(13)?,
            end_missing: r.get(14)?,
            dropped: r.get(15)?,
        }),
    };
    let spec: String = r.get(3)?;
    Ok(ListedJob {
        id: json(0, &format!("{:?}", r.get::<_, String>(0)?))?,
        key_name: r.get(1)?,
        machine: r.get(2)?,
        got: json::<Extra>(3, &spec)?.got,
        spec: json(3, &spec)?,
        image_id: r.get(4)?,
        state: json(5, &format!("{:?}", r.get::<_, String>(5)?))?,
        outcome: outcome.map(|o| json(6, &o)).transpose()?,
        created_at: r.get(7)?,
        started_at: r.get(8)?,
        ended_at,
        removed: r.get(10)?,
        log,
        place: Place(ended_at.unwrap_or_default(), r.get(11)?),
    })
}

/// A job that can't be read is an error, never left out: the agent removes every job that isn't in the list it gets.
fn job_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobRow> {
    let outcome: Option<String> = r.get(5)?;
    let spec: String = r.get(3)?;
    let extra: Extra = json(3, &spec)?;
    Ok(JobRow {
        id: json(0, &format!("{:?}", r.get::<_, String>(0)?))?,
        key_id: r.get(1)?,
        machine: r.get(2)?,
        got: extra.got,
        pressed: extra.pressed_at.is_some(),
        test: extra.test,
        spec: json(3, &spec)?,
        state: json(4, &format!("{:?}", r.get::<_, String>(4)?))?,
        outcome: outcome.map(|o| json(5, &o)).transpose()?,
        port: r.get(6)?,
        export_path: r.get(7)?,
        resume_hash: r.get(8)?,
        created_at: r.get(9)?,
        started_at: r.get(10)?,
    })
}

/// As in the messages, such as `startingMachine`.
fn name(state: State) -> String {
    match serde_json::to_value(state) {
        Ok(serde_json::Value::String(s)) => s,
        _ => unreachable!("states are strings"),
    }
}

impl Db {
    // ---- keys ----

    /// Also one that has expired: the jobs it submitted go on.
    pub fn job_key_by_hash(&self, token_hash: &[u8]) -> Result<Option<JobKeyRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!("{KEY} WHERE token_hash = ?1"),
                [token_hash],
                key_row,
            )
            .optional()?)
    }

    pub fn job_key(&self, id: i64) -> Result<Option<JobKeyRow>> {
        let key = format!("{KEY} WHERE id = ?1");
        Ok(self.conn().query_row(&key, [id], key_row).optional()?)
    }

    pub fn job_keys(&self) -> Result<Vec<JobKeyRow>> {
        let c = self.conn();
        let mut q = c.prepare(&format!("{KEY} ORDER BY created_at, id"))?;
        let rows = q.query_map([], key_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `None` if there are `max` keys already. Old expired ones go first, unless a job still runs with them.
    pub fn insert_job_key(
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
            "DELETE FROM job_keys WHERE expires_at < ?1
             AND id NOT IN (SELECT key_id FROM jobs WHERE ended_at IS NULL)",
            [now - KEEP],
        )?;
        let n: i64 = tx.query_row("SELECT COUNT(*) FROM job_keys", [], |r| r.get(0))?;
        if n >= max {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO job_keys (name, token_hash, hint, permissions, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![name, token_hash, hint, permissions, now, expires_at],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Some(id))
    }

    pub fn update_job_key(&self, id: i64, name: &str, permissions: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE job_keys SET name = ?2, permissions = ?3 WHERE id = ?1",
            params![id, name, permissions],
        )? > 0)
    }

    pub fn delete_job_key(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM job_keys WHERE id = ?1", [id])?
            > 0)
    }

    /// Every table but that of the logins, as text.
    #[cfg(test)]
    pub fn all_but_logins(&self) -> String {
        let c = self.conn();
        let tables =
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name <> 'registry_logins'";
        let mut q = c.prepare(tables).unwrap();
        let tables = q.query_map([], |r| r.get::<_, String>(0)).unwrap();
        let mut all = String::new();
        for table in tables {
            let table = table.unwrap();
            let mut q = c.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let columns = q.column_count();
            let mut rows = q.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                all.push_str(&table);
                for column in 0..columns {
                    use rusqlite::types::ValueRef::{Blob, Text};
                    match row.get_ref(column).unwrap() {
                        Text(t) | Blob(t) => all.push_str(&String::from_utf8_lossy(t)),
                        other => all.push_str(&format!("{other:?}")),
                    }
                    all.push(' ');
                }
            }
        }
        all
    }

    #[cfg(test)]
    pub fn execute(&self, sql: &str) {
        self.conn().execute_batch(sql).unwrap();
    }

    // ---- logins for registries ----

    pub fn registry_logins(&self) -> Result<Vec<LoginRow>> {
        let c = self.conn();
        let mut q = c.prepare(
            "SELECT id, scope, login, created_at, changed_at FROM registry_logins ORDER BY scope",
        )?;
        let rows = q.query_map([], |r| {
            Ok(LoginRow {
                id: r.get(0)?,
                scope: r.get(1)?,
                login: r.get(2)?,
                created_at: r.get(3)?,
                changed_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn insert_registry_login(
        &self,
        scope: &str,
        login: &str,
        max: i64,
    ) -> Result<Result<i64, NoLogin>> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let (all, same): (i64, i64) = tx.query_row(
            "SELECT COUNT(*), COUNT(CASE WHEN scope = ?1 THEN 1 END) FROM registry_logins",
            [scope],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if same > 0 {
            return Ok(Err(NoLogin::Exists));
        }
        if all >= max {
            return Ok(Err(NoLogin::Full));
        }
        tx.execute(
            "INSERT INTO registry_logins (scope, login, created_at, changed_at) VALUES (?1, ?2, ?3, ?3)",
            params![scope, login, now()],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Ok(id))
    }

    pub fn replace_registry_login(&self, id: i64, login: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE registry_logins SET login = ?2, changed_at = ?3 WHERE id = ?1",
            params![id, login, now()],
        )? > 0)
    }

    /// Also takes it from every key. What a later version has written there stays, and so does what can't be read.
    pub fn delete_registry_login(&self, id: i64) -> Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        if tx.execute("DELETE FROM registry_logins WHERE id = ?1", [id])? == 0 {
            return Ok(false);
        }
        let keys: Vec<(i64, String)> = tx
            .prepare("SELECT id, permissions FROM job_keys")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (key, permissions) in keys {
            let Ok(mut all) = serde_json::from_str::<serde_json::Value>(&permissions) else {
                continue;
            };
            let Some(logins) = all.get_mut("logins").and_then(|l| l.as_array_mut()) else {
                continue;
            };
            let before = logins.len();
            logins.retain(|l| l.as_i64() != Some(id));
            if logins.len() == before {
                continue;
            }
            if logins.is_empty()
                && let Some(all) = all.as_object_mut()
            {
                // As if it never had one, so that an older version can read it again.
                all.remove("logins");
            }
            tx.execute(
                "UPDATE job_keys SET permissions = ?2 WHERE id = ?1",
                params![key, all.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn touch_job_key(&self, id: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE job_keys SET last_used_at = ?2 WHERE id = ?1",
            params![id, now()],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn expire_job_keys(&self) {
        self.conn()
            .execute("UPDATE job_keys SET expires_at = 1", [])
            .unwrap();
    }

    // ---- machines ----

    /// Settings that can't be read mean that it accepts no jobs.
    pub fn job_machine(&self, machine: &str) -> Result<MachineSettings> {
        let json: Option<String> = self
            .conn()
            .query_row(
                "SELECT settings FROM job_machines WHERE machine = ?1",
                [machine],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default())
    }

    pub fn set_job_machine(&self, machine: &str, settings: &MachineSettings) -> Result<()> {
        self.conn().execute(
            "INSERT INTO job_machines (machine, settings) VALUES (?1, ?2)
             ON CONFLICT(machine) DO UPDATE SET settings = excluded.settings",
            params![machine, serde_json::to_string(settings)?],
        )?;
        Ok(())
    }

    /// Every machine that accepts jobs now or did before, or has something of a job.
    pub fn job_machines(&self) -> Result<Vec<String>> {
        let c = self.conn();
        let mut q = c.prepare(
            "SELECT machine FROM job_machines UNION SELECT machine FROM jobs WHERE removed = 0",
        )?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- turning machines on ----

    pub fn job_start(&self, machine: &str) -> Result<Option<JobStart>> {
        let sql = "SELECT job, at FROM job_starts WHERE machine = ?1";
        let row = |r: &rusqlite::Row<'_>| {
            Ok(JobStart {
                job: r.get(0)?,
                at: r.get(1)?,
            })
        };
        Ok(self.conn().query_row(sql, [machine], row).optional()?)
    }

    /// The machines with one.
    pub fn job_starts(&self) -> Result<Vec<String>> {
        let c = self.conn();
        let mut q = c.prepare("SELECT machine FROM job_starts")?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The machine was seen online.
    pub fn end_job_start(&self, machine: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM job_starts WHERE machine = ?1", [machine])?;
        Ok(())
    }

    /// Right before a job turns its machine on: all that has to be known after a crash. `None` if the job may not, since it is
    /// over or has done it before. Otherwise the `turned_on_at` until now.
    pub fn begin_job_start(
        &self,
        machine: &str,
        job: &JobId,
        at: i64,
    ) -> Result<Option<Option<i64>>> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let job = job.to_string();
        let changed = tx.execute(
            "UPDATE jobs SET spec = json_set(spec, '$.pressedAt', ?2)
             WHERE id = ?1 AND state = ?3 AND outcome IS NULL AND json_extract(spec, '$.pressedAt') IS NULL",
            params![job, at, name(State::Queued)],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let before = tx.query_row(
            "SELECT turned_on_at FROM job_machines WHERE machine = ?1",
            [machine],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE job_machines SET turned_on_at = ?2 WHERE machine = ?1",
            params![machine, at],
        )?;
        // Not if there is one.
        tx.execute(
            "INSERT INTO job_starts (machine, job, at) VALUES (?1, ?2, ?3)",
            params![machine, job, at],
        )?;
        store_phase(&tx, machine, Some((Phase::Starting, at)))?;
        tx.commit()?;
        Ok(Some(before))
    }

    /// Surely nothing was pressed.
    pub fn undo_job_start(
        &self,
        machine: &str,
        job: &JobId,
        turned_on_at: Option<i64>,
        phase: Option<(Phase, i64)>,
    ) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE jobs SET spec = json_remove(spec, '$.pressedAt') WHERE id = ?1",
            [job.to_string()],
        )?;
        tx.execute(
            "UPDATE job_machines SET turned_on_at = ?2 WHERE machine = ?1",
            params![machine, turned_on_at],
        )?;
        tx.execute("DELETE FROM job_starts WHERE machine = ?1", [machine])?;
        store_phase(&tx, machine, phase)?;
        tx.commit()?;
        Ok(())
    }

    /// Somebody has pressed in the UI, so the machine isn't the jobs' any more. Without a `phase` it isn't known whether that
    /// worked: then no job presses until the machine is seen.
    pub fn turned_by_hand(
        &self,
        machine: &str,
        phase: Option<(Phase, i64)>,
        at: i64,
    ) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE job_machines SET turned_on_at = NULL WHERE machine = ?1",
            [machine],
        )?;
        tx.execute("DELETE FROM job_starts WHERE machine = ?1", [machine])?;
        if phase.is_some() {
            store_phase(&tx, machine, phase)?;
        } else {
            tx.execute(
                "INSERT INTO job_starts (machine, job, at) VALUES (?1, NULL, ?2)",
                params![machine, at],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---- turning them off again ----

    /// When a job turned it on, unless somebody has pressed in the UI since. It can be old: nothing clears it when the machine
    /// goes off in another way.
    pub fn turned_on_at(&self, machine: &str) -> Result<Option<i64>> {
        let sql = "SELECT turned_on_at FROM job_machines WHERE machine = ?1";
        let at = self.conn().query_row(sql, [machine], |r| r.get(0));
        Ok(at.optional()?.flatten())
    }

    /// Whether it was turned off after that start already, or may have been.
    pub fn job_stopped(&self, machine: &str, turned_on_at: i64) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM job_stops WHERE machine = ?1 AND turned_on_at = ?2)",
            params![machine, turned_on_at],
            |r| r.get(0),
        )?)
    }

    /// When the last job of a machine ended.
    pub fn last_job_end(&self, machine: &str) -> Result<Option<i64>> {
        let sql = "SELECT MAX(ended_at) FROM jobs WHERE machine = ?1";
        Ok(self.conn().query_row(sql, [machine], |r| r.get(0))?)
    }

    /// Right before the machine is turned off after its jobs. `false` if it may not be: a job has come, somebody has pressed in
    /// the UI, or it was done before.
    pub fn begin_job_stop(&self, machine: &str, turned_on_at: i64, at: i64) -> Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let changed = tx.execute(
            "INSERT OR REPLACE INTO job_stops (machine, turned_on_at, at)
             SELECT machine, turned_on_at, ?3 FROM job_machines WHERE machine = ?1 AND turned_on_at = ?2
                 AND NOT EXISTS (SELECT 1 FROM jobs WHERE machine = ?1 AND removed = 0)
                 AND NOT EXISTS (SELECT 1 FROM job_stops WHERE machine = ?1 AND turned_on_at = ?2)",
            params![machine, turned_on_at, at],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        store_phase(&tx, machine, Some((Phase::Stopping, at)))?;
        tx.commit()?;
        Ok(true)
    }

    /// Surely nothing was pressed.
    pub fn undo_job_stop(&self, machine: &str, phase: Option<(Phase, i64)>) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM job_stops WHERE machine = ?1", [machine])?;
        store_phase(&tx, machine, phase)?;
        tx.commit()?;
        Ok(())
    }

    /// As if a job had turned it on then.
    #[cfg(test)]
    pub fn set_turned_on_at(&self, machine: &str, at: i64) {
        let sql = "UPDATE job_machines SET turned_on_at = ?2 WHERE machine = ?1";
        assert_eq!(self.conn().execute(sql, params![machine, at]).unwrap(), 1);
    }

    /// As if the press had been so many seconds earlier.
    #[cfg(test)]
    pub fn age_job_start(&self, machine: &str, seconds: i64) {
        let sql = "UPDATE job_starts SET at = at - ?2 WHERE machine = ?1";
        let changed = self.conn().execute(sql, params![machine, seconds]);
        assert_eq!(changed.unwrap(), 1);
    }

    // ---- jobs ----

    pub fn insert_job(
        &self,
        id: &JobId,
        key: (i64, &str),
        machine: &str,
        spec: &Spec,
        resume_hash: &[u8],
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO jobs (id, key_id, key_name, machine, spec, state, resume_hash, created_at, removed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)",
            params![
                id.to_string(),
                key.0,
                key.1,
                machine,
                serde_json::to_string(spec)?,
                name(State::Queued),
                resume_hash,
                now()
            ],
        )?;
        Ok(())
    }

    /// A test, unless the machine has anything else, or is about to go off. In one statement: a job may come at the same time, or
    /// the end of the 10 minutes after the last one (`begin_job_stop`).
    pub fn insert_test(
        &self,
        id: &JobId,
        machine: &str,
        spec: &Spec,
    ) -> Result<Result<JobRow, NoTest>> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let is = |sql: &str, what: &str| {
            tx.query_row(sql, params![machine, what], |r| r.get::<_, bool>(0))
        };
        let phase = "SELECT EXISTS (SELECT 1 FROM machine_power WHERE machine = ?1 AND phase = ?2)";
        if is(phase, Phase::Stopping.name())? {
            return Ok(Err(NoTest::Stopping));
        }
        let any = "SELECT EXISTS (SELECT 1 FROM jobs WHERE machine = ?1 AND removed = ?2)";
        if is(any, "0")? {
            return Ok(Err(NoTest::Busy));
        }
        // No key has the number 0, and nobody can resume it without a token.
        tx.execute(
            "INSERT INTO jobs (id, key_id, key_name, machine, spec, state, resume_hash, created_at, removed)
             VALUES (?1, 0, '', ?2, json_set(?3, '$.test', json('true')), ?4, X'', ?5, 0)",
            params![
                id.to_string(),
                machine,
                serde_json::to_string(spec)?,
                name(State::Queued),
                now()
            ],
        )?;
        let row = tx.query_row(&format!("{JOB} WHERE id = ?1"), [id.to_string()], job_row)?;
        tx.commit()?;
        Ok(Ok(row))
    }

    /// Every job that isn't over, oldest first. One that can't be read is left out of this list.
    pub fn listed_open_jobs(&self) -> Result<Vec<ListedJob>> {
        let c = self.conn();
        let mut q = c.prepare(&format!(
            "{LISTED} AND ended_at IS NULL ORDER BY created_at, jobs.rowid"
        ))?;
        readable(q.query_map([], listed_row)?)
    }

    /// At most `limit` jobs that ended in the last 30 days and before the one at `before`, newest first.
    pub fn listed_ended_jobs(&self, before: Option<Place>, limit: u32) -> Result<Vec<ListedJob>> {
        let c = self.conn();
        let mut q = c.prepare(&format!(
            "{LISTED} AND ended_at >= ?1 AND (ended_at, jobs.rowid) < (?2, ?3)
             ORDER BY ended_at DESC, jobs.rowid DESC LIMIT ?4"
        ))?;
        let Place(at, row) = before.unwrap_or(Place(i64::MAX, i64::MAX));
        readable(q.query_map(params![now() - KEEP, at, row, limit], listed_row)?)
    }

    /// One that is over, as long as it is in the list.
    pub fn listed_job(&self, id: &JobId) -> Result<Option<ListedJob>> {
        self.conn()
            .query_row(
                &format!("{LISTED} AND jobs.id = ?1 AND (ended_at IS NULL OR ended_at >= ?2)"),
                params![id.to_string(), now() - KEEP],
                listed_row,
            )
            .optional()
            .context("read a job")
    }

    /// Forgets jobs that ended over 30 days ago, and logs that are as old. A job of which something may be left on its
    /// machine stays, without its log.
    pub fn prune_jobs(&self) -> Result<()> {
        let old = now() - KEEP;
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "DELETE FROM jobs WHERE ended_at < ?1 AND removed = 1",
            [old],
        )?;
        tx.execute(
            "DELETE FROM job_logs WHERE stored_at < ?1 OR job NOT IN (SELECT id FROM jobs)",
            [old],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---- logs ----

    /// A whole log stays as it is. One without its end is replaced by one that has more. Then the oldest ones go until all of
    /// them have room.
    pub fn store_job_log(&self, id: &JobId, log: &JobLog) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO job_logs (job, bytes, start_cut, end_missing, stored_at, text) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(job) DO UPDATE SET bytes = excluded.bytes, start_cut = excluded.start_cut,
                 end_missing = excluded.end_missing, stored_at = excluded.stored_at, text = excluded.text
             WHERE end_missing AND (excluded.bytes >= bytes OR NOT excluded.end_missing)",
            params![
                id.to_string(),
                log.text.len() as i64,
                log.start_cut,
                log.end_missing,
                now(),
                log.text.as_bytes()
            ],
        )?;
        tx.execute(
            "UPDATE job_logs SET text = NULL, bytes = 0 WHERE text IS NOT NULL AND rowid IN (
                 SELECT row FROM (SELECT rowid AS row, SUM(bytes) OVER (ORDER BY stored_at DESC, rowid DESC) AS newer
                 FROM job_logs) WHERE newer > ?1)",
            [MAX_LOGS],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Whether the log is stored up to its end.
    pub fn has_whole_job_log(&self, id: &JobId) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM job_logs WHERE job = ?1 AND NOT end_missing)",
            [id.to_string()],
            |r| r.get(0),
        )?)
    }

    /// `None` if there is none, or not any more.
    pub fn job_log(&self, id: &JobId) -> Result<Option<JobLog>> {
        let row = self
            .conn()
            .query_row(
                "SELECT text, start_cut, end_missing FROM job_logs WHERE job = ?1 AND text IS NOT NULL",
                [id.to_string()],
                |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(row.map(|(text, start_cut, end_missing)| JobLog {
            text: String::from_utf8_lossy(&text).into_owned(),
            start_cut,
            end_missing,
        }))
    }

    pub fn job(&self, id: &JobId) -> Result<Option<JobRow>> {
        self.conn()
            .query_row(&format!("{JOB} WHERE id = ?1"), [id.to_string()], job_row)
            .optional()
            .context("read a job")
    }

    /// Every job that isn't over, or of which something may be left on a worker, oldest first. All of them or an error.
    pub fn open_jobs(&self) -> Result<Vec<JobRow>> {
        let c = self.conn();
        let mut q = c.prepare(&format!(
            "{JOB} WHERE removed = 0 ORDER BY created_at, rowid"
        ))?;
        let rows = q.query_map([], job_row)?;
        rows.collect::<rusqlite::Result<_>>()
            .context("read the jobs")
    }

    /// The agent is about to get it. From now on something of it may be on the worker.
    pub fn give_job(&self, id: &JobId, given: &Given<'_>) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET state = ?2, port = ?3, export_path = ?4, agent_hash = ?5,
                 spec = json_set(spec, '$.got', json(?6)) WHERE id = ?1",
            params![
                id.to_string(),
                name(State::Preparing),
                given.port,
                given.export_path,
                given.agent_hash,
                serde_json::to_string(&given.got)?
            ],
        )?;
        Ok(())
    }

    /// The agent never got it, so it waits again.
    pub fn take_job_back(&self, id: &JobId) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET state = ?2, port = NULL, export_path = NULL, agent_hash = NULL,
                 spec = json_remove(spec, '$.got') WHERE id = ?1",
            params![id.to_string(), name(State::Queued)],
        )?;
        Ok(())
    }

    /// The agent has it, so its arguments aren't needed any more. They may hold secrets.
    pub fn forget_job_args(&self, id: &JobId) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET spec = json_remove(spec, '$.args') WHERE id = ?1",
            [id.to_string()],
        )?;
        Ok(())
    }

    pub fn set_job_token(&self, id: &JobId, agent_hash: &[u8]) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET agent_hash = ?2 WHERE id = ?1",
            params![id.to_string(), agent_hash],
        )?;
        Ok(())
    }

    pub fn set_job_state(
        &self,
        id: &JobId,
        state: State,
        started_at: Option<i64>,
        image_id: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET state = ?2, started_at = COALESCE(?3, started_at), image_id = COALESCE(?4, image_id)
             WHERE id = ?1",
            params![id.to_string(), name(state), started_at, image_id],
        )?;
        Ok(())
    }

    /// Only the first one counts. Returns the one that does.
    pub fn decide_job(&self, id: &JobId, outcome: &Outcome) -> Result<Outcome> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE jobs SET outcome = ?2 WHERE id = ?1 AND outcome IS NULL",
            params![id.to_string(), serde_json::to_string(outcome)?],
        )?;
        let stored: Option<String> = tx
            .query_row(
                "SELECT outcome FROM jobs WHERE id = ?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        tx.commit()?;
        let stored = stored.context("the job is gone")?;
        serde_json::from_str(&stored).context("a stored job can't be read")
    }

    /// It is over. `removed`: nothing of it is left on the worker. A test is forgotten then.
    pub fn end_job(&self, id: &JobId, state: State, removed: bool) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE jobs SET state = ?2, removed = ?3, ended_at = COALESCE(ended_at, ?4),
                 spec = json_remove(spec, '$.args') WHERE id = ?1",
            params![id.to_string(), name(state), removed, now()],
        )?;
        tx.execute(
            "DELETE FROM jobs WHERE id = ?1 AND removed = 1 AND json_extract(spec, '$.test') IS NOT NULL",
            [id.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// As if it had ended and its log had been stored so many seconds earlier.
    #[cfg(test)]
    pub fn age_job(&self, id: &JobId, seconds: i64) {
        for (table, column, key) in [("jobs", "ended_at", "id"), ("job_logs", "stored_at", "job")] {
            let sql = format!("UPDATE {table} SET {column} = {column} - ?2 WHERE {key} = ?1");
            let changed = params![id.to_string(), seconds];
            self.conn().execute(&sql, changed).unwrap();
        }
    }

    #[cfg(test)]
    pub fn replace_job_log(&self, id: &JobId, log: &JobLog) {
        let sql = "DELETE FROM job_logs WHERE job = ?1";
        self.conn().execute(sql, [id.to_string()]).unwrap();
        self.store_job_log(id, log).unwrap();
    }

    /// When each port of a machine was used last, for those that were.
    pub fn job_ports(&self, machine: &str) -> Result<Vec<(u16, i64)>> {
        let c = self.conn();
        let mut q = c.prepare(
            "SELECT port, MAX(COALESCE(ended_at, created_at)) FROM jobs
             WHERE machine = ?1 AND port IS NOT NULL GROUP BY port",
        )?;
        let rows = q.query_map([machine], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn store_phase(
    c: &rusqlite::Connection,
    machine: &str,
    phase: Option<(Phase, i64)>,
) -> rusqlite::Result<usize> {
    c.execute(
        "UPDATE machine_power SET phase = ?2, phase_at = ?3 WHERE machine = ?1",
        params![machine, phase.map(|p| p.0.name()), phase.map(|p| p.1)],
    )
}

/// For lists that people look at: one bad row mustn't hide the others.
fn readable(rows: impl Iterator<Item = rusqlite::Result<ListedJob>>) -> Result<Vec<ListedJob>> {
    let mut all = vec![];
    for row in rows {
        match row {
            Err(rusqlite::Error::FromSqlConversionFailure(..)) => {
                tracing::warn!("a stored job can't be read, and isn't in the list");
            }
            row => all.push(row?),
        }
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::testing;
    use driftwatch_proto::Reason;

    fn id(c: char) -> JobId {
        JobId::try_from(c.to_string().repeat(32)).unwrap()
    }

    fn spec() -> Spec {
        serde_json::from_value(serde_json::json!({
            "version": 1, "machine": "nas", "image": "a", "args": ["--token", "hunter2"],
            "user": {"ids": {"uid": 1, "gid": 1}},
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn the_first_outcome_counts_and_args_go() {
        let t = testing::app(None).await;
        let db = &t.app.db;
        let job = id('a');
        db.insert_job(&job, (1, "key"), "nas", &spec(), b"r")
            .unwrap();
        let row = db.job(&job).unwrap().unwrap();
        assert_eq!(row.state, State::Queued);
        assert_eq!(row.spec.args.len(), 2);

        let got = Got {
            cpus: 1.5,
            memory_mb: 512,
            timeout: 60,
        };
        let given = Given {
            port: 20490,
            export_path: "/x",
            agent_hash: b"a",
            got,
        };
        db.give_job(&job, &given).unwrap();
        db.forget_job_args(&job).unwrap();
        let row = db.job(&job).unwrap().unwrap();
        assert_eq!(row.got, Some(got), "forgotten with the arguments");
        assert_eq!((row.state, row.port), (State::Preparing, Some(20490)));
        assert!(row.spec.args.is_empty());

        let lost = Outcome::failed(State::Lost, Reason::SubmitterAway, "away");
        let other = Outcome::failed(State::Cancelled, Reason::Internal, "no");
        assert_eq!(db.decide_job(&job, &lost).unwrap(), lost);
        assert_eq!(db.decide_job(&job, &other).unwrap(), lost);
        assert_eq!(db.open_jobs().unwrap().len(), 1);
        db.end_job(&job, State::Lost, false).unwrap();
        assert_eq!(db.open_jobs().unwrap().len(), 1, "something may be left");
        db.end_job(&job, State::Lost, true).unwrap();
        assert!(db.open_jobs().unwrap().is_empty());
        assert_eq!(db.job_ports("nas").unwrap()[0].0, 20490);

        // A job that never started has its arguments removed at its end.
        let job = id('b');
        db.insert_job(&job, (1, "key"), "nas", &spec(), b"r")
            .unwrap();
        db.end_job(&job, State::Lost, true).unwrap();
        assert!(db.job(&job).unwrap().unwrap().spec.args.is_empty());
    }

    /// What is checked last, together with storing it.
    #[tokio::test]
    async fn a_machine_is_turned_off_once_for_each_start() {
        let t = testing::app(None).await;
        let db = &t.app.db;
        assert_eq!(db.turned_on_at("nas").unwrap(), None);
        assert!(!db.begin_job_stop("nas", 100, 900).unwrap());
        db.set_job_machine("nas", &MachineSettings::default())
            .unwrap();
        assert!(!db.begin_job_stop("nas", 100, 900).unwrap(), "by nobody");
        db.set_turned_on_at("nas", 100);
        assert!(!db.begin_job_stop("nas", 99, 900).unwrap(), "another start");
        let job = id('a');
        db.insert_job(&job, (1, "key"), "nas", &spec(), b"r")
            .unwrap();
        assert!(!db.begin_job_stop("nas", 100, 900).unwrap(), "a job waits");
        db.end_job(&job, State::Lost, false).unwrap();
        assert!(!db.begin_job_stop("nas", 100, 900).unwrap(), "it is there");
        db.end_job(&job, State::Lost, true).unwrap();
        assert!(!db.job_stopped("nas", 100).unwrap());
        assert!(db.begin_job_stop("nas", 100, 900).unwrap());
        assert!(!db.begin_job_stop("nas", 100, 901).unwrap(), "twice");
        assert!(db.job_stopped("nas", 100).unwrap());
        db.undo_job_stop("nas", None).unwrap();
        assert!(db.begin_job_stop("nas", 100, 902).unwrap());
        // The next start is another one.
        db.set_turned_on_at("nas", 2000);
        assert!(!db.job_stopped("nas", 2000).unwrap());
        assert!(db.begin_job_stop("nas", 2000, 3000).unwrap());
        db.turned_by_hand("nas", Some((Phase::Starting, 4000)), 4000)
            .unwrap();
        assert!(!db.begin_job_stop("nas", 2000, 5000).unwrap(), "by hand");
    }

    #[tokio::test]
    async fn a_log_without_its_end_is_replaced_by_a_better_one() {
        let t = testing::app(None).await;
        let db = &t.app.db;
        let job = id('a');
        db.insert_job(&job, (1, "key"), "nas", &spec(), b"r")
            .unwrap();
        let log = |text: &str, end_missing| JobLog {
            text: text.into(),
            start_cut: false,
            end_missing,
        };
        let stored = || db.job_log(&job).unwrap().unwrap();
        assert!(!db.has_whole_job_log(&job).unwrap());
        let half = log("o1 a\no2 b\n", true);
        db.store_job_log(&job, &half).unwrap();
        db.store_job_log(&job, &log("", true)).unwrap();
        assert_eq!(stored(), half, "the second try got less");
        assert!(!db.has_whole_job_log(&job).unwrap());
        let whole = log("o2 b\n", false);
        db.store_job_log(&job, &whole).unwrap();
        assert_eq!(stored(), whole);
        assert!(db.has_whole_job_log(&job).unwrap());
        db.store_job_log(&job, &log("o1 a\no2 b\no3 c\n", false))
            .unwrap();
        assert_eq!(stored(), whole, "it is written once");

        // A new machine may get the same id.
        db.delete_agent("nas").unwrap();
        assert!(db.job(&job).unwrap().is_none() && db.job_log(&job).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_job_that_cannot_be_read_is_an_error() {
        let t = testing::app(None).await;
        let db = &t.app.db;
        db.insert_job(&id('a'), (1, "key"), "nas", &spec(), b"r")
            .unwrap();
        db.insert_job(&id('b'), (1, "key"), "nas", &spec(), b"r")
            .unwrap();
        assert_eq!(db.open_jobs().unwrap().len(), 2);
        db.conn()
            .execute(
                "UPDATE jobs SET spec = '{\"hunter2\"' WHERE id LIKE 'b%'",
                [],
            )
            .unwrap();
        // Half a list would make the agent remove the other half.
        let error = format!("{:#}", db.open_jobs().unwrap_err());
        assert!(!error.contains("hunter2"), "{error}");
        // But people can still see the other ones.
        assert_eq!(db.listed_open_jobs().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_test_is_alone_and_leaves_no_row() {
        let t = testing::app(None).await;
        let db = &t.app.db;
        let (job, test) = (id('a'), id('b'));
        let insert = || db.insert_test(&test, "nas", &spec()).unwrap();
        // Anything that is or may be on the machine is in its way, also a job that is over.
        db.insert_job(&job, (1, "key"), "nas", &spec(), b"r")
            .unwrap();
        assert!(matches!(insert(), Err(NoTest::Busy)));
        db.end_job(&job, State::Lost, false).unwrap();
        assert!(matches!(insert(), Err(NoTest::Busy)));
        db.end_job(&job, State::Lost, true).unwrap();
        assert!(insert().unwrap().test);
        assert!(matches!(
            db.insert_test(&id('c'), "nas", &spec()).unwrap(),
            Err(NoTest::Busy)
        ));
        // Another machine has nothing to do with it.
        let other = db.insert_test(&id('c'), "other", &spec()).unwrap();
        assert!(other.is_ok());

        let open = db.open_jobs().unwrap();
        assert!(open.iter().all(|r| r.test) && open.len() == 2);
        assert!(db.listed_open_jobs().unwrap().is_empty());
        assert!(db.listed_job(&test).unwrap().is_none());
        db.end_job(&test, State::Failed, false).unwrap();
        assert!(db.job(&test).unwrap().is_some(), "something is left of it");
        db.end_job(&test, State::Failed, true).unwrap();
        assert!(db.job(&test).unwrap().is_none());
        assert!(db.job(&job).unwrap().is_some());
    }

    #[tokio::test]
    async fn key_ids_are_never_used_again() {
        let t = testing::app(None).await;
        let db = &t.app.db;
        let insert = |h: &[u8]| {
            let id = db.insert_job_key("k", h, "abcd", "{}", now() + 9999, 2);
            id.unwrap()
        };
        let first = insert(b"1").unwrap();
        let second = insert(b"2").unwrap();
        assert!(insert(b"3").is_none(), "at most two");
        assert!(db.delete_job_key(second).unwrap());
        let third = insert(b"3").unwrap();
        assert!(third > second && second > first);
    }
}
