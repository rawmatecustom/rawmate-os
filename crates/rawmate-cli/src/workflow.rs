//! `rawmate workflow` — durable, resumable workflow runs.
//!
//! A workflow is a JSON manifest (`schema_version "0.1.0"`). Runs are executed
//! by `rawmate-workflow`'s engine and persisted through
//! [`JsonFileStore`] (one JSON file per run, atomic writes), so a run can be
//! inspected, resumed after a pause/crash, or cancelled in a later process.
//!
//! Store location: `--store DIR` when given, otherwise `~/.rawmate/workflows`.
//!
//! Output contract (stdout is JSON, one document per command, so it can be
//! piped into `jq`/scripts):
//!
//! * `validate` — the resolved manifest (steps, inputs, execution order) plus
//!   warnings (manifest-level only; `agent_run` steps are supported).
//! * `run` — the final [`RunOutcome`] mapped to a summary: status, per-step
//!   outputs, and on failure the failing step id + error class. Exit codes:
//!   0 completed/paused, 2 failed, 1 usage/manifest/store error.
//! * `status` — the persisted run header plus the latest attempt per step.
//! * `resume` — resumes a `waiting_handoff` run (the `--input` object becomes
//!   the handoff step's output) or replays an interrupted run.
//! * `cancel` — requests cooperative cancellation and reports the resulting
//!   status.
//!
//! `agent_run` steps are executed through
//! [`crate::agent_runner::WorkflowAgentRunner`], which resolves the agent
//! (manifest path or registered id) and runs it with the configured model
//! provider (or the offline `mock` provider for tests/dev). A step whose agent
//! or provider cannot be resolved fails the run with a clear error class —
//! the CLI never fabricates an agent output.
//!
//! Steps with `requires_approval` are gated by an interactive prompt showing
//! the action/detail; `--yes` denies all approvals. A denied step fails the run
//! with `approval_denied` and is not retried.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use rawmate_agent_sdk::{ApprovalGate, Tool};
use rawmate_config::Config;
use rawmate_runtime::{CliApprovalGate, DenyAllApprovals};
use rawmate_tools::default_tools;
use rawmate_workflow::store::{JsonFileStore, RunStore, StepStatus, StoredRun};
use rawmate_workflow::{
    AgentRunner, EngineBuilder, ResumeAs, RunOutcome, RunStatus, SdkToolInvoker, StepKind,
    ToolInvoker, WorkflowEngine, WorkflowManifest,
};
use serde::Serialize;
use serde_json::{Map, Value};

use super::agent_runner::WorkflowAgentRunner;
use super::load_directory_index;

/// Default parent directory for run stores: `~/.rawmate/workflows`.
pub const DEFAULT_STORE_SUBDIR: &str = ".rawmate/workflows";

// ---------------------------------------------------------------- store

/// Resolved store directory plus its handle.
pub struct StoreHandle {
    pub dir: PathBuf,
    pub inner: Arc<dyn RunStore>,
}

impl StoreHandle {
    pub fn open(store: Option<&Path>) -> Result<Self> {
        let dir = store
            .map(Path::to_path_buf)
            .unwrap_or_else(default_store_dir);
        let inner =
            Arc::new(JsonFileStore::new(&dir).map_err(|error| {
                anyhow!("cannot open workflow store {}: {error}", dir.display())
            })?);
        Ok(Self { dir, inner })
    }
}

/// `~/.rawmate/workflows` (falls back to `USERPROFILE` on Windows, then `.`).
pub fn default_store_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(DEFAULT_STORE_SUBDIR)
}

// ---------------------------------------------------------------- inputs

/// Parse repeatable `--input key=value` pairs into a JSON object.
///
/// Values are inferred: `true`/`false` become booleans, integers/floats become
/// JSON numbers, everything else stays a string. Later duplicates override
/// earlier ones (standard repeated-flag behaviour).
pub fn parse_kv_pairs(pairs: &[String]) -> Result<BTreeMap<String, Value>> {
    let mut out = BTreeMap::new();
    for pair in pairs {
        let (key, raw) = pair
            .split_once('=')
            .ok_or_else(|| anyhow!("expected KEY=VALUE, got '{pair}'"))?;
        let key = key.trim();
        if key.is_empty() {
            return Err(anyhow!("empty input name in '{pair}'"));
        }
        out.insert(key.to_string(), coerce_input_value(raw));
    }
    Ok(out)
}

