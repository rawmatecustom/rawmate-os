//! Persistence seam for the reference ingest server.
//!
//! The server keeps installations, tokens, and rate-limit buckets in memory
//! (it is a local reference implementation, not a production service), but
//! accepted events and the dedupe set can be backed by a durable store via
//! the [`Store`] trait. Two implementations ship:
//!
//! - [`MemoryStore`] — pure in-memory default; everything vanishes on restart.
//! - [`SqliteStore`] — SQLite-backed; survives restarts. Enable it by setting
//!   `RAWMATE_SERVER_DB=/path/to/file.db` (used by [`crate::state`]) or by
//!   passing it to [`crate::state_with_store`].
//!
//! Every accepted event is scrubbed with [`rawmate_config::redact_secrets`]
//! before it is stored, so neither the in-memory collection nor the SQLite
//! table retains credentials that arrived inside an event payload.

use anyhow::{Context, Result};
use rawmate_agent_protocol::EventEnvelope;
use rawmate_config::redact_secrets;
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

/// Backing store for dedupe keys and accepted events.
///
/// All methods are synchronous; the reference server's write volume is small
/// enough that blocking briefly inside a handler is acceptable. Implementations
/// must be `Send + Sync` so the store can live in shared `AppState`.
pub trait Store: Send + Sync {
    /// Returns `true` if `(installation_id, idempotency_key)` has been seen.
    fn is_seen(&self, installation_id: &str, idempotency_key: &str) -> Result<bool>;

    /// Atomically records `(installation_id, idempotency_key)`.
    ///
    /// Returns `Ok(true)` when the key was newly inserted, `Ok(false)` when it
    /// was already present (concurrent duplicate). Only call this for events
    /// that passed validation.
    fn record_seen(&self, installation_id: &str, idempotency_key: &str) -> Result<bool>;

    /// Persists a fully validated, accepted event envelope.
    ///
    /// Implementations must persist the envelope with secret-shaped values
    /// scrubbed (see [`redact_event`]): the stored row is the durable copy and
    /// outlives the request, so raw credentials must never reach memory or
    /// disk, whichever backend is configured.
    fn insert_event(&self, event: &EventEnvelope) -> Result<()>;

    /// Returns up to `limit` persisted events in insertion order.
    fn list_events(&self, limit: usize) -> Result<Vec<EventEnvelope>>;

    /// Total number of persisted events.
    fn count_events(&self) -> Result<usize>;
}

/// Serializes `event` and scrubs secret-shaped values before persistence.
///
/// This is the single ingest boundary both stores funnel through, so the
/// durable copy does not depend on which backend is configured.
/// [`redact_secrets`] replaces values of secret-named env vars (`*_API_KEY`,
/// `*_TOKEN`, `*_SECRET`, `*_KEY`) and token-shaped substrings (`rmt_`, `sk-`)
/// with `[REDACTED]`.
fn redacted_envelope_json(event: &EventEnvelope) -> Result<String> {
    let json = serde_json::to_string(event).context("serialize event envelope")?;
    Ok(redact_secrets(&json))
}

/// `event` with secrets scrubbed, re-parsed so [`MemoryStore`] holds the same
/// redacted shape that [`SqliteStore`] returns from [`Store::list_events`].
fn redact_event(event: &EventEnvelope) -> Result<EventEnvelope> {
    let json = redacted_envelope_json(event)?;
    serde_json::from_str(&json).context("parse redacted event envelope")
}

