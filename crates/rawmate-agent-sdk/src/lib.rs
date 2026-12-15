//! Agent SDK: the contracts third-party and first-party agents implement.
//!
//! Phase 1 agents are *prompt agents*: a manifest + system prompt executed by
//! the shared tool-loop runtime (`rawmate-runtime`). The `Agent`/`Tool` traits
//! exist for agents that need custom code (Rust) — the manifest format is the
//! language-neutral contract; Rust is the reference implementation.

use async_trait::async_trait;
use rawmate_agent_protocol::AgentManifest;
use rawmate_models::{ChatMessage, ModelProvider, ToolSpec};
use serde_json::Value;
use std::sync::Arc;

/// A tool an agent may call during a run. Tools are permission-scoped by name
/// through the manifest's `tools` list — the runtime only exposes declared ones.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema for the arguments object.
    fn parameters(&self) -> Value;
    /// Execute. `args` is the model-supplied JSON object.
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError>;
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("execution failed: {0}")]
    Failed(String),
    #[error("approval required for this action")]
    ApprovalRequired,
}

/// Everything a tool needs at execution time. Keeps tools free of globals.
pub struct ToolContext {
    /// The running agent's manifest id (for events/provenance).
    pub agent_id: String,
    pub agent_version: String,
    /// Local event sink — tools emit through this, never directly to network.
    pub events: Arc<dyn crate::EventSink>,
    /// Approval channel: tools listed in manifest.approvals must call
    /// `request_approval` and get an explicit grant before side effects.
    pub approvals: Arc<dyn crate::ApprovalGate>,
    /// Optional HTTP client for tools that need it (allowlisted by tool impl).
    pub http: reqwest::Client,
}

/// Sink for validated events produced during a run.
#[async_trait]
pub trait EventSink: Send + Sync {
    async fn emit(&self, event: rawmate_agent_protocol::EventEnvelope) -> Result<(), String>;
}

/// Human-in-the-loop gate. Phase 1 CLI implementation prompts on stdin;
/// tests use scripted approvals.
#[async_trait]
pub trait ApprovalGate: Send + Sync {
    /// Returns true when the human approves `action` (with context shown).
    async fn request(&self, action: &str, detail: &str) -> bool;
}

/// A first-party/custom agent. Prompt agents don't implement this — the
/// runtime synthesizes them from a manifest. Code agents do.
#[async_trait]
pub trait Agent: Send + Sync {
    fn manifest(&self) -> &AgentManifest;
    /// Run one task. `input` is the user/task payload (JSON).
    async fn run(&self, input: Value, ctx: &RunContext) -> Result<Value, AgentError>;
}

pub struct RunContext {
    pub model: Arc<dyn ModelProvider>,
    pub tools: Vec<Arc<dyn Tool>>,
    pub memory: Arc<rawmate_memory::Memory>,
    pub events: Arc<dyn EventSink>,
    pub approvals: Arc<dyn ApprovalGate>,
    /// Conversation history for multi-turn runs (system prompt comes from manifest).
    pub history: Vec<ChatMessage>,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("agent failed: {0}")]
    Failed(String),
    #[error("model error: {0}")]
    Model(#[from] rawmate_models::ModelError),
    #[error("cancelled")]
    Cancelled,
}

/// Convert a registered Tool into the model-facing ToolSpec list.
pub fn tool_specs(tools: &[Arc<dyn Tool>]) -> Vec<ToolSpec> {
    tools
        .iter()
        .map(|t| ToolSpec {
            name: t.name().to_string(),
            description: t.description().to_string(),
            parameters: t.parameters(),
        })
        .collect()
}
