//! Engine execution: sequential/parallel steps, retries, timeouts,
//! cancellation, handoffs, and resume.

use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures::stream::{FuturesUnordered, StreamExt};
use rawmate_agent_protocol::{EventEnvelope, Provenance, ProvenanceMethod, Visibility};
use rawmate_agent_sdk::{ApprovalGate, EventSink, Tool, ToolContext, ToolError};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::error::{EngineError, ErrorClass, StepError, RETRYABLE_CLASSES};
use crate::manifest::{
    execution_order, OnError, OnFailure, Step, StepKind, StepRef, WorkflowManifest,
};
use crate::store::{
    merge_steps, PersistedRun, RunContext, RunStatus, RunStore, StepMap, StepOutput, StepRecord,
    StepStatus, StoredRun,
};
use crate::template::{context_root, evaluate_condition, resolve_template, resolve_value};

// ---------------------------------------------------------------- extension traits

/// Invokes one registered tool and maps its error to an engine error class.
#[async_trait]
pub trait ToolInvoker: Send + Sync {
    fn name(&self) -> &str;
    async fn invoke(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolFailure>;
}

/// Tool error with an engine error class attached.
#[derive(Debug, Clone)]
pub struct ToolFailure {
    pub class: ErrorClass,
    pub message: String,
}

pub fn classify_tool_error(error: &ToolError) -> ErrorClass {
    match error {
        ToolError::InvalidArgs(_) => ErrorClass::Validation,
        ToolError::ApprovalRequired => ErrorClass::ApprovalDenied,
        ToolError::Failed(message) => {
            let lower = message.to_lowercase();
            if lower.contains("rate_limited")
                || lower.contains("rate limit")
                || lower.contains("http 429")
                || lower.contains("429")
            {
                ErrorClass::RateLimited
            } else if lower.contains("timeout") || lower.contains("timed out") {
                ErrorClass::Timeout
            } else {
                ErrorClass::Transient
            }
        }
    }
}

/// Adapter around the SDK [`Tool`] trait, with a pluggable error classifier.
pub struct SdkToolInvoker {
    tool: Arc<dyn Tool>,
    classify: fn(&ToolError) -> ErrorClass,
}

impl SdkToolInvoker {
    pub fn new(tool: Arc<dyn Tool>) -> Self {
        Self {
            tool,
            classify: classify_tool_error,
        }
    }

    pub fn with_classifier(tool: Arc<dyn Tool>, classify: fn(&ToolError) -> ErrorClass) -> Self {
        Self { tool, classify }
    }
}

#[async_trait]
impl ToolInvoker for SdkToolInvoker {
    fn name(&self) -> &str {
        self.tool.name()
    }

    async fn invoke(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolFailure> {
        match self.tool.execute(args, ctx).await {
            Ok(value) => Ok(value),
            Err(error) => Err(ToolFailure {
                class: (self.classify)(&error),
                message: error.to_string(),
            }),
        }
    }
}

// ---------------------------------------------------------------- agent runner

pub struct AgentRunRequest {
    /// Agent manifest id, path, or registered id (resolved by the runner).
    pub agent: String,
    pub input: Value,
    pub run_id: String,
    pub step_id: String,
    pub attempt: u32,
    /// Per-step timeout passed through to the runner (0 = no timeout).
    pub timeout_ms: u64,
    pub cancel: CancellationToken,
}

pub struct AgentRunResult {
    /// Final assistant message / raw agent output.
    pub output: Value,
    /// Optional structured output extracted by the runner.
    pub structured: Option<Value>,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentRunnerError {
    #[error("agent '{0}' not found")]
    NotFound(String),
    #[error("agent failed: {0}")]
    Failed(String),
    #[error("agent timed out")]
    Timeout,
    #[error("agent run cancelled")]
    Cancelled,
    #[error("agent output is not usable: {0}")]
    Invalid(String),
}

/// Runs an agent sub-run. Implemented by `rawmate-runtime` (or a test double);
/// the workflow engine itself never loads manifests or resolves providers.
#[async_trait]
pub trait AgentRunner: Send + Sync {
    async fn run_agent(&self, request: AgentRunRequest)
        -> Result<AgentRunResult, AgentRunnerError>;
}

// ---------------------------------------------------------------- configuration

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Used when a step omits `timeout_secs`. 0 = no default timeout.
    pub default_step_timeout_secs: u64,
    /// Used when the manifest omits `timeout_secs`. 0 = no workflow timeout.
    pub default_workflow_timeout_secs: u64,
    /// Backoff when a retry policy has no `backoff_ms` entry.
    pub default_backoff_ms: u64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            default_step_timeout_secs: 300,
            default_workflow_timeout_secs: 0,
            default_backoff_ms: 500,
        }
    }
}

// ---------------------------------------------------------------- public results

#[derive(Debug, Clone)]
pub struct PauseInfo {
    pub step_id: String,
    pub prompt: String,
    pub resume_as: crate::manifest::ResumeAs,
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub run_id: String,
    pub status: RunStatus,
    /// Effective outputs for completed/skipped steps (skipped => null).
    pub outputs: BTreeMap<String, Value>,
    pub error: Option<String>,
    pub error_class: Option<ErrorClass>,
    pub failed_step: Option<String>,
    pub pause: Option<PauseInfo>,
}

impl RunOutcome {
    pub fn success(&self) -> bool {
        self.status == RunStatus::Completed && self.error.is_none()
    }

    pub fn is_paused(&self) -> bool {
        self.status == RunStatus::WaitingHandoff
    }
}

// ---------------------------------------------------------------- engine

pub struct WorkflowEngine {
    inner: Arc<EngineInner>,
}

