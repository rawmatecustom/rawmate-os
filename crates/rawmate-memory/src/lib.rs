//! Local persistence: SQLite via rusqlite (bundled — hermetic builds, no DB
//! needed at compile time). Stores agent runs, steps, events, and KV state.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::Mutex;
use uuid::Uuid;

const MIGRATIONS: &[&str] = &[
    r#"
    CREATE TABLE IF NOT EXISTS runs (
        id TEXT PRIMARY KEY,
        agent_id TEXT NOT NULL,
        agent_version TEXT,
        kind TEXT NOT NULL DEFAULT 'chat',
        status TEXT NOT NULL DEFAULT 'queued',
        input TEXT NOT NULL DEFAULT '{}',
        output TEXT,
        error TEXT,
        steps TEXT NOT NULL DEFAULT '[]',
        tokens_in INTEGER,
        tokens_out INTEGER,
        model TEXT,
        provider TEXT,
        created_at TEXT NOT NULL,
        started_at TEXT,
        finished_at TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_runs_agent ON runs(agent_id, created_at DESC);
    CREATE INDEX IF NOT EXISTS idx_runs_status ON runs(status);

    CREATE TABLE IF NOT EXISTS events (
        event_id TEXT PRIMARY KEY,
        idempotency_key TEXT NOT NULL,
        agent_id TEXT NOT NULL,
        agent_version TEXT,
        event_type TEXT NOT NULL,
        entity_type TEXT NOT NULL,
        entity_id TEXT NOT NULL,
        payload TEXT NOT NULL,
        provenance TEXT NOT NULL,
        visibility TEXT NOT NULL,
        license_scope TEXT NOT NULL DEFAULT 'private',
        synced INTEGER NOT NULL DEFAULT 0,
        created_at TEXT NOT NULL,
        occurred_at TEXT,
        observed_at TEXT,
        sharing_policy TEXT,
        consent_reference TEXT,
        UNIQUE(agent_id, idempotency_key)
    );
    CREATE INDEX IF NOT EXISTS idx_events_unsynced ON events(synced) WHERE synced = 0;
    CREATE INDEX IF NOT EXISTS idx_events_type ON events(event_type, created_at DESC);

    CREATE TABLE IF NOT EXISTS kv (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );
    "#,
    // Indexes supporting run/event retention pruning and per-agent listing.
    r#"
    CREATE INDEX IF NOT EXISTS idx_runs_created ON runs(created_at);
    CREATE INDEX IF NOT EXISTS idx_events_created ON events(created_at);
    "#,
];

#[derive(Debug, Clone)]
pub struct RunRecord {
    pub id: String,
    pub agent_id: String,
    pub agent_version: Option<String>,
    pub kind: String,
    pub status: String,
    pub input: Value,
    pub output: Option<Value>,
    pub error: Option<String>,
    pub steps: Value,
    pub tokens_in: Option<u64>,
    pub tokens_out: Option<u64>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct StoredEvent {
    pub event_id: String,
    pub idempotency_key: String,
    pub agent_id: String,
    pub agent_version: Option<String>,
    pub event_type: String,
    pub entity_type: String,
    pub entity_id: String,
    pub payload: Value,
    pub provenance: Value,
    pub visibility: String,
    pub license_scope: String,
    pub synced: bool,
    pub created_at: DateTime<Utc>,
    /// When the event happened, as declared by the producer. Older rows (and
    /// any row written before this column existed) fall back to `created_at`.
    pub occurred_at: DateTime<Utc>,
    /// When the local runtime observed/emitted the event (audit time).
    pub observed_at: DateTime<Utc>,
    pub sharing_policy: Option<String>,
    pub consent_reference: Option<String>,
}

impl StoredEvent {
    /// Rebuild the wire-format `EventEnvelope` for sync. `installation_id`
    /// is stamped at push time (assigned centrally, not stored per event).
    /// Shared by every sync destination so the queued row is the single
    /// source of truth for what gets uploaded.
    pub fn to_envelope(
        &self,
        installation_id: Option<&str>,
    ) -> anyhow::Result<rawmate_agent_protocol::EventEnvelope> {
        serde_json::from_value(serde_json::json!({
            "schema_version": rawmate_agent_protocol::EVENT_SCHEMA_VERSION,
            "event_id": self.event_id,
            "idempotency_key": self.idempotency_key,
            "agent_id": self.agent_id,
            "agent_version": self.agent_version,
            "event_type": self.event_type,
            "entity": {"type": self.entity_type, "id": self.entity_id},
            "occurred_at": self.occurred_at.to_rfc3339(),
            "observed_at": self.observed_at.to_rfc3339(),
            "payload": self.payload,
            "provenance": self.provenance,
            "visibility": self.visibility,
            "license_scope": self.license_scope,
            "sharing_policy": self.sharing_policy,
            "consent_reference": self.consent_reference,
            "installation_id": installation_id,
        }))
        .map_err(|err| anyhow::anyhow!("reconstruct event {}: {err}", self.event_id))
    }
}

/// Point-in-time stats for the local event queue (synced vs pending).
#[derive(Debug, Clone, Default)]
pub struct EventQueueStats {
    /// Events with `synced = 0` awaiting upload.
    pub pending: u64,
    /// Events already marked synced.
    pub synced: u64,
    /// `created_at` of the oldest pending event, if any.
    pub oldest_pending: Option<DateTime<Utc>>,
    /// Pending event counts grouped by `event_type`,
    /// ordered by count descending then type name.
    pub pending_by_type: Vec<(String, u64)>,
}

/// Token usage rolled up across runs, grouped by provider/model.
#[derive(Debug, Clone)]
pub struct TokenUsageRow {
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Number of runs contributing token counts to this group.
    pub runs: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

/// Rows deleted by [`Memory::prune_older_than`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneResult {
    pub runs_deleted: u64,
    /// Only *synced* events are pruned; unsynced events are never deleted
    /// by retention so queued uploads cannot be silently lost.
    pub events_deleted: u64,
}

pub struct Memory {
    conn: Mutex<Connection>,
}

fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .any(|name| name.ok().as_deref() == Some(column));
    if !exists {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
            [],
        )?;
    }
    Ok(())
}

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

