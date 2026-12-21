//! CLI implementation of [`rawmate_workflow::AgentRunner`].
//!
//! A workflow `agent_run` step is resolved here (agent path or registered id
//! under the agents directory), validated against the configured providers,
//! and executed through `rawmate_runtime`'s prompt loop with the CLI's tools,
//! memory, and approval gate. The engine only ever sees this opaque runner, so
//! it never loads agent manifests or model providers itself.
//!
//! Determinism: the step output is a stable projection of the sub-run
//! (`answer`, `steps`, `model`, `provider`). The sub-run id and token counters
//! are intentionally omitted so repeated runs of the same workflow produce the
//! same JSON for the same input/provider.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rawmate_agent_protocol::AgentManifest;
use rawmate_agent_sdk::{AgentError, ApprovalGate, EventSink, Tool};
use rawmate_memory::Memory;
use rawmate_runtime::{
    load_manifest_dir, load_manifest_file, AgentRuntime, CancellationToken as RuntimeCancellation,
    MemoryEventSink,
};
use rawmate_workflow::{AgentRunRequest, AgentRunResult, AgentRunner, AgentRunnerError};
use serde_json::{Map, Value};

/// Executes agent manifests through the runtime's prompt loop.
pub struct WorkflowAgentRunner {
    runtime: Arc<AgentRuntime>,
    agents_dir: PathBuf,
}

impl WorkflowAgentRunner {
    pub fn new(
        memory: Arc<Memory>,
        config: rawmate_config::Config,
        tools: Vec<Arc<dyn Tool>>,
        approvals: Arc<dyn ApprovalGate>,
        agents_dir: PathBuf,
    ) -> Self {
        let events: Arc<dyn EventSink> = Arc::new(MemoryEventSink::new(memory.clone()));
        let runtime = Arc::new(AgentRuntime::new(memory, config, tools, events, approvals));
        Self {
            runtime,
            agents_dir,
        }
    }

    /// Resolve an agent reference to a manifest and its effective system prompt.
    ///
    /// Resolution order: an existing file path (relative to the cwd), then a
    /// manifest id under the configured agents directory. Anything else is a
    /// `NotFound` — never a fabricated output.
    fn resolve(&self, agent: &str) -> Result<(AgentManifest, String), AgentRunnerError> {
        let path = PathBuf::from(agent);
        if path.is_file() {
            return load_agent_file(&path);
        }

        let manifests = load_manifest_dir(&self.agents_dir).map_err(|error| {
            AgentRunnerError::Invalid(format!(
                "cannot scan agents directory {}: {error}",
                self.agents_dir.display()
            ))
        })?;
        if let Some((_, manifest_path)) =
            manifests.iter().find(|(manifest, _)| manifest.id == agent)
        {
            return load_agent_file(manifest_path);
        }

        Err(AgentRunnerError::NotFound(format!(
            "agent '{agent}' not found — pass the path to an agent manifest.json or add it to {}",
            self.agents_dir.display()
        )))
    }

    /// Fail fast (before spending a model call) when the agent's provider is
    /// not configured, so production never silently falls back to something
    /// else and never reports success without a real model/tool execution.
    fn check_provider(&self, manifest: &AgentManifest) -> Result<(), AgentRunnerError> {
        let provider = manifest
            .model
            .as_ref()
            .map(|selection| selection.provider.as_str())
            .unwrap_or_else(|| self.runtime.config.model.default_provider.as_str());
        if self.runtime.config.providers.contains_key(provider) {
            return Ok(());
        }
        Err(AgentRunnerError::Invalid(format!(
            "provider '{provider}' is not configured for agent '{}' — add [providers.{provider}] to rawmate.toml, or set [model] default_provider to a configured provider",
            manifest.id
        )))
    }