impl Clone for WorkflowEngine {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

struct EngineInner {
    config: EngineConfig,
    store: Arc<dyn RunStore>,
    tools: HashMap<String, Arc<dyn ToolInvoker>>,
    agent_runner: Option<Arc<dyn AgentRunner>>,
    approvals: Arc<dyn ApprovalGate>,
    events: Arc<dyn EventSink>,
    active: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    tokens: Mutex<HashMap<String, CancellationToken>>,
    http: reqwest::Client,
}

impl EngineInner {
    fn token(&self, run_id: &str) -> CancellationToken {
        let mut tokens = self.tokens.lock().expect("token map poisoned");
        tokens.entry(run_id.to_string()).or_default().clone()
    }
}

struct RunTicket {
    inner: Arc<EngineInner>,
    run_id: String,
    _lock: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for RunTicket {
    fn drop(&mut self) {
        if let Ok(mut active) = self.inner.active.lock() {
            active.remove(&self.run_id);
        }
    }
}

async fn acquire_run(inner: &Arc<EngineInner>, run_id: &str) -> Result<RunTicket, EngineError> {
    let lock = {
        let mut active = inner
            .active
            .lock()
            .map_err(|_| EngineError::Internal("active-run lock poisoned".into()))?;
        active
            .entry(run_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    let guard = lock.lock_owned().await;
    Ok(RunTicket {
        inner: Arc::clone(inner),
        run_id: run_id.to_string(),
        _lock: guard,
    })
}

/// Builder for [`WorkflowEngine`].
pub struct EngineBuilder {
    config: EngineConfig,
    store: Option<Arc<dyn RunStore>>,
    tools: Vec<Arc<dyn ToolInvoker>>,
    agent_runner: Option<Arc<dyn AgentRunner>>,
    approvals: Option<Arc<dyn ApprovalGate>>,
    events: Option<Arc<dyn EventSink>>,
}

impl Default for EngineBuilder {
    fn default() -> Self {
        Self {
            config: EngineConfig::default(),
            store: Some(Arc::new(crate::store::MemoryStore::new())),
            tools: Vec::new(),
            agent_runner: None,
            approvals: Some(Arc::new(AlwaysDeny) as Arc<dyn ApprovalGate>),
            events: Some(Arc::new(NoopSink) as Arc<dyn EventSink>),
        }
    }
}

impl EngineBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn config(mut self, config: EngineConfig) -> Self {
        self.config = config;
        self
    }

    pub fn store(mut self, store: Arc<dyn RunStore>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(Arc::new(SdkToolInvoker::new(tool)));
        self
    }

    pub fn tool_with_classifier(
        mut self,
        tool: Arc<dyn Tool>,
        classify: fn(&ToolError) -> ErrorClass,
    ) -> Self {
        self.tools
            .push(Arc::new(SdkToolInvoker::with_classifier(tool, classify)));
        self
    }

    pub fn tool_invoker(mut self, invoker: Arc<dyn ToolInvoker>) -> Self {
        self.tools.push(invoker);
        self
    }

    pub fn tools<I>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = Arc<dyn Tool>>,
    {
        self.tools.extend(
            tools
                .into_iter()
                .map(|tool| Arc::new(SdkToolInvoker::new(tool)) as Arc<dyn ToolInvoker>),
        );
        self
    }

    pub fn agent_runner(mut self, runner: Arc<dyn AgentRunner>) -> Self {
        self.agent_runner = Some(runner);
        self
    }

    pub fn approvals(mut self, gate: Arc<dyn ApprovalGate>) -> Self {
        self.approvals = Some(gate);
        self
    }

    pub fn events(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.events = Some(sink);
        self
    }

    pub fn build(self) -> Result<WorkflowEngine, EngineError> {
        let mut tools = HashMap::new();
        for invoker in self.tools {
            let name = invoker.name().to_string();
            if tools.insert(name.clone(), invoker).is_some() {
                return Err(EngineError::Internal(format!("duplicate tool '{name}'")));
            }
        }
        let inner = Arc::new(EngineInner {
            config: self.config,
            store: self
                .store
                .unwrap_or_else(|| Arc::new(crate::store::MemoryStore::new())),
            tools,
            agent_runner: self.agent_runner,
            approvals: self
                .approvals
                .unwrap_or_else(|| Arc::new(AlwaysDeny) as Arc<dyn ApprovalGate>),
            events: self
                .events
                .unwrap_or_else(|| Arc::new(NoopSink) as Arc<dyn EventSink>),
            active: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            http: reqwest::Client::new(),
        });
        Ok(WorkflowEngine { inner })
    }
}

struct NoopSink;

#[async_trait]
impl EventSink for NoopSink {
    async fn emit(&self, _event: EventEnvelope) -> Result<(), String> {
        Ok(())
    }
}

struct AlwaysDeny;

#[async_trait]
impl ApprovalGate for AlwaysDeny {
    async fn request(&self, _action: &str, _detail: &str) -> bool {
        false
    }
}

impl WorkflowEngine {
    pub fn builder() -> EngineBuilder {
        EngineBuilder::default()
    }

    /// Validate and queue a run. Returns the run id; call [`WorkflowEngine::run`]
    /// (or [`WorkflowEngine::run_manifest`]) to execute it.
    pub async fn start(
        &self,
        manifest: &WorkflowManifest,
        inputs: Value,
    ) -> Result<String, EngineError> {
        manifest.validate()?;
        manifest.validate_inputs(&inputs)?;
        if manifest_has_agent_run(manifest) && self.inner.agent_runner.is_none() {
            return Err(EngineError::AgentRunnerMissing);
        }
        let now = Utc::now();
        let run = PersistedRun {
            id: uuid::Uuid::now_v7().to_string(),
            workflow_id: manifest.id.clone(),
            workflow_version: Some(manifest.version.clone()),
            status: RunStatus::Queued,
            input: inputs.clone(),
            context: RunContext {
                inputs,
                vars: BTreeMap::new(),
                steps: BTreeMap::new(),
            },
            current_step: None,
            error: None,
            error_class: None,
            created_at: now,
            updated_at: now,
            started_at: None,
            finished_at: None,
            manifest: manifest.clone(),
        };
        self.inner.store.save(&run, &StepMap::new()).await?;
        Ok(run.id)
    }

    /// Start (if needed) and execute a manifest/input pair to completion or pause.
    pub async fn run_manifest(
        &self,
        manifest: &WorkflowManifest,
        inputs: Value,
    ) -> Result<RunOutcome, EngineError> {
        let run_id = self.start(manifest, inputs).await?;
        self.run(&run_id).await
    }

    /// Execute a queued/running/interrupted run to completion or pause.
    ///
    /// Completed steps are replayed from storage; a run that was cancelled or
    /// finished is returned as-is.
    pub async fn run(&self, run_id: &str) -> Result<RunOutcome, EngineError> {
        let inner = Arc::clone(&self.inner);
        let _ticket = acquire_run(&inner, run_id).await?;
        let loaded = inner
            .store
            .load(run_id)
            .await?
            .ok_or_else(|| EngineError::RunNotFound(run_id.to_string()))?;
        if loaded.run.status == RunStatus::WaitingHandoff {
            return Err(EngineError::RunPaused(run_id.to_string()));
        }
        if loaded.run.status.is_terminal() {
            let state = ExecutionState::from_loaded(loaded);
            return Ok(outcome(&inner, &state));
        }
        let cancel = inner.token(run_id);
        let mut state = ExecutionState::from_loaded(loaded);
        state.run.status = RunStatus::Running;
        state.run.started_at.get_or_insert_with(Utc::now);
        state.run.current_step = None;
        state.run.error = None;
        state.run.error_class = None;
        state.run.finished_at = None;
        state.run.updated_at = Utc::now();
        persist(&inner, &state).await?;
        emit_run_event(
            &inner,
            &state,
            "agent.run.started",
            json!({
                "run_id": state.run.id,
                "workflow_id": state.run.workflow_id,
                "workflow_version": state.run.workflow_version,
                "steps": state.run.manifest.steps.len(),
            }),
        )
        .await;
        execute_with_workflow_timeout(&inner, &mut state, &cancel).await
    }

    /// Resume a run. For a `waiting_handoff` run, `input` is the handoff
    /// response and is used as the handoff step's output. For interrupted or
    /// queued runs, execution resumes with completed steps replayed.
    pub async fn resume(
        &self,
        run_id: &str,
        input: Option<Value>,
    ) -> Result<RunOutcome, EngineError> {
        let inner = Arc::clone(&self.inner);
        let _ticket = acquire_run(&inner, run_id).await?;
        let loaded = inner
            .store
            .load(run_id)
            .await?
            .ok_or_else(|| EngineError::RunNotFound(run_id.to_string()))?;
        let mut state = ExecutionState::from_loaded(loaded);

        if state.run.status == RunStatus::WaitingHandoff {
            let step_id = state.run.current_step.clone().ok_or_else(|| {
                EngineError::Internal("waiting handoff has no current_step".into())
            })?;
            let step = state
                .run
                .manifest
                .step(&step_id)
                .ok_or_else(|| EngineError::Internal("current step no longer exists".into()))?;
            if step.kind() != StepKind::Handoff {
                return Err(EngineError::Internal(
                    "current step is not a handoff; cannot resume".into(),
                ));
            }
            let value =
                input.ok_or_else(|| EngineError::ResumeInputRequired(run_id.to_string()))?;
            let attempt = next_attempt(&state, &step_id);
            let now = Utc::now();
            record_step(
                &mut state,
                StepRecord {
                    step_id: step_id.clone(),
                    attempt,
                    status: StepStatus::Completed,
                    output: Some(value.clone()),
                    error: None,
                    started_at: now,
                    finished_at: Some(now),
                },
            );
            set_context_step(
                &mut state.run.context,
                &step_id,
                StepStatus::Completed,
                value.clone(),
                None,
                attempt,
            );
            state.run.status = RunStatus::Running;
            state.run.current_step = None;
            state.run.error = None;
            state.run.error_class = None;
            state.run.finished_at = None;
            state.run.updated_at = Utc::now();
            persist(&inner, &state).await?;
            let cancel = inner.token(run_id);
            return execute_with_workflow_timeout(&inner, &mut state, &cancel).await;
        }

        if state.run.status.is_terminal() {
            return Ok(outcome(&inner, &state));
        }

        // Interrupted/running/queued: resume from the beginning with replay.
        state.run.status = RunStatus::Running;
        state.run.started_at.get_or_insert_with(Utc::now);
        state.run.current_step = None;
        state.run.error = None;
        state.run.error_class = None;
        state.run.finished_at = None;
        state.run.updated_at = Utc::now();
        persist(&inner, &state).await?;
        let cancel = inner.token(run_id);
        execute_with_workflow_timeout(&inner, &mut state, &cancel).await
    }

    /// Request cooperative cancellation. Returns false if the run was already
    /// terminal. A running run finishes as `cancelled` at its next checkpoint.
    pub async fn cancel(&self, run_id: &str) -> Result<bool, EngineError> {
        let inner = Arc::clone(&self.inner);
        let loaded = inner
            .store
            .load(run_id)
            .await?
            .ok_or_else(|| EngineError::RunNotFound(run_id.to_string()))?;
        if loaded.run.status == RunStatus::Interrupted {
            return Ok(false);
        }
        if loaded.run.status.is_terminal() {
            return Ok(false);
        }
        inner.token(run_id).cancel();

        if loaded.run.status == RunStatus::WaitingHandoff {
            let mut state = ExecutionState::from_loaded(loaded);
            let step_id = state.run.current_step.clone();
            if let Some(step_id) = &step_id {
                let attempt = next_attempt(&state, step_id);
                let now = Utc::now();
                record_step(
                    &mut state,
                    StepRecord {
                        step_id: step_id.clone(),
                        attempt,
                        status: StepStatus::Failed,
                        output: None,
                        error: Some("run cancelled before resume".into()),
                        started_at: now,
                        finished_at: Some(now),
                    },
                );
                set_context_step(
                    &mut state.run.context,
                    step_id,
                    StepStatus::Failed,
                    Value::Null,
                    Some("run cancelled before resume".into()),
                    attempt,
                );
            }
            return finish_run(
                &inner,
                &mut state,
                RunStatus::Cancelled,
                Some("run cancelled".into()),
                Some(ErrorClass::Cancelled),
            )
            .await
            .map(|_| true);
        }

        let is_active = {
            let active = inner
                .active
                .lock()
                .map_err(|_| EngineError::Internal("active-run lock poisoned".into()))?;
            active.contains_key(run_id)
        };
        if is_active {
            // The executing loop observes the token and persists the terminal
            // state; avoid racing it with a local write here.
            return Ok(true);
        }

        let mut state = ExecutionState::from_loaded(loaded);
        if let Some(step_id) = state.run.current_step.clone() {
            if !matches!(
                effective_status(&state.steps, &step_id),
                Some(StepStatus::Completed | StepStatus::Skipped)
            ) {
                let attempt = next_attempt(&state, &step_id);
                let now = Utc::now();
                record_step(
                    &mut state,
                    StepRecord {
                        step_id: step_id.clone(),
                        attempt,
                        status: StepStatus::Failed,
                        output: None,
                        error: Some("run cancelled".into()),
                        started_at: now,
                        finished_at: Some(now),
                    },
                );
                set_context_step(
                    &mut state.run.context,
                    &step_id,
                    StepStatus::Failed,
                    Value::Null,
                    Some("run cancelled".into()),
                    attempt,
                );
            }
        }
        finish_run(
            &inner,
            &mut state,
            RunStatus::Cancelled,
            Some("run cancelled".into()),
            Some(ErrorClass::Cancelled),
        )
        .await
        .map(|_| true)
    }

    pub async fn get(&self, run_id: &str) -> Result<Option<StoredRun>, EngineError> {
        Ok(self.inner.store.load(run_id).await?)
    }

    pub async fn list(&self, limit: usize) -> Result<Vec<StoredRun>, EngineError> {
        Ok(self.inner.store.list(limit).await?)
    }

    pub async fn status(&self, run_id: &str) -> Result<Option<RunStatus>, EngineError> {
        Ok(self
            .inner
            .store
            .load(run_id)
            .await?
            .map(|stored| stored.run.status))
    }
}

async fn execute_with_workflow_timeout(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    cancel: &CancellationToken,
) -> Result<RunOutcome, EngineError> {
    match resolve_workflow_timeout(&state.run.manifest, &inner.config) {
        Some(duration) => {
            let fut = execute_loop(inner, state, cancel);
            match tokio::time::timeout(duration, fut).await {
                Ok(result) => result,
                Err(_) => finish_workflow_timeout(inner, state).await,
            }
        }
        None => execute_loop(inner, state, cancel).await,
    }
}

// ---------------------------------------------------------------- execution loop

struct ChildOutcome {
    id: String,
    result: std::result::Result<Value, StepError>,
    steps: std::collections::BTreeMap<String, std::collections::BTreeMap<u32, StepRecord>>,
}

struct ExecutionState {
    run: PersistedRun,
    steps: StepMap,
}

impl ExecutionState {
    fn from_loaded(loaded: StoredRun) -> Self {
        let StoredRun { mut run, steps } = loaded;
        let mut context = run.context.clone();
        context.steps = steps
            .iter()
            .filter_map(|(step_id, attempts)| {
                let record = attempts.values().max_by_key(|r| r.attempt)?;
                Some((
                    step_id.clone(),
                    StepOutput {
                        output: record.output.clone().unwrap_or(Value::Null),
                        status: record.status,
                        attempt: record.attempt,
                        error: record.error.clone(),
                    },
                ))
            })
            .collect();
        run.context = context;
        ExecutionState { run, steps }
    }
}

async fn execute_loop(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    cancel: &CancellationToken,
) -> Result<RunOutcome, EngineError> {
    let order = execution_order(&state.run.manifest)?;
    let total = order.len();
    let mut index = 0;

    while index < total {
        if cancel.is_cancelled() || persisted_cancellation(inner, &state.run.id).await? {
            return finish_cancelled(inner, state).await;
        }

        let step_idx = order[index];
        let step = state.run.manifest.steps[step_idx].clone();
        if matches!(
            effective_status(&state.steps, &step.id),
            Some(StepStatus::Completed | StepStatus::Skipped)
        ) {
            index += 1;
            continue;
        }

        state.run.current_step = Some(step.id.clone());
        state.run.status = RunStatus::Running;
        state.run.updated_at = Utc::now();
        persist(inner, state).await?;

        if matches!(step.kind(), StepKind::Handoff) {
            state.run.status = RunStatus::WaitingHandoff;
            state.run.updated_at = Utc::now();
            persist(inner, state).await?;
            return Ok(outcome(inner, state));
        }

        match execute_step(inner, state, &step, cancel, false).await {
            Ok(_) => {
                index += 1;
            }
            Err(error) => {
                if error.class == ErrorClass::Cancelled {
                    return finish_run(
                        inner,
                        state,
                        RunStatus::Cancelled,
                        Some("run cancelled".into()),
                        Some(ErrorClass::Cancelled),
                    )
                    .await;
                }

                if step.on_error == OnError::Skip && error.class != ErrorClass::ApprovalDenied {
                    record_skipped(inner, state, &step, &error).await?;
                    index += 1;
                    continue;
                }

                if error.class != ErrorClass::ApprovalDenied
                    && state.run.manifest.on_failure == OnFailure::Continue
                {
                    let mut cursor = index + 1;
                    while cursor < total {
                        let candidate = state.run.manifest.steps[order[cursor]].clone();
                        if effective_status(&state.steps, &candidate.id).is_none() {
                            record_skipped(inner, state, &candidate, &error).await?;
                        }
                        cursor += 1;
                    }
                    return finish_run(
                        inner,
                        state,
                        RunStatus::Completed,
                        Some(error.message.clone()),
                        Some(error.class),
                    )
                    .await;
                }

                return finish_run(
                    inner,
                    state,
                    RunStatus::Failed,
                    Some(error.message),
                    Some(error.class),
                )
                .await;
            }
        }
    }

    finish_run(inner, state, RunStatus::Completed, None, None).await
}

async fn execute_step(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    step: &Step,
    cancel: &CancellationToken,
    force_rerun: bool,
) -> Result<Value, StepError> {
    Box::pin(execute_step_inner(inner, state, step, cancel, force_rerun)).await
}

async fn execute_step_inner(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    step: &Step,
    cancel: &CancellationToken,
    force_rerun: bool,
) -> Result<Value, StepError> {
    match step.kind() {
        StepKind::Condition => execute_condition(inner, state, step, cancel, force_rerun).await,
        StepKind::Parallel => execute_parallel(inner, state, step, cancel, force_rerun).await,
        _ => execute_leaf(inner, state, step, cancel, force_rerun).await,
    }
}

async fn execute_condition(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    step: &Step,
    cancel: &CancellationToken,
    force_rerun: bool,
) -> Result<Value, StepError> {
    let step_id = step.id.clone();
    let when = step.spec.when.as_deref().ok_or_else(|| {
        StepError::new(
            ErrorClass::Validation,
            "condition step is missing 'when'",
            &step_id,
            0,
        )
    })?;
    let then_refs: &[StepRef] = step.spec.then.as_deref().unwrap_or(&[]);
    let else_refs: &[StepRef] = step.spec.else_.as_deref().unwrap_or(&[]);
    if !force_rerun {
        if let Some(output) = effective_output(&state.steps, &step_id) {
            return Ok(output);
        }
    }

    let parent_attempt = next_attempt(state, &step_id);
    let started_at = Utc::now();
    record_step(
        state,
        StepRecord {
            step_id: step_id.clone(),
            attempt: parent_attempt,
            status: StepStatus::Running,
            output: None,
            error: None,
            started_at,
            finished_at: None,
        },
    );

    let root = context_root(&state.run.context);
    let evaluated = evaluate_condition(when, &root);
    let evaluated = match evaluated {
        Ok(value) => value,
        Err(error) => {
            let error = StepError::new(
                ErrorClass::Validation,
                format!("condition '{}' expression: {error}", step.id),
                &step_id,
                parent_attempt,
            );
            record_step(
                state,
                StepRecord {
                    step_id: step_id.clone(),
                    attempt: parent_attempt,
                    status: StepStatus::Failed,
                    output: None,
                    error: Some(error.message.clone()),
                    started_at,
                    finished_at: Some(Utc::now()),
                },
            );
            persist(inner, state).await?;
            emit_step_event(
                inner,
                state,
                "failed",
                parent_attempt,
                &step_id,
                json!({"error": error.message}),
            )
            .await;
            return Err(error);
        }
    };

    let branch = if evaluated { "then" } else { "else" };
    let selected: &[StepRef] = if evaluated { then_refs } else { else_refs };
    let other: &[StepRef] = if evaluated { else_refs } else { then_refs };

    // Conditions re-evaluate their branch on re-entry (crash resume), so
    // branch children start at a fresh attempt while still honoring retries.
    let mut selected_steps: Vec<Step> = Vec::new();
    let mut other_steps: Vec<Step> = Vec::new();
    let mut setup: Option<StepError> = None;
    for reference in selected {
        match resolve_step_ref(reference, &state.run.manifest, &step_id) {
            Ok(step) => selected_steps.push(step),
            Err(error) => {
                setup = Some(error);
                break;
            }
        }
    }
    if setup.is_none() {
        for reference in other {
            match resolve_step_ref(reference, &state.run.manifest, &step_id) {
                Ok(step) => other_steps.push(step),
                Err(error) => {
                    setup = Some(error);
                    break;
                }
            }
        }
    }

    let mut failure = setup;
    let mut results = Map::new();
    if failure.is_none() {
        for child in &selected_steps {
            match execute_step(inner, state, child, cancel, true).await {
                Ok(output) => {
                    results.insert(child.id.clone(), output);
                }
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
    }
    if failure.is_none() {
        for child in &other_steps {
            let skipped_error = StepError::new(
                ErrorClass::Transient,
                format!("step '{}' not taken by condition '{}'", child.id, step.id),
                &step_id,
                parent_attempt,
            );
            match record_skipped(inner, state, child, &skipped_error).await {
                Ok(()) => {}
                Err(error) => {
                    failure = Some(error.into());
                    break;
                }
            }
        }
    }

    let output = Value::Object({
        let mut map = Map::new();
        map.insert("branch".into(), Value::String(branch.into()));
        map.insert("results".into(), Value::Object(results.clone()));
        map
    });

    match failure {
        Some(error) => {
            record_step(
                state,
                StepRecord {
                    step_id: step_id.clone(),
                    attempt: parent_attempt,
                    status: StepStatus::Failed,
                    output: None,
                    error: Some(error.message.clone()),
                    started_at,
                    finished_at: Some(Utc::now()),
                },
            );
            persist(inner, state).await?;
            emit_step_event(
                inner,
                state,
                "failed",
                parent_attempt,
                &step_id,
                json!({"error": error.message}),
            )
            .await;
            Err(error)
        }
        None => {
            record_step(
                state,
                StepRecord {
                    step_id: step_id.clone(),
                    attempt: parent_attempt,
                    status: StepStatus::Completed,
                    output: Some(output.clone()),
                    error: None,
                    started_at,
                    finished_at: Some(Utc::now()),
                },
            );
            persist(inner, state).await?;
            emit_step_event(
                inner,
                state,
                "completed",
                parent_attempt,
                &step_id,
                json!({"branch": branch, "results": results.clone()}),
            )
            .await;
            Ok(output)
        }
    }
}

async fn execute_parallel(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    step: &Step,
    cancel: &CancellationToken,
    force_rerun: bool,
) -> Result<Value, StepError> {
    let step_id = step.id.clone();
    if !force_rerun {
        if let Some(output) = effective_output(&state.steps, &step_id) {
            return Ok(output);
        }
    }
    let children = step.spec.steps.as_ref().ok_or_else(|| {
        StepError::new(
            ErrorClass::Validation,
            "parallel step has no children",
            &step_id,
            0,
        )
    })?;

    let parent_attempt = next_attempt(state, &step_id);
    let now = Utc::now();
    record_step(
        state,
        StepRecord {
            step_id: step_id.clone(),
            attempt: parent_attempt,
            status: StepStatus::Running,
            output: None,
            error: None,
            started_at: now,
            finished_at: None,
        },
    );
    persist(inner, state).await?;

    type ChildJob = Pin<Box<dyn std::future::Future<Output = ChildOutcome> + 'static>>;
    let mut workers: FuturesUnordered<ChildJob> = FuturesUnordered::new();
    for child in children {
        let inner = Arc::clone(inner);
        let child_state = ExecutionState {
            run: state.run.clone(),
            steps: state.steps.clone(),
        };
        let child_cancel = cancel.child_token();
        let child_id = child.id.clone();
        let child = child.clone();
        workers.push(Box::pin(async move {
            let mut child_state = child_state;
            let result = execute_step(&inner, &mut child_state, &child, &child_cancel, false).await;
            ChildOutcome {
                id: child_id,
                result,
                steps: child_state.steps,
            }
        }));
    }

    let mut results = Map::new();
    let mut failure: Option<StepError> = None;
    while let Some(outcome) = workers.next().await {
        match outcome {
            ChildOutcome {
                id,
                result: Ok(output),
                steps: child_steps,
            } => {
                merge_steps(&mut state.steps, &child_steps);
                results.insert(id, output);
            }
            ChildOutcome {
                id: _id,
                result: Err(error),
                steps: child_steps,
            } => {
                merge_steps(&mut state.steps, &child_steps);
                failure = Some(error);
                break;
            }
        }
    }
    if let Some(error) = failure {
        record_step(
            state,
            StepRecord {
                step_id: step_id.clone(),
                attempt: parent_attempt,
                status: StepStatus::Failed,
                output: None,
                error: Some(error.message.clone()),
                started_at: now,
                finished_at: Some(Utc::now()),
            },
        );
        persist(inner, state).await?;
        emit_step_event(
            inner,
            state,
            "failed",
            parent_attempt,
            &step_id,
            json!({"error": error.message}),
        )
        .await;
        return Err(error);
    }

    let output = Value::Object(results.clone());
    for (child_id, child_output) in &results {
        let attempt = state
            .steps
            .get(child_id)
            .and_then(|attempts| attempts.values().max_by_key(|r| r.attempt))
            .map(|r| r.attempt)
            .unwrap_or(1);
        set_context_step(
            &mut state.run.context,
            child_id,
            StepStatus::Completed,
            child_output.clone(),
            None,
            attempt,
        );
    }
    record_step(
        state,
        StepRecord {
            step_id: step_id.clone(),
            attempt: parent_attempt,
            status: StepStatus::Completed,
            output: Some(output.clone()),
            error: None,
            started_at: now,
            finished_at: Some(Utc::now()),
        },
    );
    persist(inner, state).await?;
    emit_step_event(
        inner,
        state,
        "completed",
        parent_attempt,
        &step_id,
        json!({"results": results}),
    )
    .await;
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
async fn execute_leaf(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    step: &Step,
    cancel: &CancellationToken,
    force_rerun: bool,
) -> Result<Value, StepError> {
    let step_id = step.id.clone();

    if let Some(requirement) = &step.requires_approval {
        let detail = match &requirement.detail_template {
            Some(template) => resolve_template(template, &context_root(&state.run.context))
                .map_err(|e| {
                    StepError::new(
                        ErrorClass::Validation,
                        format!("approval detail template: {e}"),
                        &step_id,
                        0,
                    )
                })?,
            None => Value::String(format!(
                "Action '{}' for step '{}'",
                requirement.action, step_id
            )),
        };
        let detail = detail.as_str().unwrap_or_default().to_string();
        // Make the pending-approval state observable/durable before blocking on IO.
        state.run.status = RunStatus::WaitingApproval;
        state.run.current_step = Some(step_id.clone());
        state.run.updated_at = Utc::now();
        persist(inner, state).await?;
        let approval_started = Utc::now();
        let approved = match request_approval(
            inner,
            state,
            step,
            cancel,
            &requirement.action,
            &detail,
        )
        .await
        {
            Ok(v) => v,
            Err(error) => {
                // Record the interrupted approval as a failed attempt so the run
                // has a deterministic step record (same shape other leaf failures
                // produce) before the engine finalizes the run.
                let attempt = next_attempt(state, &step_id);
                record_step(
                    state,
                    StepRecord {
                        step_id: step_id.clone(),
                        attempt,
                        status: StepStatus::Failed,
                        output: None,
                        error: Some(error.message.clone()),
                        started_at: approval_started,
                        finished_at: Some(Utc::now()),
                    },
                );
                set_context_step(
                    &mut state.run.context,
                    &step_id,
                    StepStatus::Failed,
                    Value::Null,
                    Some(error.message.clone()),
                    attempt,
                );
                state.run.status = RunStatus::Running;
                persist(inner, state).await?;
                emit_step_event(
                    inner,
                    state,
                    "failed",
                    attempt,
                    &step_id,
                    json!({"error": error.message, "phase": "approval"}),
                )
                .await;
                return Err(StepError { attempt, ..error });
            }
        };
        // Approval decision received; resume normal running state.
        state.run.status = RunStatus::Running;
        state.run.updated_at = Utc::now();
        if !approved {
            let attempt = next_attempt(state, &step_id);
            let now = Utc::now();
            record_step(
                state,
                StepRecord {
                    step_id: step_id.clone(),
                    attempt,
                    status: StepStatus::Denied,
                    output: None,
                    error: Some(format!("approval denied: {}", requirement.action)),
                    started_at: now,
                    finished_at: Some(now),
                },
            );
            set_context_step(
                &mut state.run.context,
                &step_id,
                StepStatus::Denied,
                Value::Null,
                Some(format!("approval denied: {}", requirement.action)),
                attempt,
            );
            persist(inner, state).await?;
            emit_step_event(
                inner,
                state,
                "denied",
                attempt,
                &step_id,
                json!({"action": requirement.action, "reason": "approval denied"}),
            )
            .await;
            return Err(StepError::new(
                ErrorClass::ApprovalDenied,
                format!("approval denied for action '{}'", requirement.action),
                &step_id,
                attempt,
            ));
        }
    }

    let retry = step.retry.clone();
    let max_attempts = retry.as_ref().map(|r| r.max_attempts).unwrap_or(1);
    let retry_on = retry
        .as_ref()
        .map(|r| r.retry_on.clone())
        .unwrap_or_else(|| RETRYABLE_CLASSES.to_vec());
    let is_delay = step.kind() == StepKind::Delay;

    let running = latest_attempt(state, &step_id);
    let (start, hard_max, reuse_running) = if force_rerun {
        let attempt = next_attempt(state, &step_id);
        (attempt, max_attempts, false)
    } else if is_delay {
        match running {
            Some(record) if record.status == StepStatus::Running => {
                (record.attempt, record.attempt, true)
            }
            _ => {
                let attempt = next_attempt(state, &step_id);
                (attempt, max_attempts, false)
            }
        }
    } else {
        let attempt = next_attempt(state, &step_id);
        (attempt, max_attempts, false)
    };

    if start > hard_max {
        let message = latest_attempt(state, &step_id)
            .and_then(|r| r.error.clone())
            .unwrap_or_else(|| "no attempts remaining".into());
        return Err(StepError::new(
            ErrorClass::Internal,
            message,
            &step_id,
            start,
        ));
    }

    let mut attempt = start;
    loop {
        let previous_running = reuse_running && attempt == start;
        let attempt_started_at = if previous_running {
            latest_attempt(state, &step_id)
                .map(|r| r.started_at)
                .unwrap_or_else(Utc::now)
        } else {
            Utc::now()
        };
        if !previous_running {
            record_step(
                state,
                StepRecord {
                    step_id: step_id.clone(),
                    attempt,
                    status: StepStatus::Running,
                    output: None,
                    error: None,
                    started_at: attempt_started_at,
                    finished_at: None,
                },
            );
            persist(inner, state).await?;
        }

        let timeout = resolve_step_timeout(step, &inner.config);
        let work = async {
            match step.kind() {
                StepKind::ToolCall => {
                    let tool = step.spec.tool.as_deref().ok_or_else(|| {
                        StepError::new(
                            ErrorClass::Validation,
                            "tool_call step is missing 'tool'",
                            &step_id,
                            attempt,
                        )
                    })?;
                    let args = step
                        .spec
                        .args
                        .clone()
                        .unwrap_or_else(|| Value::Object(Map::new()));
                    run_tool_call(inner, state, step, tool, &args, cancel, attempt).await
                }
                StepKind::AgentRun => {
                    let agent = step.spec.agent.as_deref().ok_or_else(|| {
                        StepError::new(
                            ErrorClass::Validation,
                            "agent_run step is missing 'agent'",
                            &step_id,
                            attempt,
                        )
                    })?;
                    let input = step.spec.input.clone().unwrap_or(Value::Null);
                    run_agent_run(inner, state, step, agent, &input, cancel, attempt).await
                }
                StepKind::Delay => {
                    let duration_secs = step.spec.duration_secs.unwrap_or(0);
                    let requested = Duration::from_secs(duration_secs);
                    let remaining = if previous_running {
                        let elapsed = Utc::now()
                            .signed_duration_since(attempt_started_at)
                            .to_std()
                            .unwrap_or_default();
                        requested.saturating_sub(elapsed)
                    } else {
                        requested
                    };
                    if remaining.is_zero() {
                        Ok(serde_json::json!({ "duration_secs": duration_secs }))
                    } else {
                        tokio::select! {
                            _ = tokio::time::sleep(remaining) => {
                                Ok(serde_json::json!({ "duration_secs": duration_secs }))
                            }
                            _ = cancel.cancelled() => Err(StepError::new(
                                ErrorClass::Cancelled,
                                "run cancelled during delay",
                                &step_id,
                                attempt,
                            )),
                        }
                    }
                }
                _ => unreachable!("execute_leaf only handles leaf steps"),
            }
        };

        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(StepError::new(
                                ErrorClass::Cancelled,
                                "run cancelled".to_string(),
                                &step_id,
                                attempt,
                            )),
            result = async {
                match timeout {
                    Some(limit) => match tokio::time::timeout(limit, work).await {
                        Ok(result) => result,
                        Err(_) => Err(StepError::new(
                            ErrorClass::Timeout,
                            format!("step '{}' timed out after {}s", step_id, limit.as_secs()),
                            &step_id,
                            attempt,
                        )),
                    },
                    None => work.await,
                }
            } => result,
        };

        match outcome {
            Ok(output) => {
                record_step(
                    state,
                    StepRecord {
                        step_id: step_id.clone(),
                        attempt,
                        status: StepStatus::Completed,
                        output: Some(output.clone()),
                        error: None,
                        started_at: attempt_started_at,
                        finished_at: Some(Utc::now()),
                    },
                );
                set_context_step(
                    &mut state.run.context,
                    &step_id,
                    StepStatus::Completed,
                    output.clone(),
                    None,
                    attempt,
                );
                persist(inner, state).await?;
                emit_step_event(
                    inner,
                    state,
                    "completed",
                    attempt,
                    &step_id,
                    json!({"output": output}),
                )
                .await;
                return Ok(output);
            }
            Err(mut error) => {
                error.attempt = attempt;
                record_step(
                    state,
                    StepRecord {
                        step_id: step_id.clone(),
                        attempt,
                        status: StepStatus::Failed,
                        output: None,
                        error: Some(error.message.clone()),
                        started_at: attempt_started_at,
                        finished_at: Some(Utc::now()),
                    },
                );
                set_context_step(
                    &mut state.run.context,
                    &step_id,
                    StepStatus::Failed,
                    Value::Null,
                    Some(error.message.clone()),
                    attempt,
                );

                if error.class == ErrorClass::Cancelled {
                    persist(inner, state).await?;
                    emit_step_event(
                        inner,
                        state,
                        "failed",
                        attempt,
                        &step_id,
                        json!({"error": error.message}),
                    )
                    .await;
                    return Err(error);
                }

                let may_retry =
                    attempt < hard_max && error.is_retryable() && retry_on.contains(&error.class);
                if !may_retry {
                    persist(inner, state).await?;
                    emit_step_event(
                        inner,
                        state,
                        "failed",
                        attempt,
                        &step_id,
                        json!({"error": error.message, "retryable": false}),
                    )
                    .await;
                    return Err(error);
                }

                let backoff_ms = retry
                    .as_ref()
                    .map(|r| r.backoff_for(attempt))
                    .unwrap_or(inner.config.default_backoff_ms);
                if backoff_ms > 0 {
                    let cancelled = tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => false,
                        _ = cancel.cancelled() => true,
                    };
                    if cancelled {
                        record_step(
                            state,
                            StepRecord {
                                step_id: step_id.clone(),
                                attempt: attempt.saturating_add(1),
                                status: StepStatus::Failed,
                                output: None,
                                error: Some("run cancelled during backoff".into()),
                                started_at: Utc::now(),
                                finished_at: Some(Utc::now()),
                            },
                        );
                        set_context_step(
                            &mut state.run.context,
                            &step_id,
                            StepStatus::Failed,
                            Value::Null,
                            Some("run cancelled during backoff".into()),
                            attempt.saturating_add(1),
                        );
                        persist(inner, state).await?;
                        return Err(StepError::new(
                            ErrorClass::Cancelled,
                            "run cancelled during backoff",
                            &step_id,
                            attempt,
                        ));
                    }
                }

                emit_step_event(
                    inner,
                    state,
                    "failed",
                    attempt,
                    &step_id,
                    json!({"error": error.message, "retryable": true}),
                )
                .await;
                attempt += 1;
            }
        }
    }
}

// ---------------------------------------------------------------- leaf operations

async fn run_tool_call(
    inner: &Arc<EngineInner>,
    state: &ExecutionState,
    step: &Step,
    tool: &str,
    args: &Value,
    cancel: &CancellationToken,
    attempt: u32,
) -> Result<Value, StepError> {
    let invoker = inner.tools.get(tool).ok_or_else(|| {
        StepError::new(
            ErrorClass::ToolNotDeclared,
            format!("tool '{tool}' is not registered"),
            &step.id,
            attempt,
        )
    })?;

    let root = context_root(&state.run.context);
    let args = resolve_value(args, &root).map_err(|e| {
        StepError::new(
            ErrorClass::Validation,
            format!("resolving args for tool '{tool}': {e}"),
            &step.id,
            attempt,
        )
    })?;

    let tool_ctx = ToolContext {
        agent_id: state.run.workflow_id.clone(),
        agent_version: state
            .run
            .workflow_version
            .clone()
            .unwrap_or_else(|| "0.1.0".into()),
        events: inner.events.clone(),
        approvals: inner.approvals.clone(),
        http: inner.http.clone(),
    };

    let call = async { invoker.invoke(args, &tool_ctx).await };
    let value = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err(StepError::new(ErrorClass::Cancelled, "run cancelled during tool call", &step.id, attempt))
        }
        result = call => match result {
            Ok(value) => value,
            Err(failure) => {
                return Err(StepError::new(failure.class, failure.message, &step.id, attempt))
            }
        }
    };
    Ok(value)
}

async fn run_agent_run(
    inner: &Arc<EngineInner>,
    state: &ExecutionState,
    step: &Step,
    agent: &str,
    input: &Value,
    cancel: &CancellationToken,
    attempt: u32,
) -> Result<Value, StepError> {
    let runner = inner.agent_runner.as_ref().ok_or_else(|| {
        StepError::new(
            ErrorClass::Internal,
            "no agent runner configured",
            &step.id,
            attempt,
        )
    })?;

    let root = context_root(&state.run.context);
    let input = resolve_value(input, &root).map_err(|e| {
        StepError::new(
            ErrorClass::Validation,
            format!("resolving agent input: {e}"),
            &step.id,
            attempt,
        )
    })?;
    let timeout_ms = resolve_step_timeout(step, &inner.config)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);