impl Memory {
    /// Open (or create) the database at `path`. `:memory:` works for tests.
    /// Parent directories are created automatically.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path != Path::new(":memory:") {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("create db dir {}", parent.display()))?;
                }
            }
        }
        let conn = Connection::open(path).context("open sqlite")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mem = Self {
            conn: Mutex::new(conn),
        };
        mem.migrate()?;
        Ok(mem)
    }

    pub fn in_memory() -> Result<Self> {
        Self::open(":memory:")
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        for sql in MIGRATIONS {
            conn.execute_batch(sql).context("migration")?;
        }
        // Additive migration for databases created before agent_version existed.
        ensure_column(&conn, "events", "agent_version", "TEXT")?;
        // Additive migration for databases created before event times were
        // queued separately. Older rows have NULL and fall back to created_at
        // when read.
        ensure_column(&conn, "events", "occurred_at", "TEXT")?;
        ensure_column(&conn, "events", "observed_at", "TEXT")?;
        ensure_column(&conn, "events", "sharing_policy", "TEXT")?;
        ensure_column(&conn, "events", "consent_reference", "TEXT")?;
        Ok(())
    }

    // ---------- Runs ----------

    pub fn create_run(
        &self,
        agent_id: &str,
        agent_version: Option<&str>,
        kind: &str,
        input: &Value,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO runs (id, agent_id, agent_version, kind, status, input, created_at)
             VALUES (?1,?2,?3,?4,'queued',?5,?6)",
            params![id, agent_id, agent_version, kind, input.to_string(), now()],
        )?;
        Ok(id)
    }

    pub fn start_run(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE runs SET status='running', started_at=?1 WHERE id=?2",
            params![now(), id],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_run(
        &self,
        id: &str,
        status: &str,
        output: Option<&Value>,
        error: Option<&str>,
        steps: &Value,
        tokens_in: Option<u64>,
        tokens_out: Option<u64>,
        model: Option<&str>,
        provider: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE runs SET status=?1, output=?2, error=?3, steps=?4,
             tokens_in=?5, tokens_out=?6, model=?7, provider=?8, finished_at=?9
             WHERE id=?10",
            params![
                status,
                output.map(|v| v.to_string()),
                error,
                steps.to_string(),
                tokens_in.map(|v| v as i64),
                tokens_out.map(|v| v as i64),
                model,
                provider,
                now(),
                id,
            ],
        )?;
        Ok(())
    }

    pub fn get_run(&self, id: &str) -> Result<Option<RunRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT id, agent_id, agent_version, kind, status, input, output, error,
                        steps, tokens_in, tokens_out, model, provider,
                        created_at, started_at, finished_at
                 FROM runs WHERE id=?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<i64>>(9)?,
                        r.get::<_, Option<i64>>(10)?,
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, Option<String>>(12)?,
                        r.get::<_, String>(13)?,
                        r.get::<_, Option<String>>(14)?,
                        r.get::<_, Option<String>>(15)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|t| RunRecord {
            id: t.0,
            agent_id: t.1,
            agent_version: t.2,
            kind: t.3,
            status: t.4,
            input: serde_json::from_str(&t.5).unwrap_or(Value::Null),
            output: t.6.and_then(|s| serde_json::from_str(&s).ok()),
            error: t.7,
            steps: serde_json::from_str(&t.8).unwrap_or(Value::Array(vec![])),
            tokens_in: t.9.map(|v| v as u64),
            tokens_out: t.10.map(|v| v as u64),
            model: t.11,
            provider: t.12,
            created_at: parse_ts(&t.13).unwrap_or_else(Utc::now),
            started_at: t.14.as_deref().and_then(parse_ts),
            finished_at: t.15.as_deref().and_then(parse_ts),
        }))
    }

    pub fn list_runs(&self, limit: usize) -> Result<Vec<RunRecord>> {
        // Collect ids under the lock, then release it before per-row reads:
        // holding the connection mutex while calling get_run() (which takes
        // the same non-reentrant mutex) would deadlock.
        let ids = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare("SELECT id FROM runs ORDER BY created_at DESC LIMIT ?1")?;
            let ids: Vec<String> = stmt
                .query_map(params![limit as i64], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            ids
        };
        let mut out = Vec::new();
        for id in ids {
            if let Some(r) = self.get_run(&id)? {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Steps recorded for a run, in the order they were appended.
    /// Returns `None` if the run does not exist; `Some(Value::Array)`
    /// (possibly empty) otherwise.
    pub fn get_run_steps(&self, id: &str) -> Result<Option<Value>> {
        let conn = self.conn.lock().unwrap();
        let steps: Option<String> = conn
            .query_row("SELECT steps FROM runs WHERE id=?1", params![id], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(steps.map(|s| serde_json::from_str(&s).unwrap_or(Value::Array(vec![]))))
    }

    /// Runs for a single agent, newest first.
    pub fn list_runs_by_agent(&self, agent_id: &str, limit: usize) -> Result<Vec<RunRecord>> {
        // Same mutex discipline as list_runs: collect ids, release the lock,
        // then hydrate via get_run().
        let ids = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT id FROM runs WHERE agent_id=?1 ORDER BY created_at DESC LIMIT ?2",
            )?;
            let ids: Vec<String> = stmt
                .query_map(params![agent_id, limit as i64], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            ids
        };
        let mut out = Vec::new();
        for id in ids {
            if let Some(r) = self.get_run(&id)? {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Most recently created run for `agent_id`, if any.
    pub fn get_latest_run(&self, agent_id: &str) -> Result<Option<RunRecord>> {
        Ok(self.list_runs_by_agent(agent_id, 1)?.into_iter().next())
    }

    /// Run counts grouped by `status`, ordered by status name.
    pub fn count_runs_by_status(&self) -> Result<Vec<(String, u64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT status, COUNT(*) FROM runs GROUP BY status ORDER BY status")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().map(|(s, c)| (s, c as u64)).collect())
    }

    // ---------- Events ----------

    pub fn insert_event(
        &self,
        e: &rawmate_agent_protocol::EventEnvelope,
        payload_json: &str,
        provenance_json: &str,
    ) -> Result<bool> {
        // Defense in depth: redact secret-shaped strings at the persistence
        // boundary so no caller (CLI, runtime, sync, tests) can store them.
        let payload_json = rawmate_config::redact_secrets(payload_json);
        let provenance_json = rawmate_config::redact_secrets(provenance_json);
        let conn = self.conn.lock().unwrap();
        let vis = serde_json::to_string(&e.visibility)?;
        let vis = vis.trim_matches('"').to_string();
        let lic = serde_json::to_string(&e.license_scope)?;
        let lic = lic.trim_matches('"').to_string();
        let n = conn.execute(
            "INSERT OR IGNORE INTO events
             (event_id, idempotency_key, agent_id, agent_version, event_type, entity_type, entity_id,
              payload, provenance, visibility, license_scope, synced, created_at,
              occurred_at, observed_at, sharing_policy, consent_reference)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0,?12,?13,?14,?15,?16)",
            params![
                e.event_id,
                e.idempotency_key,
                e.agent_id,
                e.agent_version.clone(),
                e.event_type,
                e.entity.entity_type,
                e.entity.id,
                payload_json,
                provenance_json,
                vis,
                lic,
                now(),
                e.occurred_at.map(|d| d.to_rfc3339()),
                e.observed_at.to_rfc3339(),
                e.sharing_policy.as_deref(),
                e.consent_reference.as_deref(),
            ],
        )?;
        Ok(n > 0)
    }

    pub fn unsynced_events(&self, limit: usize) -> Result<Vec<StoredEvent>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT event_id, idempotency_key, agent_id, agent_version, event_type,
                    entity_type, entity_id, payload, provenance, visibility, license_scope,
                    synced, created_at, occurred_at, observed_at, sharing_policy, consent_reference
             FROM events WHERE synced = 0 ORDER BY created_at LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                let created_at = parse_ts(&r.get::<_, String>(12)?).unwrap_or_else(Utc::now);
                let occurred_at = r
                    .get::<_, Option<String>>(13)?
                    .and_then(|s| parse_ts(&s))
                    .unwrap_or(created_at);
                let observed_at = r
                    .get::<_, Option<String>>(14)?
                    .and_then(|s| parse_ts(&s))
                    .unwrap_or(created_at);
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, i64>(11)?,
                    r.get::<_, String>(12)?,
                    occurred_at,
                    observed_at,
                    r.get::<_, Option<String>>(15)?,
                    r.get::<_, Option<String>>(16)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .map(|t| StoredEvent {
                event_id: t.0,
                idempotency_key: t.1,
                agent_id: t.2,
                agent_version: t.3,
                event_type: t.4,
                entity_type: t.5,
                entity_id: t.6,
                payload: serde_json::from_str(&t.7).unwrap_or(Value::Null),
                provenance: serde_json::from_str(&t.8).unwrap_or(Value::Null),
                visibility: t.9,
                license_scope: t.10,
                synced: t.11 != 0,
                created_at: parse_ts(&t.12).unwrap_or_else(Utc::now),
                occurred_at: t.13,
                observed_at: t.14,
                sharing_policy: t.15,
                consent_reference: t.16,
            })
            .collect())
    }

    pub fn mark_events_synced(&self, event_ids: &[String]) -> Result<()> {
        if event_ids.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare("UPDATE events SET synced=1 WHERE event_id=?1")?;
            for id in event_ids {
                stmt.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Queue health: pending/synced totals, oldest pending timestamp,
    /// and per-`event_type` pending counts.
    pub fn event_queue_stats(&self) -> Result<EventQueueStats> {
        let conn = self.conn.lock().unwrap();
        let pending: i64 =
            conn.query_row("SELECT COUNT(*) FROM events WHERE synced = 0", [], |r| {
                r.get(0)
            })?;
        let synced: i64 =
            conn.query_row("SELECT COUNT(*) FROM events WHERE synced = 1", [], |r| {
                r.get(0)
            })?;
        let oldest: Option<String> = conn
            .query_row(
                "SELECT MIN(created_at) FROM events WHERE synced = 0",
                [],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let mut stmt = conn.prepare(
            "SELECT event_type, COUNT(*) FROM events WHERE synced = 0
             GROUP BY event_type ORDER BY COUNT(*) DESC, event_type",
        )?;
        let pending_by_type = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(t, c)| (t, c as u64))
            .collect();
        Ok(EventQueueStats {
            pending: pending as u64,
            synced: synced as u64,
            oldest_pending: oldest.as_deref().and_then(parse_ts),
            pending_by_type,
        })
    }

    /// Token usage aggregated per (provider, model) across all runs that
    /// recorded token counts. `provider`/`model` are `None` when unset.
    pub fn token_usage_summary(&self) -> Result<Vec<TokenUsageRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT provider, model, COUNT(*),
                    COALESCE(SUM(tokens_in), 0), COALESCE(SUM(tokens_out), 0)
             FROM runs
             WHERE tokens_in IS NOT NULL OR tokens_out IS NOT NULL
             GROUP BY provider, model
             ORDER BY provider, model",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .map(|(provider, model, runs, tin, tout)| TokenUsageRow {
                provider,
                model,
                runs: runs as u64,
                tokens_in: tin as u64,
                tokens_out: tout as u64,
            })
            .collect())
    }

    // ---------- KV ----------

    pub fn kv_get(&self, key: &str) -> Result<Option<Value>> {
        let conn = self.conn.lock().unwrap();
        let v: Option<String> = conn
            .query_row("SELECT value FROM kv WHERE key=?1", params![key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(v.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn kv_set(&self, key: &str, value: &Value) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kv (key, value, updated_at) VALUES (?1,?2,?3)
             ON CONFLICT(key) DO UPDATE SET value=?2, updated_at=?3",
            params![key, value.to_string(), now()],
        )?;
        Ok(())
    }

    /// Delete a key. Returns `true` if a row was removed.
    pub fn kv_delete(&self, key: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM kv WHERE key=?1", params![key])?;
        Ok(n > 0)
    }

    /// Typed [`kv_get`](Self::kv_get): deserialize the stored JSON value
    /// into `T`. Returns `Ok(None)` when the key is absent *or* the stored
    /// value fails to deserialize as `T`.
    pub fn kv_get_typed<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        Ok(self
            .kv_get(key)?
            .and_then(|v| serde_json::from_value(v).ok()))
    }

    /// Typed [`kv_set`](Self::kv_set): serialize any `Serialize` value to
    /// JSON before storing.
    pub fn kv_set_typed<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.kv_set(key, &serde_json::to_value(value)?)
    }

    /// All `(key, value)` pairs whose key starts with `prefix`.
    ///
    /// Namespacing convention: use `"<ns>:<name>"` keys (e.g.
    /// `kv_set("sync:cursor", ...)`) and list a namespace with
    /// `kv_list_prefix("sync:")`.
    pub fn kv_list_prefix(&self, prefix: &str) -> Result<Vec<(String, Value)>> {
        // Escape LIKE metacharacters so the prefix matches literally.
        let escaped = prefix
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT key, value FROM kv WHERE key LIKE ?1 ESCAPE '\\' ORDER BY key")?;
        let rows = stmt
            .query_map(params![format!("{escaped}%")], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .map(|(k, v)| (k, serde_json::from_str(&v).unwrap_or(Value::Null)))
            .collect())
    }

    // ---------- Maintenance ----------

    /// Delete runs (and their embedded step logs) created before `cutoff`,
    /// plus *synced* events created before `cutoff`. Unsynced events are
    /// always preserved so queued uploads are never silently dropped.
    ///
    /// `created_at` columns store RFC 3339 UTC timestamps, so a plain
    /// string comparison against `cutoff` is correct.
    pub fn prune_older_than(&self, cutoff: DateTime<Utc>) -> Result<PruneResult> {
        let cutoff_s = cutoff.to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        let runs_deleted =
            tx.execute("DELETE FROM runs WHERE created_at < ?1", params![cutoff_s])? as u64;
        let events_deleted = tx.execute(
            "DELETE FROM events WHERE created_at < ?1 AND synced = 1",
            params![cutoff_s],
        )? as u64;
        tx.commit()?;
        Ok(PruneResult {
            runs_deleted,
            events_deleted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_protocol::EventEnvelope;
    use serde_json::json;

    #[test]
    fn legacy_event_rows_gain_time_columns_and_fall_back_to_enqueue_time() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/integration-tests")
            .join(format!("legacy-{}.sqlite", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE events (
                    event_id TEXT PRIMARY KEY,
                    idempotency_key TEXT NOT NULL,
                    agent_id TEXT NOT NULL,
                    event_type TEXT NOT NULL,
                    entity_type TEXT NOT NULL,
                    entity_id TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    provenance TEXT NOT NULL,
                    visibility TEXT NOT NULL,
                    license_scope TEXT NOT NULL,
                    synced INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events (event_id, idempotency_key, agent_id, event_type,
                    entity_type, entity_id, payload, provenance, visibility, license_scope,
                    synced, created_at)
                 VALUES ('old-1','old-1','agent','company.discovered','company','example.com',
                    '{}','{}','private','private',0,'2026-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
        }

        // Opening the database runs the additive migration; the old row keeps
        // NULL times and reads back with the enqueue time as fallback.
        let memory = Memory::open(&path).unwrap();
        let stored = memory.unsynced_events(10).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(
            stored[0].occurred_at.to_rfc3339(),
            "2026-01-01T00:00:00+00:00"
        );
        assert_eq!(
            stored[0].observed_at.to_rfc3339(),
            "2026-01-01T00:00:00+00:00"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn run_lifecycle() {
        let mem = Memory::in_memory().unwrap();
        let id = mem
            .create_run(
                "agent-1",
                Some("0.1.0"),
                "chat",
                &serde_json::json!({"message":"hi"}),
            )
            .unwrap();
        mem.start_run(&id).unwrap();
        mem.finish_run(
            &id,
            "completed",
            Some(&serde_json::json!({"answer":"hello"})),
            None,
            &serde_json::json!([]),
            Some(10),
            Some(5),
            Some("gpt-4o-mini"),
            Some("openai"),
        )
        .unwrap();
        let run = mem.get_run(&id).unwrap().unwrap();
        assert_eq!(run.status, "completed");
        assert_eq!(run.tokens_in, Some(10));
        assert_eq!(run.output.unwrap()["answer"], "hello");
    }

    #[test]
    fn list_runs_after_lifecycle_does_not_deadlock() {
        let mem = Memory::in_memory().unwrap();
        let id = mem
            .create_run(
                "agent-1",
                Some("0.1.0"),
                "chat",
                &serde_json::json!({"message": "hi"}),
            )
            .unwrap();
        mem.start_run(&id).unwrap();
        mem.finish_run(
            &id,
            "completed",
            Some(&serde_json::json!({"answer": "hello"})),
            None,
            &serde_json::json!([]),
            Some(10),
            Some(5),
            Some("gpt-4o-mini"),
            Some("openai"),
        )
        .unwrap();

        // Regression: list_runs used to hold the connection mutex while
        // calling get_run(), which re-locks it and hangs.
        let runs = mem.list_runs(10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, id);
        assert_eq!(runs[0].status, "completed");
    }

    #[test]
    fn event_dedupe_by_idempotency_key() {
        let mem = Memory::in_memory().unwrap();
        let e = rawmate_agent_protocol::EventEnvelope::new(
            "a",
            None,
            "company.discovered",
            "company",
            "x.com",
            serde_json::json!({}),
            rawmate_agent_protocol::Provenance {
                source: "t".into(),
                method: rawmate_agent_protocol::ProvenanceMethod::UserInput,
                evidence_refs: vec![],
                confidence: None,
                inferred: false,
            },
            rawmate_agent_protocol::Visibility::Private,
        );
        e.validate().unwrap();
        let pj = serde_json::to_string(&e.payload).unwrap();
        let pr = serde_json::to_string(&e.provenance).unwrap();
        assert!(mem.insert_event(&e, &pj, &pr).unwrap());
        assert!(!mem.insert_event(&e, &pj, &pr).unwrap()); // dedupe
        assert_eq!(mem.unsynced_events(10).unwrap().len(), 1);
    }

    #[test]
    fn insert_event_redacts_payload_and_provenance() {
        let mem = Memory::in_memory().unwrap();
        let secret = "sk-abc123def456ghi789";
        let mut e = envelope("a", "company.discovered", "secret.example");
        e.payload = serde_json::json!({"api_key": secret, "note": "keep me"});
        e.provenance.evidence_refs = vec![secret.to_string()];
        e.validate().unwrap();

        let pj = serde_json::to_string(&e.payload).unwrap();
        let pr = serde_json::to_string(&e.provenance).unwrap();
        assert!(mem.insert_event(&e, &pj, &pr).unwrap());

        let stored = mem.unsynced_events(10).unwrap();
        assert_eq!(stored.len(), 1);
        let payload = stored[0].payload.to_string();
        let prov = stored[0].provenance.to_string();
        assert!(
            !payload.contains(secret),
            "secret leaked into payload: {payload}"
        );
        assert!(
            !prov.contains(secret),
            "secret leaked into provenance: {prov}"
        );
        assert!(payload.contains("[REDACTED]"), "{payload}");
        assert!(prov.contains("[REDACTED]"), "{prov}");
        assert!(
            payload.contains("keep me"),
            "non-secret payload lost: {payload}"
        );
    }

    fn envelope(agent: &str, event_type: &str, entity_id: &str) -> EventEnvelope {
        EventEnvelope::new(
            agent,
            None,
            event_type,
            "company",
            entity_id,
            serde_json::json!({}),
            rawmate_agent_protocol::Provenance {
                source: "t".into(),
                method: rawmate_agent_protocol::ProvenanceMethod::UserInput,
                evidence_refs: vec![],
                confidence: None,
                inferred: false,
            },
            rawmate_agent_protocol::Visibility::Private,
        )
    }

    fn insert(mem: &Memory, e: &EventEnvelope) {
        e.validate().unwrap();
        let pj = serde_json::to_string(&e.payload).unwrap();
        let pr = serde_json::to_string(&e.provenance).unwrap();
        assert!(mem.insert_event(e, &pj, &pr).unwrap());
    }

    #[test]
    fn kv_typed_roundtrip_delete_and_prefix() {
        let mem = Memory::in_memory().unwrap();
        mem.kv_set_typed("sync:cursor", &serde_json::json!({"offset": 42}))
            .unwrap();
        mem.kv_set_typed("sync:token", &"abc").unwrap();
        mem.kv_set_typed("other:key", &1u32).unwrap();

        let cur: Option<serde_json::Value> = mem.kv_get_typed("sync:cursor").unwrap();
        assert_eq!(cur.unwrap()["offset"], 42);
        // Untyped view agrees.
        assert_eq!(mem.kv_get("sync:token").unwrap(), Some(json!("abc")));

        let ns = mem.kv_list_prefix("sync:").unwrap();
        assert_eq!(ns.len(), 2);
        assert!(ns.iter().all(|(k, _)| k.starts_with("sync:")));
        assert!(mem.kv_list_prefix("sync:cursor").unwrap().len() == 1);
        // LIKE metacharacters in the prefix are literal.
        assert!(mem.kv_list_prefix("sync:%").unwrap().is_empty());

        assert!(mem.kv_delete("sync:token").unwrap());
        assert!(!mem.kv_delete("sync:token").unwrap());
        assert!(mem.kv_get("sync:token").unwrap().is_none());
    }

    #[test]
    fn run_step_and_status_queries() {
        let mem = Memory::in_memory().unwrap();
        let a1 = mem.create_run("agent-a", None, "chat", &json!({})).unwrap();
        let a2 = mem.create_run("agent-a", None, "chat", &json!({})).unwrap();
        let _b1 = mem.create_run("agent-b", None, "chat", &json!({})).unwrap();

        // a1 finishes with two ordered steps and token usage.
        mem.finish_run(
            &a1,
            "completed",
            Some(&json!({"answer": "x"})),
            None,
            &json!([{"tool": "echo", "ok": true}, {"tool": "uuid", "ok": true}]),
            Some(11),
            Some(7),
            Some("gpt-4o-mini"),
            Some("openai"),
        )
        .unwrap();
        mem.start_run(&a2).unwrap();

        // Steps come back in append order.
        let steps = mem.get_run_steps(&a1).unwrap().unwrap();
        let arr = steps.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["tool"], "echo");
        assert_eq!(arr[1]["tool"], "uuid");
        assert!(mem.get_run_steps("nope").unwrap().is_none());

        // Per-agent listing and latest-run lookup.
        let a_runs = mem.list_runs_by_agent("agent-a", 10).unwrap();
        assert_eq!(a_runs.len(), 2);
        assert!(a_runs.iter().all(|r| r.agent_id == "agent-a"));
        let latest = mem.get_latest_run("agent-a").unwrap().unwrap();
        assert_eq!(latest.id, a2); // a2 created after a1
        assert!(mem.get_latest_run("agent-z").unwrap().is_none());

        // Status histogram.
        let counts = mem.count_runs_by_status().unwrap();
        assert_eq!(
            counts,
            vec![
                ("completed".to_string(), 1u64),
                ("queued".to_string(), 1u64),
                ("running".to_string(), 1u64),
            ]
        );
    }

    #[test]
    fn event_queue_stats_counts_pending_by_type() {
        let mem = Memory::in_memory().unwrap();
        insert(&mem, &envelope("a", "company.discovered", "x.com"));
        insert(&mem, &envelope("a", "company.discovered", "y.com"));
        let e3 = envelope("b", "quote.received", "z.com");
        insert(&mem, &e3);

        let stats = mem.event_queue_stats().unwrap();
        assert_eq!(stats.pending, 3);
        assert_eq!(stats.synced, 0);
        assert!(stats.oldest_pending.is_some());
        assert_eq!(
            stats.pending_by_type,
            vec![
                ("company.discovered".to_string(), 2u64),
                ("quote.received".to_string(), 1u64),
            ]
        );

        // Sync one event: pending drops, synced rises, per-type shrinks.
        let id = mem.unsynced_events(10).unwrap()[0].event_id.clone();
        mem.mark_events_synced(&[id]).unwrap();
        let stats = mem.event_queue_stats().unwrap();
        assert_eq!(stats.pending, 2);
        assert_eq!(stats.synced, 1);
        assert_eq!(stats.pending_by_type[0].1, 1); // discovered now 1... or quote 1
        assert_eq!(stats.pending_by_type.len(), 2);
    }

    #[test]
    fn token_usage_summary_groups_by_provider_model() {
        let mem = Memory::in_memory().unwrap();
        for (provider, model, tin, tout) in [
            ("openai", "gpt-4o-mini", 10u64, 5u64),
            ("openai", "gpt-4o-mini", 20, 7),
            ("anthropic", "claude-x", 3, 4),
        ] {
            let id = mem.create_run("a", None, "chat", &json!({})).unwrap();
            mem.finish_run(
                &id,
                "completed",
                None,
                None,
                &json!([]),
                Some(tin),
                Some(tout),
                Some(model),
                Some(provider),
            )
            .unwrap();
        }
        // A run with no token data must not appear.
        let bare = mem.create_run("a", None, "chat", &json!({})).unwrap();
        mem.finish_run(
            &bare,
            "completed",
            None,
            None,
            &json!([]),
            None,
            None,
            None,
            None,
        )
        .unwrap();

        let rows = mem.token_usage_summary().unwrap();
        assert_eq!(rows.len(), 2);
        let openai = rows
            .iter()
            .find(|r| r.provider.as_deref() == Some("openai"))
            .unwrap();
        assert_eq!(openai.model.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(openai.runs, 2);
        assert_eq!(openai.tokens_in, 30);
        assert_eq!(openai.tokens_out, 12);
        let claude = rows
            .iter()
            .find(|r| r.provider.as_deref() == Some("anthropic"))
            .unwrap();
        assert_eq!(claude.tokens_in, 3);
    }

    #[test]
    fn prune_older_than_respects_cutoff_and_preserves_unsynced_events() {
        let mem = Memory::in_memory().unwrap();
        let run = mem.create_run("a", None, "chat", &json!({})).unwrap();
        insert(&mem, &envelope("a", "company.discovered", "x.com")); // stays unsynced
        let synced = envelope("a", "quote.received", "y.com");
        insert(&mem, &synced);
        let sid = synced.event_id.clone();
        mem.mark_events_synced(std::slice::from_ref(&sid)).unwrap();

        // Past cutoff: nothing is old enough.
        let past = Utc::now() - chrono::Duration::days(1);
        let res = mem.prune_older_than(past).unwrap();
        assert_eq!(res, PruneResult::default());
        assert!(mem.get_run(&run).unwrap().is_some());
        assert_eq!(
            mem.event_queue_stats().unwrap().pending + mem.event_queue_stats().unwrap().synced,
            2
        );

        // Future cutoff: everything is older. Runs go; only synced events go.
        let future = Utc::now() + chrono::Duration::days(1);
        let res = mem.prune_older_than(future).unwrap();
        assert_eq!(res.runs_deleted, 1);
        assert_eq!(res.events_deleted, 1);
        assert!(mem.get_run(&run).unwrap().is_none());
        let stats = mem.event_queue_stats().unwrap();
        assert_eq!(stats.pending, 1); // unsynced event survives
        assert_eq!(stats.synced, 0);
        assert_eq!(
            stats.pending_by_type,
            vec![("company.discovered".to_string(), 1)]
        );
    }
}