    /// Run one agent sub-run, honoring the engine's cancellation/step timeout.
    ///
    /// The sub-run runs in a detached task so it can finalize its own memory
    /// record (as cancelled/failed) if the engine drops this future on a step
    /// timeout or run cancellation; the watcher forwards both signals to the
    /// runtime's cancellation token.
    async fn run_sub_run(
        &self,
        manifest: AgentManifest,
        system_prompt: String,
        input: Value,
        cancel: tokio_util::sync::CancellationToken,
        timeout_ms: u64,
    ) -> Result<Value, AgentRunnerError> {
        let runtime = Arc::clone(&self.runtime);
        let token = RuntimeCancellation::new();
        let engine_cancel = cancel.clone();
        let task_cancel = cancel.clone();
        let (result_tx, result_rx) =
            tokio::sync::oneshot::channel::<Result<Value, anyhow::Error>>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let task = tokio::spawn(async move {
            let watcher_token = token.clone();
            let watcher = tokio::spawn(async move {
                tokio::select! {
                    _ = task_cancel.cancelled() => watcher_token.cancel(),
                    _ = done_rx => {}
                    _ = async {
                        if timeout_ms == 0 {
                            std::future::pending::<()>().await
                        } else {
                            tokio::time::sleep(Duration::from_millis(timeout_ms)).await
                        }
                    } => watcher_token.cancel(),
                }
            });
            let result = runtime
                .run_prompt_cancellable(manifest, system_prompt, input, Vec::new(), token)
                .await;
            let _ = done_tx.send(());
            drop(watcher);
            let _ = result_tx.send(result);
        });

        let outcome = tokio::select! {
            _ = engine_cancel.cancelled() => Err(AgentRunnerError::Cancelled),
            _ = async {
                if timeout_ms == 0 {
                    std::future::pending::<()>().await
                } else {
                    tokio::time::sleep(Duration::from_millis(timeout_ms)).await
                }
            } => Err(AgentRunnerError::Timeout),
            result = result_rx => match result {
                Ok(Ok(output)) => Ok(project_output(output)),
                // The runtime flattens AgentError into anyhow; downcast instead
                // of matching its display string so wording changes cannot turn
                // a cancellation into a generic failure.
                Ok(Err(error))
                    if matches!(
                        error.downcast_ref::<AgentError>(),
                        Some(AgentError::Cancelled)
                    ) =>
                {
                    Err(AgentRunnerError::Cancelled)
                }
                Ok(Err(error)) => Err(AgentRunnerError::Failed(error.to_string())),
                Err(_) => Err(AgentRunnerError::Failed(
                    "agent runner task ended unexpectedly".into(),
                )),
            },
        };
        // Detach the task: after a timeout/cancellation the runtime finalizes
        // the sub-run in the background; on success it already completed.
        drop(task);
        outcome
    }
}

/// Project the runtime result into the stable shape stored as the step output.
///
/// Drops the sub-run id and token counters (volatile, not workflow content)
/// and keeps the answer, the runtime's per-tool-call step records, and the
/// model/provider used.
fn project_output(output: Value) -> Value {
    let object = match output.as_object() {
        Some(object) => object,
        None => return output,
    };
    let mut projected = Map::new();
    projected.insert(
        "answer".into(),
        object.get("answer").cloned().unwrap_or(Value::Null),
    );
    projected.insert(
        "steps".into(),
        object.get("steps").cloned().unwrap_or(Value::Null),
    );
    projected.insert(
        "model".into(),
        object.get("model").cloned().unwrap_or(Value::Null),
    );
    projected.insert(
        "provider".into(),
        object.get("provider").cloned().unwrap_or(Value::Null),
    );
    Value::Object(projected)
}

/// Load an agent manifest plus its effective system prompt (inline or sibling
/// `system_prompt.md`), with a non-empty fallback so an agent without a prompt
/// still runs with a coherent identity.
fn load_agent_file(path: &Path) -> Result<(AgentManifest, String), AgentRunnerError> {
    let (manifest, prompt) = load_manifest_file(path).map_err(|error| {
        AgentRunnerError::Invalid(format!(
            "cannot load agent manifest {}: {error}",
            path.display()
        ))
    })?;
    let prompt = prompt.unwrap_or_else(|| {
        if manifest.description.trim().is_empty() {
            format!("You are {}.", manifest.name)
        } else {
            format!("You are {}. {}", manifest.name, manifest.description)
        }
    });
    Ok((manifest, prompt))
}

#[async_trait::async_trait]
impl AgentRunner for WorkflowAgentRunner {
    async fn run_agent(
        &self,
        request: AgentRunRequest,
    ) -> Result<AgentRunResult, AgentRunnerError> {
        let (manifest, system_prompt) = self.resolve(&request.agent)?;
        self.check_provider(&manifest)?;

        let output = self
            .run_sub_run(
                manifest,
                system_prompt,
                request.input,
                request.cancel,
                request.timeout_ms,
            )
            .await?;

        Ok(AgentRunResult {
            output,
            structured: None,
        })
    }
}