fn coerce_input_value(raw: &str) -> Value {
    if raw == "true" {
        return Value::Bool(true);
    }
    if raw == "false" {
        return Value::Bool(false);
    }
    if let Ok(int) = raw.parse::<i64>() {
        return Value::Number(int.into());
    }
    if let Ok(float) = raw.parse::<f64>() {
        if let Some(number) = serde_json::Number::from_f64(float) {
            return Value::Number(number);
        }
    }
    Value::String(raw.to_string())
}

/// Build the run input object, honouring declared input types: a `string`
/// input given as `--input q=42` stays the string `"42"` instead of a number.
pub fn build_inputs(pairs: &[String], manifest: &WorkflowManifest) -> Result<Value> {
    let raw = parse_kv_pairs(pairs)?;
    let mut obj = Map::new();
    for (key, value) in raw {
        let value = match manifest.inputs.get(&key) {
            Some(spec) if spec.kind == "string" => Value::String(value_to_string(&value)),
            _ => value,
        };
        obj.insert(key, value);
    }
    Ok(Value::Object(obj))
}

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        other => other.to_string(),
    }
}

/// Build the handoff response object for `workflow resume`.
///
/// Handoff replies are human-supplied text, so every value is passed through
/// as a string: `--input answer=42` yields `"42"`, not the number `42`. This
/// matters because the engine stores the object as the handoff step's output
/// and workflow templates interpolate it into tool args (which usually expect
/// strings).
pub fn build_handoff_inputs(pairs: &[String]) -> Result<Value> {
    let raw = parse_kv_pairs(pairs)?;
    let mut obj = Map::new();
    for (key, value) in raw {
        obj.insert(key, Value::String(value_to_string(&value)));
    }
    Ok(Value::Object(obj))
}

// ---------------------------------------------------------------- manifests

/// Read and structurally validate a workflow manifest.
pub fn load_manifest(path: &Path) -> Result<WorkflowManifest> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read workflow manifest {}", path.display()))?;
    WorkflowManifest::parse(&text).map_err(|error| anyhow!("{} ({})", error, path.display()))
}

// ---------------------------------------------------------------- engine

/// Options threaded from the CLI into workflow commands.
pub struct WorkflowOptions {
    /// `--yes`: deny all approvals instead of prompting.
    pub deny_all_approvals: bool,
    /// Directory searched for agent manifests by id (default `agents`).
    pub agents_dir: PathBuf,
}

fn approval_gate(deny_all: bool) -> Arc<dyn ApprovalGate> {
    if deny_all {
        Arc::new(DenyAllApprovals)
    } else {
        Arc::new(CliApprovalGate)
    }
}

/// Build the tool set shared by the workflow engine and agent sub-runs so an
/// agent sees the same registry (echo, directory, http, emit, approval,
/// data-provider) as the workflow itself.
///
/// The data-provider client shares the workflow's `Memory` so spend
/// ledger/call log/enrichment cache land in the same DB as runs. The
/// customer tag is the installation id when known, else `"local"`.
fn tools_for(cfg: &Config, memory: &Arc<rawmate_memory::Memory>) -> Result<Vec<Arc<dyn Tool>>> {
    let directory = load_directory_best_effort(cfg);
    let customer = memory
        .kv_get("installation_id")?
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "local".to_string());
    let data_client = rawmate_treg::TregClient::new(
        rawmate_treg::TregSettings::from_config(cfg),
        memory.clone(),
        customer,
    );
    let outreach = rawmate_tools::outreach::SmtpMailer::from_config(cfg).map(Arc::new);
    let mailbox = rawmate_tools::mailbox::MailboxClient::from_config(cfg).map(Arc::new);
    Ok(default_tools(
        None,
        directory,
        cfg.network.http_allow_hosts.clone(),
        Some(Arc::new(data_client)),
        outreach,
        memory.clone(),
        mailbox,
    ))
}

fn wire_tools(
    store: Arc<dyn RunStore>,
    invokers: Vec<Arc<dyn ToolInvoker>>,
) -> Result<WorkflowEngine> {
    let mut builder: EngineBuilder = WorkflowEngine::builder().store(store);
    for invoker in invokers {
        builder = builder.tool_invoker(invoker);
    }
    builder
        .build()
        .map_err(|error| anyhow!("cannot build workflow engine: {error}"))
}

