//! Storage of jobs: the keys that may submit them, the machines that run them, and the jobs themselves.
//!
//! What may grow is JSON, since a table can't get new columns (see `db.rs`).

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::de::DeserializeOwned;

use super::{Db, now};
use crate::control::jobs::{MachineSettings, Outcome, Spec};
use crate::jobs::JobId;
use driftwatch_proto::State;

/// How long a job is kept after its end, and a key after it expired.
const KEEP: i64 = 30 * 86_400;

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
    pub resume_hash: Vec<u8>,
    pub created_at: i64,
    pub started_at: Option<i64>,
}

/// What is stored right before the agent gets a job.
pub struct Given<'a> {
    pub port: u16,
    pub export_path: &'a str,
    pub agent_hash: &'a [u8],
}

const KEY: &str =
    "SELECT id, name, hint, permissions, created_at, expires_at, last_used_at FROM job_keys";
const JOB: &str = "SELECT id, key_id, machine, spec, state, outcome, port, export_path, resume_hash, created_at, started_at FROM jobs";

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

/// A job that can't be read is an error, never left out: the agent removes every job that isn't in the list it gets.
fn job_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobRow> {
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
    let outcome: Option<String> = r.get(5)?;
    Ok(JobRow {
        id: json(0, &format!("{:?}", r.get::<_, String>(0)?))?,
        key_id: r.get(1)?,
        machine: r.get(2)?,
        spec: json(3, &r.get::<_, String>(3)?)?,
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

    // ---- jobs ----

    pub fn insert_job(
        &self,
        id: &JobId,
        key: (i64, &str),
        machine: &str,
        spec: &Spec,
        resume_hash: &[u8],
    ) -> Result<()> {
        let now = now();
        let c = self.conn();
        c.execute(
            "DELETE FROM jobs WHERE ended_at < ?1 AND removed = 1",
            [now - KEEP],
        )?;
        c.execute(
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
                now
            ],
        )?;
        Ok(())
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
            "UPDATE jobs SET state = ?2, port = ?3, export_path = ?4, agent_hash = ?5 WHERE id = ?1",
            params![
                id.to_string(),
                name(State::Preparing),
                given.port,
                given.export_path,
                given.agent_hash
            ],
        )?;
        Ok(())
    }

    /// The agent never got it, so it waits again.
    pub fn take_job_back(&self, id: &JobId) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET state = ?2, port = NULL, export_path = NULL, agent_hash = NULL WHERE id = ?1",
            params![id.to_string(), name(State::Queued)],
        )?;
        Ok(())
    }

    /// The agent has it, so its arguments aren't needed any more. They may hold secrets.
    pub fn forget_job_args(&self, id: &JobId, spec: &Spec) -> Result<()> {
        let mut spec = spec.clone();
        spec.args.clear();
        self.conn().execute(
            "UPDATE jobs SET spec = ?2 WHERE id = ?1",
            params![id.to_string(), serde_json::to_string(&spec)?],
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

    /// It is over. `removed`: nothing of it is left on the worker.
    pub fn end_job(&self, id: &JobId, state: State, removed: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET state = ?2, removed = ?3, ended_at = COALESCE(ended_at, ?4),
                 spec = json_remove(spec, '$.args') WHERE id = ?1",
            params![id.to_string(), name(state), removed, now()],
        )?;
        Ok(())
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

        let given = Given {
            port: 20490,
            export_path: "/x",
            agent_hash: b"a",
        };
        db.give_job(&job, &given).unwrap();
        db.forget_job_args(&job, &spec()).unwrap();
        let row = db.job(&job).unwrap().unwrap();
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
