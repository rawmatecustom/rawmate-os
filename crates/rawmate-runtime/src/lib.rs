//! Agent runtime: loads manifests, executes the model tool-loop, persists
//! runs, emits events, enforces approvals and timeouts.
//!
//! Phase 1 executes *prompt agents* (manifest + system prompt). Custom Rust
//! agents implement `rawmate_agent_sdk::Agent` and register through the same
//! `AgentRuntime::run_agent` path.

use anyhow::Result;
use async_trait::async_trait;
use rawmate_agent_protocol::{AgentManifest, EventEnvelope};
use rawmate_agent_sdk::{
    tool_specs, Agent, ApprovalGate, EventSink, RunContext, Tool, ToolContext,
};
use rawmate_memory::Memory;
use rawmate_models::{ChatMessage, ModelProvider};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// Loads and validates agent manifests under `dir` (recursive; .json files).
pub fn load_manifest_dir(dir: &Path) -> Result<Vec<(AgentManifest, PathBuf)>> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().map(|e| e == "json").unwrap_or(false) {
                let text = std::fs::read_to_string(&path)?;
                match AgentManifest::parse(&text) {
                    Ok(manifest) => out.push((manifest, path)),
                    // Non-manifest JSON (package.json etc.) is skipped, but a
                    // file that looks like a manifest and fails is surfaced.
                    Err(e) if text.contains("\"schema_version\"") => {
                        return Err(anyhow::anyhow!("{}: {e}", path.display()));
                    }
                    Err(_) => {}
                }
            }
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(out)
}

/// Loads one manifest file plus optional sibling `system_prompt.md`.
pub fn load_manifest_file(path: &Path) -> Result<(AgentManifest, Option<String>)> {
    let text = std::fs::read_to_string(path)?;
    let manifest = AgentManifest::parse(&text)?;
    let prompt = if let Some(file) = &manifest.system_prompt_file {
        let p = path.parent().unwrap_or(Path::new(".")).join(file);
        Some(
            std::fs::read_to_string(&p)
                .map_err(|e| anyhow::anyhow!("cannot read prompt file {}: {e}", p.display()))?,
        )
    } else {
        manifest.system_prompt.clone()
    };
    Ok((manifest, prompt))
}

/// Event sink that validates then persists to local memory.
pub struct MemoryEventSink {
    memory: Arc<Memory>,
    pub emitted: Mutex<Vec<EventEnvelope>>,
}

impl MemoryEventSink {
    pub fn new(memory: Arc<Memory>) -> Self {
        Self {
            memory,
            emitted: Mutex::new(vec![]),
        }
    }
}

#[async_trait]
impl EventSink for MemoryEventSink {
    async fn emit(&self, event: EventEnvelope) -> Result<(), String> {
        event.validate().map_err(|e| e.to_string())?;
        // Redact secret-shaped strings before anything is persisted (spec:
        // keys must never land in events, runs, or logs).
        let payload = rawmate_config::redact_secrets(
            &serde_json::to_string(&event.payload).map_err(|e| e.to_string())?,
        );
        let prov = rawmate_config::redact_secrets(
            &serde_json::to_string(&event.provenance).map_err(|e| e.to_string())?,
        );
        self.memory
            .insert_event(&event, &payload, &prov)
            .map_err(|e| e.to_string())?;
        self.emitted.lock().await.push(event);
        Ok(())
    }
}

/// CLI approval gate: prompts on stdin. Non-interactive contexts should inject
/// a scripted gate instead.
pub struct CliApprovalGate;

#[async_trait]
impl ApprovalGate for CliApprovalGate {
    async fn request(&self, action: &str, detail: &str) -> bool {
        eprintln!("\n[approval required] {action}\n{detail}\nApprove? [y/N] ");
        use std::io::Write;
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(_) => matches!(line.trim().to_lowercase().as_str(), "y" | "yes"),
            Err(_) => false,
        }
    }
}

/// Deny-all gate for non-interactive runs.
pub struct DenyAllApprovals;

#[async_trait]
impl ApprovalGate for DenyAllApprovals {
    async fn request(&self, _action: &str, _detail: &str) -> bool {
        false
    }
}