    let request = AgentRunRequest {
        agent: agent.to_string(),
        input,
        run_id: state.run.id.clone(),
        step_id: step.id.clone(),
        attempt,
        timeout_ms,
        cancel: cancel.clone(),
    };

    match runner.run_agent(request).await {
        Ok(result) => Ok(match result.structured {
            Some(structured) => serde_json::json!({
                "message": result.output,
                "structured": structured,
            }),
            None => result.output,
        }),
        Err(error) => {
            let class = match error {
                AgentRunnerError::NotFound(_) => ErrorClass::AgentNotFound,
                AgentRunnerError::Timeout => ErrorClass::Timeout,
                AgentRunnerError::Cancelled => ErrorClass::Cancelled,
                AgentRunnerError::Invalid(_) => ErrorClass::Validation,
                AgentRunnerError::Failed(_) => ErrorClass::Transient,
            };
            Err(StepError::new(class, error.to_string(), &step.id, attempt))
        }
    }
}

// ---------------------------------------------------------------- state helpers

fn next_attempt(state: &ExecutionState, step_id: &str) -> u32 {
    state
        .steps
        .get(step_id)
        .and_then(|attempts| attempts.keys().max().copied())
        .map_or(1, |attempt| attempt.saturating_add(1))
}

fn latest_attempt<'a>(state: &'a ExecutionState, step_id: &str) -> Option<&'a StepRecord> {
    state
        .steps
        .get(step_id)?
        .values()
        .max_by_key(|record| record.attempt)
}

