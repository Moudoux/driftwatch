//! SQLite storage for the control server: CA, agents, passkeys, linked OIDC
//! identities, sessions and invites. Queries are tiny, so a mutex-guarded
//! connection is plenty.
//!
//! The schema only ever grows with `CREATE TABLE IF NOT EXISTS`, so opening an
//! older database adds the new tables and leaves existing rows untouched.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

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
"#;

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
        Ok(self
            .conn()
            .execute("DELETE FROM agents WHERE id = ?1", [id])?
            > 0)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A database from before single sign-on keeps its CA, passkeys and
    /// sessions when it is opened by this version.
    #[test]
    fn upgrade_keeps_existing_rows() {
        let dir = std::env::temp_dir().join(format!("driftwatch-db-{}", now()));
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
