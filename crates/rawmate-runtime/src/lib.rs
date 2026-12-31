//! Agent runtime: loads manifests, executes the model tool-loop, persists
//! runs, emits events, enforces approvals and timeouts.
//!
//! Phase 1 executes *prompt agents* (manifest + system prompt). Custom Rust
//! agents implement `rawmate_agent_sdk::Agent` and register through the same
//! `AgentRuntime::run_agent` path.

use anyhow::Result;
use async_trait::async_trait;
use rawmate_agent_protocol::{
    AgentManifest, EventEnvelope, Provenance, ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{
    tool_specs, Agent, AgentError, ApprovalGate, EventSink, RunContext, Tool, ToolContext,
};
use rawmate_memory::Memory;
use rawmate_models::{ChatMessage, ModelProvider};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};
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
        // keys must never land in events, runs, or logs). The redacted copy is
        // what gets pushed to `emitted` so downstream consumers never see the
        // original secrets either.
        let payload = rawmate_config::redact_secrets(
            &serde_json::to_string(&event.payload).map_err(|e| e.to_string())?,
        );
        let prov = rawmate_config::redact_secrets(
            &serde_json::to_string(&event.provenance).map_err(|e| e.to_string())?,
        );
        self.memory
            .insert_event(&event, &payload, &prov)
            .map_err(|e| e.to_string())?;
        let mut stored = event.clone();
        stored.payload = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
        stored.provenance = serde_json::from_str(&prov).map_err(|e| e.to_string())?;
        self.emitted.lock().await.push(stored);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_protocol::EventEnvelope;
    use rawmate_memory::Memory;
    use std::sync::Arc;

    const SECRET: &str = "sk-abc123def456ghi789";

    fn secret_event() -> EventEnvelope {
        let e = EventEnvelope::new(
            "agent-test",
            None,
            "company.discovered",
            "company",
            "redact.example",
            serde_json::json!({"api_key": SECRET, "note": "hello"}),
            Provenance {
                source: "test".into(),
                method: ProvenanceMethod::UserInput,
                evidence_refs: vec![SECRET.into()],
                confidence: None,
                inferred: false,
            },
            Visibility::Private,
        );
        e.validate().unwrap();
        e
    }

    #[tokio::test]
    async fn memory_event_sink_pushes_redacted_copy() {
        let memory = Arc::new(Memory::in_memory().unwrap());
        let sink = MemoryEventSink::new(memory.clone());
        let event = secret_event();

        sink.emit(event.clone()).await.unwrap();

        let emitted = sink.emitted.lock().await;
        assert_eq!(emitted.len(), 1);
        let payload = emitted[0].payload.to_string();
        assert!(
            !payload.contains(SECRET),
            "secret leaked into emitted: {payload}"
        );
        assert!(payload.contains("[REDACTED]"), "{payload}");
        assert!(payload.contains("hello"), "{payload}");
        let prov = serde_json::to_string(&emitted[0].provenance).unwrap();
        assert!(
            !prov.contains(SECRET),
            "secret leaked into provenance: {prov}"
        );
        assert!(prov.contains("[REDACTED]"), "{prov}");
        assert!(prov.contains("test"), "provenance lost: {prov}");
        assert_eq!(emitted[0].event_id, event.event_id);
        drop(emitted);

        // The DB row is redacted as well (memory inserts redacted copies).
        let stored = memory.unsynced_events(10).unwrap();
        assert_eq!(stored.len(), 1);
        assert!(!stored[0].payload.to_string().contains(SECRET));
        assert!(!stored[0].provenance.to_string().contains(SECRET));
    }

    #[test]
    fn approval_timeout_uses_env_and_falls_back() {
        std::env::remove_var("RAWMATE_APPROVAL_TIMEOUT_SECS");
        assert_eq!(super::approval_timeout(), Duration::from_secs(30));

        std::env::set_var("RAWMATE_APPROVAL_TIMEOUT_SECS", "7");
        assert_eq!(super::approval_timeout(), Duration::from_secs(7));

        std::env::set_var("RAWMATE_APPROVAL_TIMEOUT_SECS", "0");
        assert_eq!(super::approval_timeout(), Duration::from_secs(30));

        std::env::set_var("RAWMATE_APPROVAL_TIMEOUT_SECS", "nope");
        assert_eq!(super::approval_timeout(), Duration::from_secs(30));
        std::env::remove_var("RAWMATE_APPROVAL_TIMEOUT_SECS");
    }

    #[tokio::test]
    async fn deny_all_approvals_is_fail_closed() {
        let gate = super::DenyAllApprovals;
        let ok = gate
            .request("directory.snapshot.delete", "delete /tmp/x")
            .await;
        assert!(!ok);
    }
}