fn effective_status(steps: &StepMap, step_id: &str) -> Option<StepStatus> {
    latest_attempt_in(steps, step_id).map(|record| record.status)
}

fn latest_attempt_in<'a>(steps: &'a StepMap, step_id: &str) -> Option<&'a StepRecord> {
    steps
        .get(step_id)?
        .values()
        .max_by_key(|record| record.attempt)
}

fn effective_output(steps: &StepMap, step_id: &str) -> Option<Value> {
    latest_attempt_in(steps, step_id).and_then(|record| match record.status {
        StepStatus::Completed => record.output.clone(),
        StepStatus::Skipped => Some(Value::Null),
        StepStatus::Denied => None,
        StepStatus::Running | StepStatus::Failed | StepStatus::Pending => None,
    })
}

fn record_step(state: &mut ExecutionState, record: StepRecord) {
    state
        .steps
        .entry(record.step_id.clone())
        .or_default()
        .insert(record.attempt, record);
}

fn set_context_step(
    context: &mut RunContext,
    step_id: &str,
    status: StepStatus,
    output: Value,
    error: Option<String>,
    attempt: u32,
) {
    context.steps.insert(
        step_id.to_string(),
        StepOutput {
            output,
            status,
            attempt,
            error,
        },
    );
}

async fn record_skipped(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    step: &Step,
    reason: &StepError,
) -> Result<(), EngineError> {
    let attempt = next_attempt(state, &step.id);
    let now = Utc::now();
    record_step(
        state,
        StepRecord {
            step_id: step.id.clone(),
            attempt,
            status: StepStatus::Skipped,
            output: Some(Value::Null),
            error: Some(reason.message.clone()),
            started_at: now,
            finished_at: Some(now),
        },
    );
    set_context_step(
        &mut state.run.context,
        &step.id,
        StepStatus::Skipped,
        Value::Null,
        Some(reason.message.clone()),
        attempt,
    );
    persist(inner, state).await?;
    emit_step_event(
        inner,
        state,
        "skipped",
        attempt,
        &step.id,
        json!({"error": reason.message}),
    )
    .await;
    Ok(())
}

