//! Local persistence: SQLite via rusqlite (bundled — hermetic builds, no DB
//! needed at compile time). Stores agent runs, steps, events, and KV state.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::path::Path;
use std::sync::Mutex;
use uuid::Uuid;

const MIGRATIONS: &[&str] = &[r#"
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
        UNIQUE(agent_id, idempotency_key)
    );
    CREATE INDEX IF NOT EXISTS idx_events_unsynced ON events(synced) WHERE synced = 0;
    CREATE INDEX IF NOT EXISTS idx_events_type ON events(event_type, created_at DESC);

    CREATE TABLE IF NOT EXISTS kv (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );
    "#];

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

    // ---------- Events ----------

    pub fn insert_event(
        &self,
        e: &rawmate_agent_protocol::EventEnvelope,
        payload_json: &str,
        provenance_json: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let vis = serde_json::to_string(&e.visibility)?;
        let vis = vis.trim_matches('"').to_string();
        let lic = serde_json::to_string(&e.license_scope)?;
        let lic = lic.trim_matches('"').to_string();
        let n = conn.execute(
            "INSERT OR IGNORE INTO events
             (event_id, idempotency_key, agent_id, agent_version, event_type, entity_type, entity_id,
              payload, provenance, visibility, license_scope, synced, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0,?12)",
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
            ],
        )?;
        Ok(n > 0)
    }

    pub fn unsynced_events(&self, limit: usize) -> Result<Vec<StoredEvent>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT event_id, idempotency_key, agent_id, agent_version, event_type,
                    entity_type, entity_id, payload, provenance, visibility, license_scope,
                    synced, created_at
             FROM events WHERE synced = 0 ORDER BY created_at LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |r| {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