/// Default time a CLI approval waits for a line on stdin before denying.
const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 30;

/// One prompt/answer exchange with the dedicated stdin reader.
struct ApprovalRequest {
    action: String,
    detail: String,
    response: tokio::sync::oneshot::Sender<bool>,
}

type ApprovalSender = tokio::sync::mpsc::UnboundedSender<ApprovalRequest>;

/// Lazily started stdin reader. A single owner avoids concurrent readers
/// racing for the same line; timed-out requests are dropped through their
/// oneshot receiver instead of leaving a blocking task holding a global lock.
static STDIN_APPROVALS: std::sync::OnceLock<ApprovalSender> = std::sync::OnceLock::new();

fn stdin_approvals() -> ApprovalSender {
    STDIN_APPROVALS
        .get_or_init(|| {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ApprovalRequest>();
            let _ = std::thread::spawn(move || {
                while let Some(request) = rx.blocking_recv() {
                    eprintln!(
                        "\n[approval required] {}\n{}\nApprove? [y/N] ",
                        request.action, request.detail
                    );
                    let _ = std::io::stderr().flush();

                    let mut line = String::new();
                    let approved = match std::io::stdin().read_line(&mut line) {
                        Ok(0) => false, // EOF / no input
                        Ok(_) => matches!(line.trim().to_lowercase().as_str(), "y" | "yes"),
                        Err(_) => false,
                    };
                    let _ = request.response.send(approved);
                }
            });
            tx
        })
        .clone()
}