/// Per-run event sink that enforces the manifest's `events_emitted`
/// allowlist. An empty list means unrestricted (same convention as
/// `tools`). Rejected emits surface to the calling tool as an error.
pub struct ManifestEventSink {
    inner: Arc<dyn EventSink>,
    allowed: Vec<String>,
}

#[async_trait]
impl EventSink for ManifestEventSink {
    async fn emit(&self, event: EventEnvelope) -> Result<(), String> {
        if !self.allowed.is_empty() && !self.allowed.iter().any(|t| t == &event.event_type) {
            return Err(format!(
                "event_type '{}' not declared in manifest events_emitted",
                event.event_type
            ));
        }
        self.inner.emit(event).await
    }
}

/// A prompt-agent: manifest + system prompt run through the shared tool loop.
pub struct PromptAgent {
    pub manifest: AgentManifest,
    pub system_prompt: String,
    /// Whole-run timeout; None = unbounded.
    pub run_timeout: Option<Duration>,
}

#[async_trait]
impl Agent for PromptAgent {
    fn manifest(&self) -> &AgentManifest {
        &self.manifest
    }

    async fn run(
        &self,
        input: Value,
        ctx: &RunContext,
    ) -> Result<Value, rawmate_agent_sdk::AgentError> {
        run_prompt_agent(
            &self.manifest,
            &self.system_prompt,
            input,
            ctx,
            self.run_timeout,
        )
        .await
    }
}

pub struct RunOutput {
    pub run_id: String,
    pub answer: String,
    pub steps: Vec<Value>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub model: String,
    pub provider: String,
}