fn resolve_step_ref(
    reference: &StepRef,
    manifest: &WorkflowManifest,
    condition_id: &str,
) -> Result<Step, StepError> {
    match reference {
        StepRef::Inline(step) => Ok(step.clone()),
        StepRef::Id(id) => manifest.step(id).cloned().ok_or_else(|| {
            StepError::new(
                ErrorClass::Validation,
                format!("condition '{condition_id}' references unknown step '{id}'"),
                id,
                0,
            )
        }),
    }
}

async fn persist(inner: &Arc<EngineInner>, state: &ExecutionState) -> Result<(), EngineError> {
    // A cancellation persisted by another process is terminal. A stale
    // in-process run must not write `running`/`completed` back over it; the
    // active runner observes the token or the store watcher and finalizes as
    // cancelled instead.
    if state.run.status != RunStatus::Cancelled
        && matches!(
            inner.store.load(&state.run.id).await?,
            Some(stored) if stored.run.status == RunStatus::Cancelled
        )
    {
        return Ok(());
    }

    let mut run = state.run.clone();
    run.context.steps = state
        .steps
        .iter()
        .filter_map(|(step_id, attempts)| {
            let record = attempts.values().max_by_key(|r| r.attempt)?;
            Some((
                step_id.clone(),
                StepOutput {
                    output: record.output.clone().unwrap_or(Value::Null),
                    status: record.status,
                    attempt: record.attempt,
                    error: record.error.clone(),
                },
            ))
        })
        .collect();
    run.updated_at = Utc::now();
    inner.store.save(&run, &state.steps).await?;
    Ok(())
}

