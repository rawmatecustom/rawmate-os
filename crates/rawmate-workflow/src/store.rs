//! Persisted run/step state and stores.
//!
//! The engine owns persistence behind [`RunStore`] so the CLI can supply the
//! implementation it wants (JSON files, SQLite, a remote store). Ships with an
//! in-memory store and an atomic JSON-file store; the on-disk shape mirrors the
//! design doc's `workflow_runs` + `workflow_step_runs` tables (one file per run
//! in the JSON store, run header plus a step-attempt map).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rawmate_config::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::StoreError;
use crate::manifest::WorkflowManifest;

pub type StepMap = BTreeMap<String, BTreeMap<u32, StepRecord>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    WaitingApproval,
    WaitingHandoff,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl RunStatus {
    /// Completed, failed, and cancelled runs are terminal. `Interrupted` is
    /// resumable: it means the process stopped, not that the run must restart.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Skipped,
    Denied,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepRecord {
    pub step_id: String,
    pub attempt: u32,
    pub status: StepStatus,
    #[serde(default)]
    pub output: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepOutput {
    pub output: Value,
    pub status: StepStatus,
    pub attempt: u32,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunContext {
    #[serde(default = "default_inputs")]
    pub inputs: Value,
    #[serde(default)]
    pub vars: BTreeMap<String, Value>,
    #[serde(default)]
    pub steps: BTreeMap<String, StepOutput>,
}

fn default_inputs() -> Value {
    Value::Object(Default::default())
}

impl Default for RunContext {
    fn default() -> Self {
        Self {
            inputs: default_inputs(),
            vars: BTreeMap::new(),
            steps: BTreeMap::new(),
        }
    }
}

impl Default for StepOutput {
    fn default() -> Self {
        Self {
            output: Value::Null,
            status: StepStatus::Pending,
            attempt: 0,
            error: None,
        }
    }
}

/// The mutable run header (everything except per-step attempts).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedRun {
    pub id: String,
    pub workflow_id: String,
    pub workflow_version: Option<String>,
    pub status: RunStatus,
    pub input: Value,
    pub context: RunContext,
    pub current_step: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub error_class: Option<crate::error::ErrorClass>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Kept with the run so a resume never needs the original manifest file.
    pub manifest: WorkflowManifest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredRun {
    pub run: PersistedRun,
    pub steps: StepMap,
}

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "conin1", "conout1", "com1", "com2", "com3", "com4", "com5",
    "com6", "com7", "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8",
    "lpt9",
];

/// Run ids are also file names. Allow a conservative set that cannot escape
/// the store directory or collide with Windows device/ADS syntax.
fn valid_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id.len() <= 128
        && run_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && !run_id.starts_with('.')
        && !run_id.ends_with('.')
        && !WINDOWS_RESERVED_NAMES.contains(&run_id.to_ascii_lowercase().as_str())
}

pub fn merge_steps(target: &mut StepMap, source: &StepMap) {
    for (step_id, attempts) in source {
        let entry = target.entry(step_id.clone()).or_default();
        for (attempt, record) in attempts {
            entry.insert(*attempt, record.clone());
        }
    }
}

/// Redact a run before it touches disk. The engine keeps unredacted values in
/// memory so a step can feed a previous output into the next; the durable
/// store is a persistence boundary and must not retain secrets.
fn redact_stored_run(stored: &StoredRun) -> Result<StoredRun, StoreError> {
    let json = serde_json::to_string(stored).map_err(|source| StoreError::Encode {
        id: stored.run.id.clone(),
        source,
    })?;
    let redacted = redact_secrets(&json);
    serde_json::from_str(&redacted).map_err(|source| StoreError::Decode {
        id: stored.run.id.clone(),
        source,
    })
}

// ---------------------------------------------------------------- store trait

#[async_trait::async_trait]
pub trait RunStore: Send + Sync {
    /// Load a run and its step attempts. `None` when the id is unknown.
    async fn load(&self, run_id: &str) -> Result<Option<StoredRun>, StoreError>;

    /// Insert or update a run. Step attempts are merged (per attempt), so
    /// concurrent writers from parallel branches cannot clobber each other.
    async fn save(&self, run: &PersistedRun, steps: &StepMap) -> Result<(), StoreError>;

    /// Newest runs first, up to `limit`.
    async fn list(&self, limit: usize) -> Result<Vec<StoredRun>, StoreError>;
}

// ---------------------------------------------------------------- in-memory store

#[derive(Debug, Default)]
pub struct MemoryStore {
    runs: tokio::sync::RwLock<HashMap<String, StoredRun>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl RunStore for MemoryStore {
    async fn load(&self, run_id: &str) -> Result<Option<StoredRun>, StoreError> {
        let runs = self.runs.read().await;
        Ok(runs.get(run_id).cloned())
    }

    async fn save(&self, run: &PersistedRun, steps: &StepMap) -> Result<(), StoreError> {
        let mut runs = self.runs.write().await;
        let entry = runs.entry(run.id.clone()).or_insert_with(|| StoredRun {
            run: run.clone(),
            steps: BTreeMap::new(),
        });
        entry.run = run.clone();
        merge_steps(&mut entry.steps, steps);
        Ok(())
    }

    async fn list(&self, limit: usize) -> Result<Vec<StoredRun>, StoreError> {
        let runs = self.runs.read().await;
        let mut all: Vec<StoredRun> = runs.values().cloned().collect();
        all.sort_by_key(|a| std::cmp::Reverse(a.run.created_at));
        all.truncate(limit);
        Ok(all)
    }
}

// ---------------------------------------------------------------- JSON file store

/// Durable store: one JSON document per run in `dir`, written atomically
/// (temp file + rename). Suitable for "restart the process and resume".
pub struct JsonFileStore {
    dir: PathBuf,
    lock: tokio::sync::Mutex<()>,
}

impl JsonFileStore {
    pub fn new(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir).map_err(|source| StoreError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&dir)
                .map_err(|source| StoreError::Io {
                    path: dir.display().to_string(),
                    source,
                })?
                .permissions();
            perms.set_mode(perms.mode() & !0o077);
            std::fs::set_permissions(&dir, perms).map_err(|source| StoreError::Io {
                path: dir.display().to_string(),
                source,
            })?;
        }
        Ok(Self {
            dir,
            lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, run_id: &str) -> Result<PathBuf, StoreError> {
        if !valid_run_id(run_id) {
            return Err(StoreError::Io {
                path: run_id.to_string(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid run id"),
            });
        }
        Ok(self.dir.join(format!("{run_id}.json")))
    }

    fn read(&self, path: &Path) -> Result<Option<StoredRun>, StoreError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(StoreError::Io {
                    path: path.display().to_string(),
                    source,
                })
            }
        };
        let run: StoredRun =
            serde_json::from_slice(&bytes).map_err(|source| StoreError::Decode {
                id: path.display().to_string(),
                source,
            })?;
        Ok(Some(run))
    }

    fn write(&self, path: &Path, stored: &StoredRun) -> Result<(), StoreError> {
        let stored = redact_stored_run(stored)?;
        let json = serde_json::to_vec_pretty(&stored).map_err(|source| StoreError::Encode {
            id: stored.run.id.clone(),
            source,
        })?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|source| StoreError::Io {
            path: tmp.display().to_string(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(
                |source| StoreError::Io {
                    path: tmp.display().to_string(),
                    source,
                },
            )?;
        }
        std::fs::rename(&tmp, path).map_err(|source| StoreError::Io {
            path: path.display().to_string(),
            source,
        })
    }
}

#[async_trait::async_trait]
impl RunStore for JsonFileStore {
    async fn load(&self, run_id: &str) -> Result<Option<StoredRun>, StoreError> {
        let _guard = self.lock.lock().await;
        let path = self.path(run_id)?;
        self.read(&path)
    }

    async fn save(&self, run: &PersistedRun, steps: &StepMap) -> Result<(), StoreError> {
        let _guard = self.lock.lock().await;
        let path = self.path(&run.id)?;
        let existing = self.read(&path)?;
        let mut merged_steps = existing.map(|e| e.steps).unwrap_or_default();
        merge_steps(&mut merged_steps, steps);
        let stored = StoredRun {
            run: run.clone(),
            steps: merged_steps,
        };
        self.write(&path, &stored)
    }

    async fn list(&self, limit: usize) -> Result<Vec<StoredRun>, StoreError> {
        let _guard = self.lock.lock().await;
        let mut entries = Vec::new();
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&self.dir)
            .map_err(|source| StoreError::Io {
                path: self.dir.display().to_string(),
                source,
            })?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        paths.sort();
        for path in paths {
            if let Some(run) = self.read(&path)? {
                entries.push(run);
            }
        }
        entries.sort_by_key(|a| std::cmp::Reverse(a.run.created_at));
        entries.truncate(limit);
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn json_file_store_redacts_secrets_and_restricts_permissions() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rawmate-workflow-store-{}-{unique}",
            std::process::id()
        ));
        let store = JsonFileStore::new(&dir).unwrap();

        let manifest: WorkflowManifest = serde_json::from_value(json!({
            "schema_version": "0.1.0",
            "id": "test/redact",
            "steps": [{"id": "s1", "kind": "delay", "duration_secs": 0}]
        }))
        .unwrap();

        let now = Utc::now();
        let run = PersistedRun {
            id: "run-secret".into(),
            workflow_id: "test/redact".into(),
            workflow_version: Some("0.1.0".into()),
            status: RunStatus::Completed,
            input: json!({"api_key": "sk-live-test-1234567890"}),
            context: RunContext {
                inputs: json!({"api_key": "sk-live-test-1234567890"}),
                ..Default::default()
            },
            current_step: None,
            error: None,
            error_class: None,
            created_at: now,
            updated_at: now,
            started_at: Some(now),
            finished_at: Some(now),
            manifest,
        };

        let mut attempts = BTreeMap::new();
        attempts.insert(
            1,
            StepRecord {
                step_id: "s1".into(),
                attempt: 1,
                status: StepStatus::Completed,
                output: Some(json!("sk-live-test-1234567890")),
                error: None,
                started_at: now,
                finished_at: Some(now),
            },
        );
        let steps: StepMap = BTreeMap::from([("s1".to_string(), attempts)]);
        store.save(&run, &steps).await.unwrap();

        let raw = std::fs::read_to_string(store.dir().join("run-secret.json")).unwrap();
        assert!(!raw.contains("sk-live-test-1234567890"));
        assert!(raw.contains("[REDACTED]"));

        let loaded = store.load("run-secret").await.unwrap().unwrap();
        assert!(loaded
            .run
            .input
            .get("api_key")
            .and_then(|value| value.as_str())
            .unwrap()
            .contains("[REDACTED]"));
        let output = loaded
            .steps
            .get("s1")
            .and_then(|attempts| attempts.get(&1))
            .and_then(|record| record.output.as_ref())
            .unwrap();
        assert!(output.as_str().unwrap().contains("[REDACTED]"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            let file_mode = std::fs::metadata(store.dir().join("run-secret.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o077, 0);
            assert_eq!(file_mode & 0o077, 0);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interrupted_is_resumable_and_other_terminal_statuses_are_terminal() {
        assert!(!RunStatus::Interrupted.is_terminal());
        assert!(RunStatus::Completed.is_terminal());
        assert!(RunStatus::Failed.is_terminal());
        assert!(RunStatus::Cancelled.is_terminal());
        assert!(!RunStatus::Queued.is_terminal());
        assert!(!RunStatus::Running.is_terminal());
        assert!(!RunStatus::WaitingHandoff.is_terminal());
    }

    #[test]
    fn json_file_store_rejects_unsafe_run_ids() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rawmate-workflow-ids-{}-{unique}",
            std::process::id()
        ));
        let store = JsonFileStore::new(&dir).unwrap();

        for id in ["C:x", "a:b", "nul", "../x", "a/b", "a.b.", "con"] {
            assert!(store.path(id).is_err(), "accepted unsafe id {id:?}");
        }
        assert!(store.path("run-1.2_OK").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