/// The core tool loop shared by prompt agents. Max rounds, forced synthesis,
/// per-tool error capture — mirrors the hosted runner's semantics.
/// `run_timeout` bounds the whole loop; on elapse the run is marked failed.
pub async fn run_prompt_agent(
    manifest: &AgentManifest,
    system_prompt: &str,
    input: Value,
    ctx: &RunContext,
    run_timeout: Option<Duration>,
) -> Result<Value, rawmate_agent_sdk::AgentError> {
    // Capability honesty (spec Part 7): never silently degrade tool-calling
    // to plain text — refuse before creating a run record.
    let specs = tool_specs(&ctx.tools);
    if !specs.is_empty() && !ctx.model.capabilities().tool_calling {
        return Err(rawmate_models::ModelError::UnsupportedCapability {
            capability: "tool_calling",
        }
        .into());
    }

    let run_id = ctx
        .memory
        .create_run(&manifest.id, Some(&manifest.version), "chat", &input)
        .map_err(|e| rawmate_agent_sdk::AgentError::Failed(format!("run persist: {e}")))?;
    ctx.memory
        .start_run(&run_id)
        .map_err(|e| rawmate_agent_sdk::AgentError::Failed(format!("run start: {e}")))?;

    let user_text = input
        .get("message")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| input.to_string());

    let mut messages = vec![ChatMessage::system(system_prompt)];
    messages.extend(ctx.history.iter().cloned());
    messages.push(ChatMessage::user(user_text));

    // Enforce the manifest's events_emitted allowlist for this run.
    let events: Arc<dyn EventSink> = if manifest.events_emitted.is_empty() {
        ctx.events.clone()
    } else {
        Arc::new(ManifestEventSink {
            inner: ctx.events.clone(),
            allowed: manifest.events_emitted.clone(),
        })
    };

    let max_rounds = 6usize;
    let mut steps: Vec<Value> = Vec::new();
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    let mut answer = String::new();
    let mut produced = false;

    let result = async {
        for _round in 0..max_rounds {
            let resp = ctx.model.chat(&messages, &specs).await?;
            tokens_in += resp.usage.prompt_tokens;
            tokens_out += resp.usage.completion_tokens;

            if resp.tool_calls.is_empty() {
                answer = resp.content;
                produced = true;
                break;
            }

            // Record the assistant turn (content + tool calls).
            messages.push(ChatMessage {
                role: rawmate_models::ChatRole::Assistant,
                content: resp.content.clone(),
                tool_call_id: None,
                tool_calls: Some(resp.tool_calls.clone()),
                name: None,
            });

            for call in &resp.tool_calls {
                // Only tools declared in the manifest may run.
                let allowed =
                    manifest.tools.iter().any(|t| t == &call.name) || manifest.tools.is_empty(); // empty = all registered tools
                let step = if !allowed {
                    json!({"tool": call.name, "ok": false, "error": "tool_not_declared"})
                } else {
                    let tool = ctx.tools.iter().find(|t| t.name() == call.name);
                    match tool {
                        None => json!({"tool": call.name, "ok": false, "error": "unknown_tool"}),
                        Some(t) => {
                            let args: Value =
                                serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                            // Build a per-call tool context.
                            let tctx = ToolContext {
                                agent_id: manifest.id.clone(),
                                agent_version: manifest.version.clone(),
                                events: events.clone(),
                                approvals: ctx.approvals.clone(),
                                http: reqwest_client(),
                            };
                            match t.execute(args, &tctx).await {
                                Ok(v) => {
                                    messages.push(ChatMessage::tool_result(
                                        call.id.clone(),
                                        v.to_string(),
                                    ));
                                    json!({"tool": call.name, "ok": true})
                                }
                                Err(e) => {
                                    messages.push(ChatMessage::tool_result(
                                        call.id.clone(),
                                        json!({"error": e.to_string()}).to_string(),
                                    ));
                                    json!({"tool": call.name, "ok": false, "error": e.to_string()})
                                }
                            }
                        }
                    }
                };
                steps.push(step);
            }
        }

        if !produced {
            // Tool budget exhausted: final synthesis pass without tools.
            let final_resp = ctx.model.chat(&messages, &[]).await?;
            tokens_in += final_resp.usage.prompt_tokens;
            tokens_out += final_resp.usage.completion_tokens;
            answer = final_resp.content;
        }
        if answer.trim().is_empty() {
            answer = "I could not produce an answer for that request.".into();
        }
        Ok::<(), rawmate_agent_sdk::AgentError>(())
    };

    let result = match run_timeout {
        Some(limit) => match tokio::time::timeout(limit, result).await {
            Ok(r) => r,
            Err(_) => Err(rawmate_agent_sdk::AgentError::Failed(format!(
                "run timed out after {}s",
                limit.as_secs()
            ))),
        },
        None => result.await,
    };

    match result {
        Ok(()) => {
            let output = json!({ "answer": answer, "steps": steps.len() });
            let _ = ctx.memory.finish_run(
                &run_id,
                "completed",
                Some(&output),
                None,
                &json!(steps),
                Some(tokens_in),
                Some(tokens_out),
                Some(ctx.model.model()),
                Some(ctx.model.name()),
            );
            Ok(json!({
                "run_id": run_id,
                "answer": answer,
                "steps": steps,
                "tokens_in": tokens_in,
                "tokens_out": tokens_out,
                "model": ctx.model.model(),
                "provider": ctx.model.name(),
            }))
        }
        Err(e) => {
            let msg = e.to_string();
            let _ = ctx.memory.finish_run(
                &run_id,
                "failed",
                None,
                Some(&msg),
                &json!(steps),
                Some(tokens_in),
                Some(tokens_out),
                Some(ctx.model.model()),
                Some(ctx.model.name()),
            );
            Err(e)
        }
    }
}

fn reqwest_client() -> reqwest::Client {
    reqwest::Client::new()
}

/// The runtime: owns memory, model providers, tool registry, and run dispatch.
pub struct AgentRuntime {
    pub memory: Arc<Memory>,
    pub config: rawmate_config::Config,
    pub tools: HashMap<String, Arc<dyn Tool>>,
    pub models: Mutex<HashMap<String, Arc<dyn ModelProvider>>>,
    pub events: Arc<dyn EventSink>,
    pub approvals: Arc<dyn ApprovalGate>,
}

impl AgentRuntime {
    pub fn new(
        memory: Arc<Memory>,
        config: rawmate_config::Config,
        tools: Vec<Arc<dyn Tool>>,
        events: Arc<dyn EventSink>,
        approvals: Arc<dyn ApprovalGate>,
    ) -> Self {
        Self {
            memory,
            config,
            tools: tools
                .into_iter()
                .map(|t| (t.name().to_string(), t))
                .collect(),
            models: Mutex::new(HashMap::new()),
            events,
            approvals,
        }
    }