// ---------------------------------------------------------------- outcomes / events

fn outcome(_inner: &Arc<EngineInner>, state: &ExecutionState) -> RunOutcome {
    let outputs = state
        .steps
        .keys()
        .filter_map(|step_id| {
            effective_output(&state.steps, step_id).map(|output| (step_id.clone(), output))
        })
        .collect();

    let pause = if state.run.status == RunStatus::WaitingHandoff {
        state.run.current_step.as_ref().and_then(|step_id| {
            state
                .run
                .manifest
                .step(step_id)
                .and_then(|step| match step.kind() {
                    StepKind::Handoff => {
                        let handoff = step;
                        Some(PauseInfo {
                            step_id: step_id.clone(),
                            prompt: handoff.spec.prompt.clone().unwrap_or_default(),
                            resume_as: handoff.spec.resume_as.clone().unwrap_or_default(),
                        })
                    }
                    _ => None,
                })
        })
    } else {
        None
    };

    RunOutcome {
        run_id: state.run.id.clone(),
        status: state.run.status,
        outputs,
        error: state.run.error.clone(),
        error_class: state.run.error_class,
        failed_step: if state.run.status == RunStatus::Failed {
            state.run.current_step.clone()
        } else {
            None
        },
        pause,
    }
}

async fn finish_run(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    status: RunStatus,
    error: Option<String>,
    error_class: Option<ErrorClass>,
) -> Result<RunOutcome, EngineError> {
    // A cancellation from another process is durable and terminal. If it
    // arrived while this run was still executing, report/persist Cancelled
    // instead of letting a late success/failure overwrite it.
    let (status, error, error_class) =
        if status == RunStatus::Cancelled || !persisted_cancellation(inner, &state.run.id).await? {
            (status, error, error_class)
        } else {
            (
                RunStatus::Cancelled,
                Some("run cancelled".into()),
                Some(ErrorClass::Cancelled),
            )
        };

    state.run.status = status;
    state.run.error = error;
    state.run.error_class = error_class;
    state.run.finished_at = Some(Utc::now());
    state.run.updated_at = Utc::now();
    persist(inner, state).await?;

    let event_type = if status == RunStatus::Completed {
        "agent.run.completed"
    } else {
        "agent.run.failed"
    };
    let duration_ms = state
        .run
        .started_at
        .map(|started| {
            Utc::now()
                .signed_duration_since(started)
                .num_milliseconds()
                .max(0) as u64
        })
        .unwrap_or(0);
    let mut payload = serde_json::json!({
        "run_id": state.run.id,
        "workflow_id": state.run.workflow_id,
        "workflow_version": state.run.workflow_version,
        "status": status,
        "duration_ms": duration_ms,
    });
    if let Some(error) = &state.run.error {
        payload["error"] = Value::String(error.clone());
    }
    if let Some(class) = state.run.error_class {
        payload["error_class"] = Value::String(class.as_str().into());
    }
    emit_event(inner, state, event_type, payload).await;
    Ok(outcome(inner, state))
}

