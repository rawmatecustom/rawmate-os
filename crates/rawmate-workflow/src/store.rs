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
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunStatus::Completed
                | RunStatus::Failed
                | RunStatus::Cancelled
                | RunStatus::Interrupted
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

pub fn merge_steps(target: &mut StepMap, source: &StepMap) {
    for (step_id, attempts) in source {
        let entry = target.entry(step_id.clone()).or_default();
        for (attempt, record) in attempts {
            entry.insert(*attempt, record.clone());
        }
    }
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
        Ok(Self {
            dir,
            lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, run_id: &str) -> Result<PathBuf, StoreError> {
        if run_id.is_empty()
            || run_id.contains('/')
            || run_id.contains('\\')
            || run_id == "."
            || run_id == ".."
        {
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
        let json = serde_json::to_vec_pretty(stored).map_err(|source| StoreError::Encode {
            id: stored.run.id.clone(),
            source,
        })?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|source| StoreError::Io {
            path: tmp.display().to_string(),
            source,
        })?;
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