/// Pure in-memory store — the default for [`crate::state`].
#[derive(Default)]
pub struct MemoryStore {
    seen: Mutex<HashSet<(String, String)>>,
    events: Mutex<Vec<EventEnvelope>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Store for MemoryStore {
    fn is_seen(&self, installation_id: &str, idempotency_key: &str) -> Result<bool> {
        Ok(self
            .seen
            .lock()
            .unwrap()
            .contains(&(installation_id.to_string(), idempotency_key.to_string())))
    }

    fn record_seen(&self, installation_id: &str, idempotency_key: &str) -> Result<bool> {
        Ok(self
            .seen
            .lock()
            .unwrap()
            .insert((installation_id.to_string(), idempotency_key.to_string())))
    }

    fn insert_event(&self, event: &EventEnvelope) -> Result<()> {
        self.events.lock().unwrap().push(redact_event(event)?);
        Ok(())
    }

    fn list_events(&self, limit: usize) -> Result<Vec<EventEnvelope>> {
        Ok(self
            .events
            .lock()
            .unwrap()
            .iter()
            .take(limit)
            .cloned()
            .collect())
    }

    fn count_events(&self) -> Result<usize> {
        Ok(self.events.lock().unwrap().len())
    }
}

const SQLITE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS seen (
    installation_id TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    created_at     TEXT NOT NULL,
    PRIMARY KEY (installation_id, idempotency_key)
);
CREATE TABLE IF NOT EXISTS events (
    event_id         TEXT PRIMARY KEY,
    installation_id  TEXT NOT NULL,
    envelope         TEXT NOT NULL,
    created_at       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_events_installation ON events(installation_id);
";

/// SQLite-backed store. Dedupe keys and accepted event envelopes are durable.
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    /// Opens (creating if needed) the database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path).context("open sqlite store")?;
        conn.execute_batch(SQLITE_SCHEMA)
            .context("init sqlite schema")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Opens a private in-memory SQLite database (useful for tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("open in-memory sqlite")?;
        conn.execute_batch(SQLITE_SCHEMA)
            .context("init sqlite schema")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }
}

impl Store for SqliteStore {
    fn is_seen(&self, installation_id: &str, idempotency_key: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM seen WHERE installation_id = ?1 AND idempotency_key = ?2",
            params![installation_id, idempotency_key],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    fn record_seen(&self, installation_id: &str, idempotency_key: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO seen (installation_id, idempotency_key, created_at)
             VALUES (?1, ?2, ?3)",
            params![installation_id, idempotency_key, now],
        )?;
        Ok(inserted > 0)
    }

    fn insert_event(&self, event: &EventEnvelope) -> Result<()> {
        // Redact before the value touches the database, not on read-back.
        let envelope = redacted_envelope_json(event)?;
        let installation_id = event.installation_id.clone().unwrap_or_default();
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO events (event_id, installation_id, envelope, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![event.event_id, installation_id, envelope, now],
        )?;
        Ok(())
    }