async fn finish_cancelled(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
) -> Result<RunOutcome, EngineError> {
    if let Some(step_id) = state.run.current_step.clone() {
        let needs_record = !matches!(
            effective_status(&state.steps, &step_id),
            Some(StepStatus::Completed | StepStatus::Skipped)
        );
        if needs_record {
            let attempt = next_attempt(state, &step_id);
            let now = Utc::now();
            record_step(
                state,
                StepRecord {
                    step_id: step_id.clone(),
                    attempt,
                    status: StepStatus::Failed,
                    output: None,
                    error: Some("run cancelled".into()),
                    started_at: now,
                    finished_at: Some(now),
                },
            );
            set_context_step(
                &mut state.run.context,
                &step_id,
                StepStatus::Failed,
                Value::Null,
                Some("run cancelled".into()),
                attempt,
            );
        }
    }
    finish_run(
        inner,
        state,
        RunStatus::Cancelled,
        Some("run cancelled".into()),
        Some(ErrorClass::Cancelled),
    )
    .await
}

async fn finish_workflow_timeout(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
) -> Result<RunOutcome, EngineError> {
    if let Some(step_id) = state.run.current_step.clone() {
        if !matches!(
            effective_status(&state.steps, &step_id),
            Some(StepStatus::Completed | StepStatus::Skipped)
        ) {
            let attempt = next_attempt(state, &step_id);
            let now = Utc::now();
            record_step(
                state,
                StepRecord {
                    step_id: step_id.clone(),
                    attempt,
                    status: StepStatus::Failed,
                    output: None,
                    error: Some("workflow timed out".into()),
                    started_at: now,
                    finished_at: Some(now),
                },
            );
            set_context_step(
                &mut state.run.context,
                &step_id,
                StepStatus::Failed,
                Value::Null,
                Some("workflow timed out".into()),
                attempt,
            );
        }
    }
    finish_run(
        inner,
        state,
        RunStatus::Failed,
        Some("workflow timed out".into()),
        Some(ErrorClass::Timeout),
    )
    .await
}