    /// Resolve (or lazily build + cache) the model provider for an agent.
    pub async fn model_for(&self, manifest: &AgentManifest) -> Result<Arc<dyn ModelProvider>> {
        let provider_name = manifest
            .model
            .as_ref()
            .map(|m| m.provider.clone())
            .unwrap_or_else(|| self.config.model.default_provider.clone());
        let model_override = manifest.model.as_ref().and_then(|m| m.model.clone());
        let cache_key = match &model_override {
            Some(m) => format!("{provider_name}:{m}"),
            None => provider_name.clone(),
        };

        let mut models = self.models.lock().await;
        if let Some(m) = models.get(&cache_key) {
            return Ok(m.clone());
        }
        let mut pcfg = rawmate_models::ProviderConfig::from_rawmate(&provider_name, &self.config)
            .ok_or_else(|| anyhow::anyhow!(
                "provider '{provider_name}' not configured — add [providers.{provider_name}] to rawmate.toml"
            ))?;
        if let Some(m) = model_override {
            pcfg.model = m;
        }
        let provider = rawmate_models::build_provider(pcfg)?;
        let arc: Arc<dyn ModelProvider> = Arc::from(provider);
        models.insert(cache_key, arc.clone());
        info!(provider = %provider_name, model = %arc.model(), "model provider ready");
        Ok(arc)
    }

    /// Tools visible to an agent: manifest.tools ∩ registered tools.
    /// Empty manifest.tools = all registered.
    pub fn tools_for(&self, manifest: &AgentManifest) -> Vec<Arc<dyn Tool>> {
        if manifest.tools.is_empty() {
            return self.tools.values().cloned().collect();
        }
        manifest
            .tools
            .iter()
            .filter_map(|name| self.tools.get(name).cloned())
            .collect()
    }

    /// Run a prompt agent end-to-end.
    pub async fn run_prompt(
        &self,
        manifest: AgentManifest,
        system_prompt: String,
        input: Value,
        history: Vec<ChatMessage>,
    ) -> Result<Value> {
        let model = self.model_for(&manifest).await?;
        let tools = self.tools_for(&manifest);
        let timeout_secs = self.config.runtime.run_timeout_secs;
        let agent = PromptAgent {
            manifest: manifest.clone(),
            system_prompt,
            run_timeout: (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs)),
        };
        let ctx = RunContext {
            model,
            tools,
            memory: self.memory.clone(),
            events: self.events.clone(),
            approvals: self.approvals.clone(),
            history,
        };
        let out = agent.run(input, &ctx).await?;
        Ok(out)
    }

    /// Sync pending events through the configured EventSync (no-op offline).
    pub async fn sync_events(
        &self,
        sync: &Arc<dyn rawmate_events::EventSync>,
        installation_id: Option<&str>,
    ) -> Result<usize> {
        let pending = self.memory.unsynced_events(200)?;
        if pending.is_empty() || !sync.is_online() {
            return Ok(0);
        }
        // Reconstruct envelopes from stored rows for the wire format.
        // Missing optional fields would silently drop events, so collect and
        // propagate instead of filtering.
        let envelopes: Vec<EventEnvelope> = pending
            .iter()
            .map(|e| {
                serde_json::from_value::<EventEnvelope>(serde_json::json!({
                    "schema_version": rawmate_agent_protocol::EVENT_SCHEMA_VERSION,
                    "event_id": e.event_id,
                    "idempotency_key": e.idempotency_key,
                    "agent_id": e.agent_id,
                    "agent_version": e.agent_version,
                    "event_type": e.event_type,
                    "entity": {"type": e.entity_type, "id": e.entity_id},
                    "occurred_at": e.created_at,
                    "observed_at": e.created_at,
                    "payload": e.payload,
                    "provenance": e.provenance,
                    "visibility": e.visibility,
                    "license_scope": e.license_scope,
                    "installation_id": installation_id,
                }))
                .map_err(|err| anyhow::anyhow!("reconstruct event {}: {err}", e.event_id))
            })
            .collect::<Result<Vec<_>>>()?;
        match sync.push(&envelopes).await {
            Ok(report) => {
                let ids: Vec<String> = pending.iter().map(|e| e.event_id.clone()).collect();
                self.memory.mark_events_synced(&ids)?;
                Ok(report.accepted + report.duplicates)
            }
            Err(e) => {
                warn!(error = %e, "event sync failed; events remain queued");
                Ok(0)
            }
        }
    }
}