/// How long `CliApprovalGate` waits for input. `RAWMATE_APPROVAL_TIMEOUT_SECS`
/// lets tests and operators bound interactive waits without changing the CLI
/// surface; invalid/zero values fall back to the 30s default.
fn approval_timeout() -> Duration {
    std::env::var("RAWMATE_APPROVAL_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_APPROVAL_TIMEOUT_SECS))
}

/// CLI approval gate: prompts on stdin. Non-interactive contexts should inject
/// a scripted gate instead.
///
/// A slow or missing human decision is fail-closed: EOF, read errors,
/// timeouts, and any answer other than `y`/`yes` are treated as denial. The
/// engine wraps the request in its own cancellation check; this timeout bounds
/// stdin waits even when no engine token is available (e.g. `rawmate run`).
pub struct CliApprovalGate;

#[async_trait]
impl ApprovalGate for CliApprovalGate {
    async fn request(&self, action: &str, detail: &str) -> bool {
        let (response, reply) = tokio::sync::oneshot::channel();
        if stdin_approvals()
            .send(ApprovalRequest {
                action: action.to_string(),
                detail: detail.to_string(),
                response,
            })
            .is_err()
        {
            return false;
        }

        let limit = approval_timeout();
        match tokio::time::timeout(limit, reply).await {
            Ok(Ok(approved)) => approved,
            Ok(Err(_)) => false,
            Err(_) => {
                eprintln!("\n[approval timed out after {}s; denying]", limit.as_secs());
                false
            }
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

/// Cancellation handle for in-flight runs (runtime API; the CLI does not
/// expose it yet). Cheap to clone; `cancel()` is idempotent and wakes every
/// waiter. The run loop selects on `wait_cancelled()` between/within rounds.
#[derive(Clone)]
pub struct CancellationToken {
    tx: watch::Sender<bool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolves once the token is cancelled (or the sender is dropped).
    pub async fn wait_cancelled(&self) {
        let mut rx = self.tx.subscribe();
        loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

/// Runtime-enforced capability scopes from `manifest.permissions`.
///
/// Semantics (Phase 5): `permissions` lists capability scopes the agent may
/// exercise. The runtime enforces them for tools with known privileged side
/// effects — a tool whose name maps to scopes here is refused unless every
/// required scope is declared. An empty `permissions` list grants no scoped
/// capabilities (deny-by-default for mapped tools). Local built-ins
/// (directory reads, echo/uuid, emit_event's local queue, request_approval)
/// require no scope; `events_emitted` already gates what agents may emit.
/// Custom tools are trusted local code and declare no runtime-enforced
/// permission — review them before registering.
///
/// Data-provider tools are paid/provider-facing, so each maps to its own
/// scope: `data_catalog_search` → `data:read`, `data_call` → `data:call`,
/// `company_enrich`/`company_enrich_batch` → `data:enrich`, and the outbound
/// `send_email` tool → `outreach:send`. The tools additionally gate side
/// effects through the approval channel — permissions declare capability,
/// approvals gate each spend/send.
pub fn required_permissions(tool_name: &str) -> &'static [&'static str] {
    match tool_name {
        // Network egress to arbitrary (allowlisted) hosts.
        "http_get" => &["net:fetch"],
        // Data-provider tools (paid calls; approval-gated at runtime).
        "data_catalog_search" => &["data:read"],
        "data_call" => &["data:call"],
        "company_enrich" | "company_enrich_batch" => &["data:enrich"],
        // Outbound email via the configured SMTP relay.
        "send_email" => &["outreach:send"],
        // Inbound mailbox polling (read-only unless mark_seen is requested).
        "mail_check" => &["mailbox:read"],
        _ => &[],
    }
}

/// First missing permission for `tool_name`, if any.
fn missing_permission(manifest: &AgentManifest, tool_name: &str) -> Option<String> {
    required_permissions(tool_name)
        .iter()
        .find(|p| !manifest.permissions.iter().any(|decl| decl == *p))
        .map(|p| (*p).to_string())
}

/// Emits a runtime lifecycle event (`agent.run.*`) through the run's
/// *unwrapped* sink. These are runtime telemetry, not agent-emitted events,
/// so the manifest `events_emitted` allowlist does not apply. Sink failures
/// are logged, never fatal to the run.
async fn emit_run_event(
    events: &Arc<dyn EventSink>,
    event_type: &str,
    manifest: &AgentManifest,
    run_id: &str,
    started: Instant,
    error: Option<&str>,
) {
    let mut payload = json!({
        "run_id": run_id,
        "agent_id": manifest.id,
        "agent_version": manifest.version,
        "duration_ms": started.elapsed().as_millis() as u64,
    });
    if let Some(e) = error {
        payload["error"] = json!(e);
    }
    let env = EventEnvelope::new(
        manifest.id.clone(),
        Some(manifest.version.clone()),
        event_type,
        "run",
        run_id,
        payload,
        Provenance {
            source: "rawmate-runtime".into(),
            method: ProvenanceMethod::Other,
            evidence_refs: vec![],
            confidence: None,
            inferred: false,
        },
        Visibility::Private,
    );
    if let Err(e) = events.emit(env).await {
        warn!(event_type, error = %e, "run lifecycle event emit failed");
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
            None,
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
/// `cancel` aborts the loop at the next await point (between rounds or
/// mid-call); a cancelled run is persisted `failed` with error "cancelled"
/// (the runs schema has no cancelled status) and emits `agent.run.failed`.
pub async fn run_prompt_agent(
    manifest: &AgentManifest,
    system_prompt: &str,
    input: Value,
    ctx: &RunContext,
    run_timeout: Option<Duration>,
    cancel: Option<&CancellationToken>,
) -> Result<Value, AgentError> {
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
    let started = Instant::now();
    emit_run_event(
        &ctx.events,
        "agent.run.started",
        manifest,
        &run_id,
        started,
        None,
    )
    .await;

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
                } else if let Some(perm) = missing_permission(manifest, &call.name) {
                    json!({"tool": call.name, "ok": false, "error": format!("permission_denied:{perm}")})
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

    let timed = async {
        match run_timeout {
            Some(limit) => match tokio::time::timeout(limit, result).await {
                Ok(r) => r,
                Err(_) => Err(rawmate_agent_sdk::AgentError::Failed(format!(
                    "run timed out after {}s",
                    limit.as_secs()
                ))),
            },
            None => result.await,
        }
    };
    let result = match cancel {
        Some(token) => tokio::select! {
            _ = token.wait_cancelled() => Err(AgentError::Cancelled),
            r = timed => r,
        },
        None => timed.await,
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
            emit_run_event(
                &ctx.events,
                "agent.run.completed",
                manifest,
                &run_id,
                started,
                None,
            )
            .await;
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
            emit_run_event(
                &ctx.events,
                "agent.run.failed",
                manifest,
                &run_id,
                started,
                Some(&msg),
            )
            .await;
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

    /// Tools visible to an agent: manifest.tools ∩ registered tools, minus
    /// any tool whose required `permissions` scopes are not declared.
    /// Empty manifest.tools = all registered.
    pub fn tools_for(&self, manifest: &AgentManifest) -> Vec<Arc<dyn Tool>> {
        self.tools
            .values()
            .filter(|t| {
                (manifest.tools.is_empty() || manifest.tools.iter().any(|n| n == t.name()))
                    && missing_permission(manifest, t.name()).is_none()
            })
            .cloned()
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
        self.run_prompt_inner(manifest, system_prompt, input, history, None)
            .await
    }

    /// Like `run_prompt`, but the caller can cancel the in-flight run via
    /// `token`. A cancelled run is persisted `failed` ("cancelled") and emits
    /// `agent.run.failed`; already-executed tool side effects are not rolled
    /// back.
    pub async fn run_prompt_cancellable(
        &self,
        manifest: AgentManifest,
        system_prompt: String,
        input: Value,
        history: Vec<ChatMessage>,
        token: CancellationToken,
    ) -> Result<Value> {
        self.run_prompt_inner(manifest, system_prompt, input, history, Some(&token))
            .await
    }

    async fn run_prompt_inner(
        &self,
        manifest: AgentManifest,
        system_prompt: String,
        input: Value,
        history: Vec<ChatMessage>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value> {
        let model = self.model_for(&manifest).await?;
        let tools = self.tools_for(&manifest);
        let timeout_secs = self.config.runtime.run_timeout_secs;
        let ctx = RunContext {
            model,
            tools,
            memory: self.memory.clone(),
            events: self.events.clone(),
            approvals: self.approvals.clone(),
            history,
        };
        run_prompt_agent(
            &manifest,
            &system_prompt,
            input,
            &ctx,
            (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs)),
            cancel,
        )
        .await
        .map_err(anyhow::Error::from)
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
        // propagate instead of filtering. `StoredEvent::to_envelope` is the
        // shared reconstruction used by every sync destination.
        let envelopes: Vec<EventEnvelope> = pending
            .iter()
            .map(|e| e.to_envelope(installation_id))
            .collect::<Result<Vec<_>>>()?;
        match sync.push(&envelopes).await {
            Ok(report) => {
                // The server rejected at least one envelope and the wire
                // contract does not say which. Leave the whole batch queued:
                // re-sending is idempotent (the server dedupes on
                // installation_id + idempotency_key), while marking the batch
                // synced would silently drop the rejected events.
                if report.rejected > 0 {
                    return Err(anyhow::anyhow!(
                        "event sync rejected {} of {} events; all events remain queued",
                        report.rejected,
                        pending.len()
                    ));
                }
                if report.accepted.saturating_add(report.duplicates) != pending.len() {
                    // Counts that do not add up mean the server did not
                    // account for every envelope. Do not claim success.
                    return Err(anyhow::anyhow!(
                        "event sync returned inconsistent counts (accepted={}, duplicates={}, queued={})",
                        report.accepted,
                        report.duplicates,
                        pending.len()
                    ));
                }
                let ids: Vec<String> = pending.iter().map(|e| e.event_id.clone()).collect();
                self.memory.mark_events_synced(&ids)?;
                Ok(report.accepted.saturating_add(report.duplicates))
            }
            Err(e) => {
                warn!(error = %e, "event sync failed; events remain queued");
                // Surface the failure instead of reporting a successful no-op:
                // the CLI exits non-zero and the events stay queued.
                Err(anyhow::anyhow!("event sync failed: {e}"))
            }
        }
    }
}