fn build_engine(
    store: Arc<dyn RunStore>,
    tools: Vec<Arc<dyn Tool>>,
    runner: Arc<dyn AgentRunner>,
    approvals: Arc<dyn ApprovalGate>,
) -> Result<WorkflowEngine> {
    let invokers: Vec<Arc<dyn ToolInvoker>> = tools
        .into_iter()
        .map(|tool| Arc::new(SdkToolInvoker::new(tool)) as Arc<dyn ToolInvoker>)
        .collect();
    let mut builder: EngineBuilder = WorkflowEngine::builder().store(store);
    for invoker in invokers {
        builder = builder.tool_invoker(invoker);
    }
    builder
        .agent_runner(runner)
        .approvals(approvals)
        .build()
        .map_err(|error| anyhow!("cannot build workflow engine: {error}"))
}

/// Engine for commands that never execute steps (e.g. `cancel`).
fn engine_with_store(store: Arc<dyn RunStore>) -> Result<WorkflowEngine> {
    wire_tools(store, Vec::new())
}

/// Build an engine wired with the CLI's agent runner and approval gate.
///
/// The engine and agent sub-runs share one tool registry and one memory DB, so
/// a workflow and its agents see the same tools and a single audit trail.
fn build_workflow_engine(
    cfg: &Config,
    store: Arc<dyn RunStore>,
    options: &WorkflowOptions,
) -> Result<WorkflowEngine> {
    let memory = super::open_memory(cfg)?;
    let tools = tools_for(cfg, &memory)?;
    let approvals = approval_gate(options.deny_all_approvals);
    let runner = Arc::new(WorkflowAgentRunner::new(
        memory.clone(),
        cfg.clone(),
        tools.clone(),
        approvals.clone(),
        options.agents_dir.clone(),
    ));
    build_engine(store, tools, runner, approvals)
}

/// Load the configured snapshot when one is configured, but never let a
/// missing/broken snapshot block a workflow that does not use directory tools.
fn load_directory_best_effort(cfg: &Config) -> Option<Arc<rawmate_directory::DirectoryIndex>> {
    match load_directory_index(cfg) {
        Ok(index) => index,
        Err(error) => {
            // `load_directory_index` returns Ok(None) when no snapshot is
            // configured, so a warning here means one is configured but broken.
            eprintln!("warning: {error}; directory_* tools will fail when called");
            None
        }
    }
}

// ---------------------------------------------------------------- summaries

fn wire<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn status_str(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "queued",
        RunStatus::Running => "running",
        RunStatus::WaitingApproval => "waiting_approval",
        RunStatus::WaitingHandoff => "paused",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::Interrupted => "interrupted",
    }
}

#[derive(Debug, Serialize)]
struct PauseSummary {
    step_id: String,
    prompt: String,
    resume_as: String,
}

#[derive(Debug, Serialize)]
struct WorkflowRunSummary {
    run_id: String,
    workflow_id: String,
    workflow_version: Option<String>,
    status: String,
    outputs: BTreeMap<String, Value>,
    error: Option<String>,
    failed_step: Option<String>,
    error_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pause: Option<PauseSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_command: Option<String>,
}

fn summarize(manifest: &WorkflowManifest, outcome: RunOutcome) -> WorkflowRunSummary {
    let pause = outcome.pause.as_ref().map(|pause| PauseSummary {
        step_id: pause.step_id.clone(),
        prompt: pause.prompt.clone(),
        resume_as: match &pause.resume_as {
            ResumeAs::UserInput => "user_input".to_string(),
            ResumeAs::Agent(agent) => agent.clone(),
        },
    });
    WorkflowRunSummary {
        run_id: outcome.run_id.clone(),
        workflow_id: manifest.id.clone(),
        workflow_version: Some(manifest.version.clone()),
        status: status_str(outcome.status).to_string(),
        outputs: outcome.outputs,
        error: outcome.error,
        failed_step: outcome.failed_step,
        error_class: outcome.error_class.map(|class| class.as_str().to_string()),
        pause,
        resume_command: None,
    }
}

fn print_summary(summary: &WorkflowRunSummary) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(summary)?);
    Ok(())
}

// ---------------------------------------------------------------- validate

#[derive(Serialize)]
struct InputInfo {
    #[serde(rename = "type")]
    kind: String,
    required: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
}