    fn list_events(&self, limit: usize) -> Result<Vec<EventEnvelope>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT envelope FROM events ORDER BY rowid LIMIT ?1")?;
        let rows = stmt
            .query_map(params![limit as i64], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|raw| serde_json::from_str::<EventEnvelope>(&raw).ok())
            .collect())
    }

    fn count_events(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
        Ok(n as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_protocol::{Provenance, ProvenanceMethod, Visibility};
    use serde_json::json;

    /// One secret per test with its own env name/value (name must end in _API_KEY etc. — that suffix is what makes redact_secrets treat the value as secret); per-test names avoid guard races on the global process env.
    const MEM_ENV_NAME: &str = "RAWMATE_TEST_MEM_API_KEY";
    const MEM_ENV_VALUE: &str = "env-api-key-memo-3b1d";
    const MEM_TOKEN: &str = "rmt_live_mem_0123456789abcdef";

    const SQL_ENV_NAME: &str = "RAWMATE_TEST_SQL_API_KEY";
    const SQL_ENV_VALUE: &str = "env-api-key-sqlite-9c4f";
    const SQL_TOKEN: &str = "rmt_live_sql_0123456789abcdef";

    /// Removes the test env var when the test ends.
    struct EnvGuard {
        name: &'static str,
    }

    impl EnvGuard {
        fn set(name: &'static str, value: &str) -> Self {
            // SAFETY: test-only, unique name per test, value removed on drop.
            std::env::set_var(name, value);
            Self { name }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.name);
        }
    }

    fn sample_event(idem: &str) -> EventEnvelope {
        let mut e = EventEnvelope::new(
            "agent",
            None,
            "company.discovered",
            "company",
            "example.com",
            json!({"name": "example"}),
            Provenance {
                source: "test".into(),
                method: ProvenanceMethod::UserInput,
                evidence_refs: vec![],
                confidence: None,
                inferred: false,
            },
            Visibility::Private,
        );
        e.installation_id = Some("install-1".into());
        e.idempotency_key = idem.into();
        e
    }

    /// Event carrying two kinds of secrets: an env-var value and a token
    /// prefix, both nested inside the payload.
    fn secret_event(idem: &str, env_value: &str, token: &str) -> EventEnvelope {
        let mut e = sample_event(idem);
        e.payload = json!({
            "name": "example",
            "provider_api_key": env_value,
            "install_token": token,
            "source": "import"
        });
        e
    }

    /// Both the env-var value and the token prefix must be gone from the
    /// serialized form, with `[REDACTED]` in their place; non-secret fields
    /// must be untouched.
    fn assert_redacted(stored: &EventEnvelope, idem: &str, secrets: &[&str]) {
        let json = serde_json::to_string(stored).expect("serialize stored envelope");
        for secret in secrets {
            assert!(
                !json.contains(secret),
                "secret leaked into stored envelope: {json}"
            );
        }
        assert!(
            json.contains("[REDACTED]"),
            "expected [REDACTED] markers in stored envelope: {json}"
        );
        // Non-secret fields must survive redaction untouched.
        assert_eq!(stored.idempotency_key, idem);
        assert_eq!(stored.event_type, "company.discovered");
        assert_eq!(stored.payload["name"], "example");
        assert_eq!(stored.payload["source"], "import");
    }

    #[test]
    fn memory_store_redacts_secrets_before_persisting() {
        let _env = EnvGuard::set(MEM_ENV_NAME, MEM_ENV_VALUE);
        let store = MemoryStore::new();
        let event = secret_event("redact-mem", MEM_ENV_VALUE, MEM_TOKEN);
        store.insert_event(&event).unwrap();

        let stored = store.list_events(10).unwrap();
        assert_eq!(stored.len(), 1);
        assert_redacted(&stored[0], "redact-mem", &[MEM_ENV_VALUE, MEM_TOKEN]);

        // Redaction must not over-scrub ordinary events.
        let clean = sample_event("clean-mem");
        store.insert_event(&clean).unwrap();
        let back = store.list_events(10).unwrap();
        assert_eq!(back.len(), 2);
        let clean_stored = back
            .iter()
            .find(|e| e.idempotency_key == "clean-mem")
            .expect("clean event missing");
        assert_eq!(clean_stored.payload, clean.payload);
        assert!(!serde_json::to_string(clean_stored)
            .unwrap()
            .contains("[REDACTED]"));
    }

    #[test]
    fn sqlite_store_redacts_secrets_before_persisting() {
        let _env = EnvGuard::set(SQL_ENV_NAME, SQL_ENV_VALUE);
        let store = SqliteStore::open_in_memory().unwrap();
        let event = secret_event("redact-sql", SQL_ENV_VALUE, SQL_TOKEN);
        store.insert_event(&event).unwrap();
        store.insert_event(&event).unwrap(); // same event_id: replace, not duplicate
        assert_eq!(store.count_events().unwrap(), 1);

        let stored = store.list_events(10).unwrap();
        assert_eq!(stored.len(), 1);
        assert_redacted(&stored[0], "redact-sql", &[SQL_ENV_VALUE, SQL_TOKEN]);

        // The write itself must be redacted: read the raw column, not the
        // deserialized view, so a read-side scrub would not mask a leak.
        let conn = store.conn.lock().unwrap();
        let raw: String = conn
            .query_row("SELECT envelope FROM events", [], |r| r.get(0))
            .unwrap();
        assert!(
            !raw.contains(SQL_ENV_VALUE),
            "raw sqlite row leaks secret: {raw}"
        );
        assert!(
            !raw.contains(SQL_TOKEN),
            "raw sqlite row leaks token: {raw}"
        );
        assert!(
            raw.contains("[REDACTED]"),
            "raw sqlite row missing [REDACTED]: {raw}"
        );
    }
}