async fn emit_run_event(
    inner: &Arc<EngineInner>,
    state: &ExecutionState,
    event_type: &str,
    payload: Value,
) {
    emit_event(inner, state, event_type, payload).await;
}

async fn emit_step_event(
    inner: &Arc<EngineInner>,
    state: &ExecutionState,
    status: &str,
    attempt: u32,
    step_id: &str,
    extra: Value,
) {
    let payload = serde_json::json!({
        "run_id": state.run.id,
        "step_id": step_id,
        "attempt": attempt,
        "status": status,
    });
    let payload = merge_payload(payload, extra);
    emit_event(inner, state, "tool.call.completed", payload).await;
}

fn merge_payload(mut base: Value, extra: Value) -> Value {
    if let (Some(base_map), Value::Object(extra_map)) = (base.as_object_mut(), extra) {
        for (key, value) in extra_map {
            base_map.insert(key, value);
        }
    }
    base
}

async fn emit_event(
    inner: &Arc<EngineInner>,
    state: &ExecutionState,
    event_type: &str,
    payload: Value,
) {
    let envelope = EventEnvelope::new(
        state.run.workflow_id.clone(),
        state.run.workflow_version.clone(),
        event_type,
        "workflow_run",
        state.run.id.clone(),
        payload,
        Provenance {
            source: "rawmate-workflow".into(),
            method: ProvenanceMethod::Other,
            evidence_refs: Vec::new(),
            confidence: None,
            inferred: false,
        },
        Visibility::Private,
    );
    if let Err(error) = inner.events.emit(envelope).await {
        tracing::warn!(event_type, error, "failed to emit workflow event");
    }
}

// ---------------------------------------------------------------- timeouts

fn resolve_step_timeout(step: &Step, config: &EngineConfig) -> Option<tokio::time::Duration> {
    let seconds = match step.timeout_secs {
        Some(0) => return None,
        Some(seconds) => seconds,
        None => config.default_step_timeout_secs,
    };
    if seconds == 0 {
        None
    } else {
        Some(tokio::time::Duration::from_secs(seconds))
    }
}

fn resolve_workflow_timeout(
    manifest: &WorkflowManifest,
    config: &EngineConfig,
) -> Option<tokio::time::Duration> {
    let seconds = manifest
        .timeout_secs
        .unwrap_or(config.default_workflow_timeout_secs);
    if seconds == 0 {
        None
    } else {
        Some(tokio::time::Duration::from_secs(seconds))
    }
}

async fn request_approval(
    inner: &Arc<EngineInner>,
    state: &mut ExecutionState,
    step: &Step,
    cancel: &CancellationToken,
    action: &str,
    detail: &str,
) -> Result<bool, StepError> {
    let step_id = step.id.clone();
    let run_id = state.run.id.clone();

    // Persist the waiting state before prompting so `workflow status` and a
    // `workflow cancel` in another process see a real human gate, not just a
    // generic running step.
    state.run.status = RunStatus::WaitingApproval;
    state.run.current_step = Some(step_id.clone());
    state.run.updated_at = Utc::now();
    persist(inner, state).await?;
    emit_step_event(
        inner,
        state,
        "approval_requested",
        0,
        &step_id,
        json!({"action": action, "detail": detail}),
    )
    .await;

    let timeout = resolve_step_timeout(step, &inner.config);
    let gate = Arc::clone(&inner.approvals);
    let action_owned = action.to_string();
    let detail_owned = detail.to_string();
    let watcher_inner = Arc::clone(inner);
    let watcher_run_id = run_id.clone();
    let cancelled = || {
        StepError::new(
            ErrorClass::Cancelled,
            "run cancelled while waiting for approval",
            &step_id,
            0,
        )
    };

    let decision = async {
        // Approvals are interactive/IO-bound gates: enforce the step timeout
        // and both cancellation paths while waiting, rather than hanging.
        let work = gate.request(&action_owned, &detail_owned);
        match timeout {
            Some(limit) => match tokio::time::timeout(limit, work).await {
                Ok(approved) => Ok(approved),
                Err(_) => Err(StepError::new(
                    ErrorClass::Timeout,
                    format!(
                        "step '{}' timed out waiting for approval after {}s",
                        step_id,
                        limit.as_secs()
                    ),
                    &step_id,
                    0,
                )),
            },
            None => Ok(work.await),
        }
    };

    let approved = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(cancelled()),
        _ = watch_persisted_cancellation(&watcher_inner, &watcher_run_id) => return Err(cancelled()),
        result = decision => result?,
    };

    // The gate answered; a remote cancellation may have landed at the same
    // moment. Do not write `running` over a persisted `cancelled` run.
    if persisted_cancellation(inner, &run_id).await? {
        return Err(cancelled());
    }

    state.run.status = RunStatus::Running;
    state.run.updated_at = Utc::now();
    persist(inner, state).await?;
    emit_step_event(
        inner,
        state,
        "approval_decision",
        0,
        &step_id,
        json!({"action": action, "approved": approved}),
    )
    .await;
    Ok(approved)
}

async fn persisted_cancellation(inner: &Arc<EngineInner>, run_id: &str) -> Result<bool, StepError> {
    let stored =
        inner.store.load(run_id).await.map_err(|error| {
            StepError::new(ErrorClass::Internal, error.to_string(), "engine", 0)
        })?;
    Ok(stored
        .map(|stored| stored.run.status == RunStatus::Cancelled)
        .unwrap_or(false))
}

async fn watch_persisted_cancellation(inner: &Arc<EngineInner>, run_id: &str) {
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if persisted_cancellation(inner, run_id).await.unwrap_or(false) {
            return;
        }
    }
}

fn manifest_has_agent_run(manifest: &WorkflowManifest) -> bool {
    fn walk(steps: &[Step]) -> bool {
        steps.iter().any(|step| match step.kind() {
            StepKind::AgentRun => true,
            StepKind::Condition => step
                .spec
                .then
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .chain(step.spec.else_.as_deref().unwrap_or(&[]).iter())
                .any(|r| match r {
                    StepRef::Inline(step) => walk(std::slice::from_ref(step)),
                    StepRef::Id(_) => false,
                }),
            StepKind::Parallel => walk(step.spec.steps.as_deref().unwrap_or(&[])),
            StepKind::ToolCall | StepKind::Delay | StepKind::Handoff => false,
        })
    }
    walk(&manifest.steps)
}