#[derive(Serialize)]
struct StepInfo {
    id: String,
    kind: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    after: Vec<String>,
    timeout_secs: Option<u64>,
    on_error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
}

#[derive(Serialize)]
struct AgentRunInfo {
    step_id: String,
    agent: String,
}

#[derive(Serialize)]
struct ValidateReport {
    file: String,
    valid: bool,
    schema_version: String,
    id: String,
    name: String,
    version: String,
    step_count: usize,
    inputs: BTreeMap<String, InputInfo>,
    steps: Vec<StepInfo>,
    execution_order: Vec<String>,
    timeout_secs: Option<u64>,
    agent_runs: Vec<AgentRunInfo>,
    warnings: Vec<String>,
}

fn validate_report(manifest: &WorkflowManifest, file: &Path) -> ValidateReport {
    let (execution_order, valid, warnings) = match rawmate_workflow::execution_order(manifest) {
        Ok(indices) => (
            indices
                .into_iter()
                .map(|index| manifest.steps[index].id.clone())
                .collect(),
            true,
            Vec::new(),
        ),
        Err(error) => (Vec::new(), false, vec![format!("execution order: {error}")]),
    };

    let agent_runs: Vec<AgentRunInfo> = manifest
        .steps
        .iter()
        .filter(|step| step.kind() == StepKind::AgentRun)
        .map(|step| AgentRunInfo {
            step_id: step.id.clone(),
            agent: step.spec.agent.clone().unwrap_or_default(),
        })
        .collect();

    ValidateReport {
        file: file.display().to_string(),
        valid,
        schema_version: manifest.schema_version.clone(),
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        step_count: manifest.steps.len(),
        inputs: manifest
            .inputs
            .iter()
            .map(|(name, spec)| {
                (
                    name.clone(),
                    InputInfo {
                        kind: spec.kind.clone(),
                        required: spec.required,
                        description: spec.description.clone(),
                    },
                )
            })
            .collect(),
        steps: manifest
            .steps
            .iter()
            .map(|step| StepInfo {
                id: step.id.clone(),
                kind: wire(&step.kind()),
                after: step.after.clone(),
                timeout_secs: step.timeout_secs,
                on_error: wire(&step.on_error),
                tool: step.spec.tool.clone(),
                agent: step.spec.agent.clone(),
                prompt: step.spec.prompt.clone(),
            })
            .collect(),
        execution_order,
        timeout_secs: manifest.timeout_secs,
        agent_runs,
        warnings,
    }
}

fn cmd_workflow_validate(file: &Path) -> Result<()> {
    let manifest = load_manifest(file)?;
    let report = validate_report(&manifest, file);
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

// ---------------------------------------------------------------- run / status / resume / cancel

async fn cmd_workflow_run(
    cfg: &Config,
    file: &Path,
    inputs: &[String],
    store: Option<&Path>,
    options: &WorkflowOptions,
) -> Result<()> {
    let manifest = load_manifest(file)?;
    let input = build_inputs(inputs, &manifest)?;
    let handle = StoreHandle::open(store)?;
    let engine = build_workflow_engine(cfg, handle.inner.clone(), options)?;
    let outcome = engine.run_manifest(&manifest, input).await?;
    let mut summary = summarize(&manifest, outcome);
    if summary.status == "paused" {
        summary.resume_command = Some(format!(
            "rawmate workflow resume {} --input key=value --store {}",
            summary.run_id,
            handle.dir.display()
        ));
    }
    print_summary(&summary)?;
    if summary.status == "failed" {
        std::process::exit(2);
    }
    Ok(())
}

#[derive(Serialize)]
struct StepStatusInfo {
    status: String,
    attempt: u32,
    output: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct WorkflowStatusReport {
    run_id: String,
    workflow_id: String,
    workflow_version: Option<String>,
    status: String,
    current_step: Option<String>,
    error: Option<String>,
    error_class: Option<String>,
    created_at: String,
    updated_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    step_count: usize,
    completed_steps: Vec<String>,
    failed_steps: Vec<String>,
    steps: BTreeMap<String, StepStatusInfo>,
}

fn status_report(stored: StoredRun) -> WorkflowStatusReport {
    let run = &stored.run;
    let mut steps = BTreeMap::new();
    let mut completed = Vec::new();
    let mut failed = Vec::new();

    for (step_id, attempts) in &stored.steps {
        let Some(record) = attempts.values().max_by_key(|record| record.attempt) else {
            continue;
        };
        if matches!(record.status, StepStatus::Completed | StepStatus::Skipped) {
            completed.push(step_id.clone());
        }
        if matches!(record.status, StepStatus::Failed | StepStatus::Denied) {
            failed.push(step_id.clone());
        }
        steps.insert(
            step_id.clone(),
            StepStatusInfo {
                status: wire(&record.status),
                attempt: record.attempt,
                output: record.output.clone().unwrap_or(Value::Null),
                error: record.error.clone(),
            },
        );
    }
    completed.sort();
    failed.sort();

    WorkflowStatusReport {
        run_id: run.id.clone(),
        workflow_id: run.workflow_id.clone(),
        workflow_version: run.workflow_version.clone(),
        status: status_str(run.status).to_string(),
        current_step: if run.status == RunStatus::Completed {
            // Nothing is running; the last finished step is not a cursor.
            None
        } else {
            run.current_step.clone()
        },
        error: run.error.clone(),
        error_class: run.error_class.map(|class| class.as_str().to_string()),
        created_at: run.created_at.to_rfc3339(),
        updated_at: run.updated_at.to_rfc3339(),
        started_at: run.started_at.map(|value| value.to_rfc3339()),
        finished_at: run.finished_at.map(|value| value.to_rfc3339()),
        step_count: steps.len(),
        completed_steps: completed,
        failed_steps: failed,
        steps,
    }
}

async fn cmd_workflow_status(run_id: &str, store: Option<&Path>) -> Result<()> {
    let handle = StoreHandle::open(store)?;
    let stored = handle.inner.load(run_id).await?.ok_or_else(|| {
        anyhow!(
            "workflow run '{run_id}' not found in {} (pass --store if it lives elsewhere)",
            handle.dir.display()
        )
    })?;
    println!("{}", serde_json::to_string_pretty(&status_report(stored))?);
    Ok(())
}

async fn cmd_workflow_resume(
    cfg: &Config,
    run_id: &str,
    inputs: &[String],
    store: Option<&Path>,
    options: &WorkflowOptions,
) -> Result<()> {
    let handle = StoreHandle::open(store)?;
    let stored = handle.inner.load(run_id).await?.ok_or_else(|| {
        anyhow!(
            "workflow run '{run_id}' not found in {} (pass --store if it lives elsewhere)",
            handle.dir.display()
        )
    })?;
    if stored.run.status == RunStatus::WaitingHandoff && inputs.is_empty() {
        let step = stored
            .run
            .current_step
            .clone()
            .unwrap_or_else(|| "<handoff>".into());
        return Err(anyhow!(
            "workflow run '{run_id}' is paused at handoff step '{step}'; pass the response with --input key=value (e.g. --input answer=42)"
        ));
    }
    let input = build_handoff_inputs(inputs)?;
    let engine = build_workflow_engine(cfg, handle.inner.clone(), options)?;
    let outcome = engine.resume(run_id, Some(input)).await?;
    let mut summary = summarize(&stored.run.manifest, outcome);
    if summary.status == "paused" {
        summary.resume_command = Some(format!(
            "rawmate workflow resume {} --input key=value --store {}",
            summary.run_id,
            handle.dir.display()
        ));
    }
    print_summary(&summary)?;
    if summary.status == "failed" {
        std::process::exit(2);
    }
    Ok(())
}

#[derive(Serialize)]
struct CancelReport {
    run_id: String,
    cancelled: bool,
    status: String,
    current_step: Option<String>,
}

async fn cmd_workflow_cancel(run_id: &str, store: Option<&Path>) -> Result<()> {
    let handle = StoreHandle::open(store)?;
    let engine = engine_with_store(handle.inner.clone())?;
    let cancelled = engine.cancel(run_id).await?;
    let stored = handle.inner.load(run_id).await?.ok_or_else(|| {
        anyhow!("workflow run '{run_id}' disappeared before its status could be read")
    })?;
    println!(
        "{}",
        serde_json::to_string_pretty(&CancelReport {
            run_id: run_id.to_string(),
            cancelled,
            status: status_str(stored.run.status).to_string(),
            current_step: stored.run.current_step.clone(),
        })?
    );
    Ok(())
}

// ---------------------------------------------------------------- dispatch

pub async fn run_command(
    cfg: &Config,
    action: WorkflowAction,
    options: WorkflowOptions,
) -> Result<()> {
    match action {
        WorkflowAction::Validate { file } => cmd_workflow_validate(&file),
        WorkflowAction::Run { file, input, store } => {
            cmd_workflow_run(cfg, &file, &input, store.as_deref(), &options).await
        }
        WorkflowAction::Status { run_id, store } => {
            cmd_workflow_status(&run_id, store.as_deref()).await
        }
        WorkflowAction::Resume {
            run_id,
            input,
            store,
        } => cmd_workflow_resume(cfg, &run_id, &input, store.as_deref(), &options).await,
        WorkflowAction::Cancel { run_id, store } => {
            cmd_workflow_cancel(&run_id, store.as_deref()).await
        }
    }
}

/// `rawmate workflow <validate|run|status|resume|cancel> ...`
#[derive(clap::Subcommand)]
pub enum WorkflowAction {
    /// Validate a workflow manifest and print its resolved structure
    Validate {
        /// Workflow manifest JSON file
        file: PathBuf,
    },
    /// Run a workflow to completion, pause, or failure
    Run {
        /// Workflow manifest JSON file
        file: PathBuf,
        /// Workflow input as KEY=VALUE (repeatable; numbers/bools inferred)
        #[arg(long, value_name = "KEY=VALUE")]
        input: Vec<String>,
        /// Persistent run store directory (default: ~/.rawmate/workflows)
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Show the persisted state of a workflow run
    Status {
        /// Run id
        run_id: String,
        /// Run store directory (default: ~/.rawmate/workflows)
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Resume a paused/interrupted run; `--input` values (strings) become the
    /// handoff step's output when paused
    Resume {
        /// Run id
        run_id: String,
        /// Handoff response as KEY=VALUE (repeatable; values are passed as
        /// strings); required when the run is paused at a handoff
        #[arg(long, value_name = "KEY=VALUE")]
        input: Vec<String>,
        /// Run store directory (default: ~/.rawmate/workflows)
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// Cancel a queued/running/paused run
    Cancel {
        /// Run id
        run_id: String,
        /// Run store directory (default: ~/.rawmate/workflows)
        #[arg(long)]
        store: Option<PathBuf>,
    },
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_sdk::{Tool, ToolContext, ToolError};
    use rawmate_memory::Memory;
    use rawmate_workflow::{AgentRunRequest, AgentRunnerError};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    struct FnTool {
        name: &'static str,
        f: Arc<dyn Fn(Value) -> Result<Value, ToolError> + Send + Sync>,
    }

    #[async_trait::async_trait]
    impl Tool for FnTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "test tool"
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }
        async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
            (self.f)(args)
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rawmate-cli-wf-{tag}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn engine(store: Arc<dyn RunStore>, tools: Vec<Arc<dyn Tool>>) -> WorkflowEngine {
        let invokers = tools
            .into_iter()
            .map(|tool| Arc::new(SdkToolInvoker::new(tool)) as Arc<dyn ToolInvoker>)
            .collect();
        wire_tools(store, invokers).expect("build engine")
    }

    fn manifest(json: Value) -> WorkflowManifest {
        WorkflowManifest::from_value(json).expect("valid manifest")
    }

    #[test]
    fn kv_pairs_coerce_scalars() {
        let pairs = vec![
            "count=3".to_string(),
            "ratio=1.5".to_string(),
            "flag=true".to_string(),
            "off=false".to_string(),
            "text=find HVAC".to_string(),
        ];
        let inputs = parse_kv_pairs(&pairs).unwrap();
        assert_eq!(inputs.get("count"), Some(&json!(3)));
        assert_eq!(inputs.get("ratio"), Some(&json!(1.5)));
        assert_eq!(inputs.get("flag"), Some(&json!(true)));
        assert_eq!(inputs.get("off"), Some(&json!(false)));
        assert_eq!(inputs.get("text"), Some(&json!("find HVAC")));
    }

    #[test]
    fn kv_pairs_require_equals() {
        let error = parse_kv_pairs(&["count".to_string()])
            .unwrap_err()
            .to_string();
        assert!(error.contains("KEY=VALUE"), "{error}");
    }

    #[test]
    fn build_inputs_keeps_declared_strings_as_strings() {
        let manifest = manifest(json!({
            "schema_version": "0.1.0",
            "id": "test/inputs",
            "inputs": {
                "query": { "type": "string" },
                "limit": { "type": "integer" }
            },
            "steps": [
                { "id": "s", "kind": "tool_call", "tool": "echo", "args": { "text": "x" } }
            ]
        }));
        let inputs =
            build_inputs(&["query=42".to_string(), "limit=7".to_string()], &manifest).unwrap();
        let object = inputs.as_object().unwrap();
        assert_eq!(object.get("query"), Some(&json!("42")));
        assert_eq!(object.get("limit"), Some(&json!(7)));
    }

    #[test]
    fn handoff_inputs_are_always_strings() {
        let inputs =
            build_handoff_inputs(&["answer=42".to_string(), "flag=true".to_string()]).unwrap();
        let object = inputs.as_object().unwrap();
        assert_eq!(object.get("answer"), Some(&json!("42")));
        assert_eq!(object.get("flag"), Some(&json!("true")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn engine_without_runner_refuses_agent_run() {
        let dir = temp_dir("no-runner");
        let store = Arc::new(JsonFileStore::new(&dir).unwrap());
        let wf = manifest(json!({
            "schema_version": "0.1.0",
            "id": "test/no-runner",
            "steps": [
                { "id": "think", "kind": "agent_run", "agent": "missing", "input": { "message": "hi" } }
            ]
        }));
        // The engine refuses to execute an agent run without a runner. The CLI
        // always wires one; this pins the contract that a missing runner can
        // never produce a fake success.
        let error = engine_with_store(store)
            .expect("engine builds")
            .run_manifest(&wf, json!({}))
            .await
            .expect_err("agent run without a runner must fail");
        assert!(error.to_string().contains("no agent runner"), "{error}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn runner_executes_registered_agent_with_mock_provider() {
        let dir = temp_dir("runner-ok");
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("worker.json"),
            json!({
                "schema_version": "0.1.0",
                "id": "test/worker",
                "name": "Worker",
                "version": "0.1.0",
                "side": "shared",
                "system_prompt": "You are a test worker."
            })
            .to_string(),
        )
        .unwrap();

        let memory = Arc::new(Memory::open(dir.join("rawmate.db")).unwrap());
        let cfg = mock_config(&dir.join("rawmate.db"));
        let tools = rawmate_tools::default_tools(
            None,
            None,
            Vec::new(),
            None,
            None,
            memory.clone(),
            rawmate_tools::mailbox::MailboxClient::from_config(&cfg).map(Arc::new),
        );
        let runner = WorkflowAgentRunner::new(
            memory,
            cfg,
            tools.clone(),
            Arc::new(DenyAllApprovals),
            agents,
        );

        let result = runner
            .run_agent(AgentRunRequest {
                agent: "test/worker".into(),
                input: json!({ "message": "hi" }),
                run_id: "test-run".into(),
                step_id: "think".into(),
                attempt: 1,
                timeout_ms: 0,
                cancel: CancellationToken::new(),
            })
            .await
            .expect("agent runs with the mock provider");

        assert_eq!(result.output["answer"], json!("mock response: hi"));
        assert_eq!(result.output["provider"], json!("mock"));
        assert_eq!(result.output["model"], json!("mock-1"));
        assert!(
            result.output.get("run_id").is_none(),
            "sub-run id must not leak into the step output: {}",
            result.output
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn runner_refuses_unconfigured_provider_and_missing_agent() {
        let dir = temp_dir("runner-refuse");
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("broken.json"),
            json!({
                "schema_version": "0.1.0",
                "id": "test/broken",
                "name": "Broken",
                "version": "0.1.0",
                "side": "shared",
                "model": { "provider": "absent" }
            })
            .to_string(),
        )
        .unwrap();

        let memory = Arc::new(Memory::open(dir.join("rawmate.db")).unwrap());
        let cfg = mock_config(&dir.join("rawmate.db"));
        let tools = rawmate_tools::default_tools(
            None,
            None,
            Vec::new(),
            None,
            None,
            memory.clone(),
            rawmate_tools::mailbox::MailboxClient::from_config(&cfg).map(Arc::new),
        );
        let runner =
            WorkflowAgentRunner::new(memory, cfg, tools, Arc::new(DenyAllApprovals), agents);

        let error = run_refusing(&runner, "test/broken").await;
        assert!(matches!(error, AgentRunnerError::Invalid(_)), "{error:?}");
        assert!(error.to_string().contains("not configured"), "{error}");

        let missing = run_refusing(&runner, "test/nope").await;
        assert!(
            matches!(missing, AgentRunnerError::NotFound(_)),
            "{missing:?}"
        );
        assert!(missing.to_string().contains("not found"), "{missing}");

        std::fs::remove_dir_all(&dir).ok();
    }

    async fn run_refusing(runner: &WorkflowAgentRunner, agent: &str) -> AgentRunnerError {
        match runner
            .run_agent(AgentRunRequest {
                agent: agent.to_string(),
                input: json!({ "message": "hi" }),
                run_id: "test-run".into(),
                step_id: "think".into(),
                attempt: 1,
                timeout_ms: 0,
                cancel: CancellationToken::new(),
            })
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("agent '{agent}' should have been refused"),
        }
    }

    fn mock_config(db: &Path) -> Config {
        Config {
            model: rawmate_config::ModelConfig {
                default_provider: "mock".to_string(),
                default_model: Some("mock-1".to_string()),
                ..Default::default()
            },
            providers: [(
                "mock".to_string(),
                rawmate_config::ProviderConfig {
                    kind: "mock".to_string(),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            runtime: rawmate_config::RuntimeConfig {
                db_path: db.to_string_lossy().into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_pause_resume_is_durable_across_processes() {
        let dir = temp_dir("durable");
        let store = Arc::new(JsonFileStore::new(&dir).unwrap());
        let echo = Arc::new(FnTool {
            name: "echo",
            f: Arc::new(|args: Value| {
                Ok(json!({ "echo": args.get("text").cloned().unwrap_or(Value::Null) }))
            }),
        });

        let manifest = manifest(json!({
            "schema_version": "0.1.0",
            "id": "test/handoff",
            "steps": [
                { "id": "greet", "kind": "tool_call", "tool": "echo", "args": { "text": "hi" } },
                { "id": "ask", "kind": "handoff", "prompt": "What is the answer?" },
                { "id": "finish", "kind": "tool_call", "tool": "echo", "args": { "text": "{{steps.ask.output.answer}}" } }
            ]
        }));

        let first = engine(store.clone(), vec![echo.clone()])
            .run_manifest(&manifest, json!({}))
            .await
            .expect("first run");
        assert_eq!(first.status, RunStatus::WaitingHandoff);
        let pause = outcome_pause(&first).expect("pause info");
        assert_eq!(pause.step_id, "ask");

        // Resume in a fresh engine/store handle, as a later process would.
        let resumed = engine(store.clone(), vec![echo])
            .resume(&first.run_id, Some(json!({ "answer": "42" })))
            .await
            .expect("resume");
        assert_eq!(resumed.status, RunStatus::Completed);
        assert_eq!(
            resumed.outputs.get("finish"),
            Some(&json!({ "echo": "42" }))
        );

        // A brand-new engine reading the same store sees the completed run.
        let reloaded = engine(store.clone(), vec![])
            .run(&first.run_id)
            .await
            .expect("reloaded run");
        assert_eq!(reloaded.status, RunStatus::Completed);
        assert_eq!(
            reloaded.outputs.get("finish"),
            Some(&json!({ "echo": "42" }))
        );

        let stored = store.load(&first.run_id).await.unwrap().unwrap();
        assert_eq!(stored.run.status, RunStatus::Completed);
        assert_eq!(stored.steps.len(), 3);

        std::fs::remove_dir_all(&dir).ok();
    }

    fn outcome_pause(outcome: &RunOutcome) -> Option<&rawmate_workflow::PauseInfo> {
        outcome.pause.as_ref()
    }

    #[test]
    fn validate_report_flags_cycle_instead_of_hardcoding_valid() {
        let manifest: WorkflowManifest = serde_json::from_value(json!({
            "schema_version": "0.1.0",
            "id": "cycle/unit",
            "steps": [
                {"id": "a", "kind": "delay", "duration_secs": 0, "after": ["b"]},
                {"id": "b", "kind": "delay", "duration_secs": 0, "after": ["a"]}
            ]
        }))
        .unwrap();

        let report = validate_report(&manifest, Path::new("cycle.json"));
        assert!(!report.valid);
        assert!(report
            .warnings
            .iter()
            .any(|warning| warning.contains("execution order")));
        assert!(report.execution_order.is_empty());
    }
}
