//! Agent SDK: the contracts third-party and first-party agents implement.
//!
//! Phase 1 agents are *prompt agents*: a manifest + system prompt executed by
//! the shared tool-loop runtime (`rawmate-runtime`). The `Agent`/`Tool` traits
//! exist for agents that need custom code (Rust) — the manifest format is the
//! language-neutral contract; Rust is the reference implementation.
//!
//! # SDK onboarding (Phase 11)
//!
//! Most agents never implement [`Agent`] directly — they ship a manifest +
//! system prompt and the runtime's tool loop drives the model. Implement
//! [`Agent`] only when you need bespoke orchestration (custom loops, non-LLM
//! logic, multi-step pipelines).
//!
//! Tools are usually plain structs implementing [`Tool`], or closures via
//! [`FnTool`]:
//!
//! ```rust,no_run
//! use rawmate_agent_sdk::{FnTool, ToolContext, ToolError};
//! use serde_json::{json, Value};
//!
//! // A closure is a Tool — no impl block required.
//! let echo = FnTool::new(
//!     "echo",
//!     "Echo back the `text` argument.",
//!     json!({
//!         "type": "object",
//!         "properties": { "text": { "type": "string" } },
//!         "required": ["text"]
//!     }),
//!     |args, _ctx| -> rawmate_agent_sdk::BoxedToolFuture {
//!         Box::pin(async move {
//!             let text = args["text"].as_str().unwrap_or("").to_string();
//!             Ok(json!({ "echo": text }))
//!         })
//!     },
//! );
//! # let _ = echo;
//! ```
//!
//! Side-effecting tools must go through [`ApprovalGate`] (see
//! [`ApprovalRequest`] / [`request_approval`]) before acting — the runtime
//! does not enforce this for you; manifests declare `approvals` and the gate
//! implementation decides.

use async_trait::async_trait;
use rawmate_agent_protocol::{AgentManifest, EventEnvelope};
use rawmate_models::{ChatMessage, ModelProvider, ToolSpec};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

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
///
/// Cheap to clone (every field is an `Arc`, `String`, or `reqwest::Client`),
/// which is what makes [`FnTool`] handlers ergonomic — they receive an owned
/// context instead of juggling lifetimes.
#[derive(Clone)]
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

impl RunContext {
    /// Look up a registered tool by name (matches [`Tool::name`]).
    pub fn tool(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name)
    }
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

// ---------- FnTool: closure-backed Tool ----------

/// Future returned by [`FnTool`] handlers. `'static` because the handler
/// receives an owned [`ToolContext`] — cloning it is cheap (all fields are
/// `Arc`/`String`/`Client`), so no lifetime plumbing is needed.
pub type BoxedToolFuture = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send>>;

/// A [`Tool`] implemented by a closure — no `impl Tool` boilerplate required.
///
/// The handler receives the model-supplied arguments (already parsed JSON) and
/// an owned [`ToolContext`]. Use [`ToolError::ApprovalRequired`] or route
/// through [`ApprovalGate`] for gated actions.
///
/// ```rust,no_run
/// use rawmate_agent_sdk::{FnTool, ToolContext, ToolError};
/// use serde_json::{json, Value};
///
/// let uptime = FnTool::new(
///     "uptime",
///     "Return how long the agent has been running (stub).",
///     json!({"type": "object", "properties": {}}),
///     |_args: Value, _ctx: ToolContext| -> rawmate_agent_sdk::BoxedToolFuture {
///         Box::pin(async move { Ok(json!({ "seconds": 0 })) })
///     },
/// );
/// # let _ = uptime;
/// ```
pub struct FnTool {
    name: String,
    description: String,
    parameters: Value,
    handler: Arc<dyn Fn(Value, ToolContext) -> BoxedToolFuture + Send + Sync>,
}

impl FnTool {
    /// Build a closure-backed tool.
    ///
    /// `parameters` is the JSON Schema for the arguments object (see
    /// [`Tool::parameters`]). The handler may be any `Fn`/`FnMut`-free closure
    /// — capture clones of whatever state it needs.
    pub fn new<F>(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        handler: F,
    ) -> Self
    where
        F: Fn(Value, ToolContext) -> BoxedToolFuture + Send + Sync + 'static,
    {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
            handler: Arc::new(handler),
        }
    }

    /// Convenience constructor for tools that take no arguments.
    pub fn no_args(
        name: impl Into<String>,
        description: impl Into<String>,
        handler: impl Fn(Value, ToolContext) -> BoxedToolFuture + Send + Sync + 'static,
    ) -> Self {
        Self::new(
            name,
            description,
            serde_json::json!({ "type": "object", "properties": {} }),
            handler,
        )
    }
}

#[async_trait]
impl Tool for FnTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        self.parameters.clone()
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        (self.handler)(args, ctx.clone()).await
    }
}

// ---------- Approval helpers ----------

/// Request human approval for `action` through `gate`, returning the decision.
///
/// Thin free function over [`ApprovalGate::request`] so call sites work
/// uniformly with `&dyn ApprovalGate`, `Arc<dyn ApprovalGate>`, or concrete
/// gates. `detail` should carry everything the human needs to decide.
///
/// ```rust,no_run
/// # use rawmate_agent_sdk::{request_approval, AlwaysDeny};
/// # async fn demo() {
/// let ok = request_approval(&AlwaysDeny, "send_email", "to: buyer@example.com").await;
/// assert!(!ok);
/// # }
/// ```
pub async fn request_approval(gate: &dyn ApprovalGate, action: &str, detail: &str) -> bool {
    gate.request(action, detail).await
}

/// Builder for [`ApprovalGate::request`] calls.
///
/// Collects the action name and an optional detail string, then issues the
/// request with [`ApprovalRequest::check`]. Reads better than positional
/// `request(action, detail)` calls when the detail is composed conditionally.
///
/// ```rust,no_run
/// # use rawmate_agent_sdk::{ApprovalRequest, AlwaysApprove};
/// # async fn demo() {
/// let approved = ApprovalRequest::new("spend_money")
///     .detail("amount: $42.00 vendor: Acme")
///     .check(&AlwaysApprove)
///     .await;
/// assert!(approved);
/// # }
/// ```
pub struct ApprovalRequest<'a> {
    action: &'a str,
    detail: Option<&'a str>,
}

impl<'a> ApprovalRequest<'a> {
    pub fn new(action: &'a str) -> Self {
        Self {
            action,
            detail: None,
        }
    }

    /// Human-readable context for the decision (amounts, recipients, terms…).
    pub fn detail(mut self, detail: &'a str) -> Self {
        self.detail = Some(detail);
        self
    }

    /// Issue the request; a missing detail is sent as an empty string.
    pub async fn check(self, gate: &dyn ApprovalGate) -> bool {
        gate.request(self.action, self.detail.unwrap_or("")).await
    }
}

/// Approval gate that approves everything — for tests, demos, and trusted
/// local agents. Never wire this to untrusted input in production.
pub struct AlwaysApprove;

#[async_trait]
impl ApprovalGate for AlwaysApprove {
    async fn request(&self, _action: &str, _detail: &str) -> bool {
        true
    }
}

/// Approval gate that denies everything — the safe default for `--yes` /
/// non-interactive runs.
pub struct AlwaysDeny;

#[async_trait]
impl ApprovalGate for AlwaysDeny {
    async fn request(&self, _action: &str, _detail: &str) -> bool {
        false
    }
}

// ---------- Test/example helpers ----------

/// In-memory [`EventSink`] that collects every emitted envelope.
///
/// Useful in unit tests and agent examples where you want to inspect what a
/// tool or agent emitted without standing up `rawmate-memory`.
#[derive(Default)]
pub struct CollectingSink {
    events: Mutex<Vec<EventEnvelope>>,
}

impl CollectingSink {
    /// Snapshot of all events emitted so far (cloned).
    pub fn events(&self) -> Vec<EventEnvelope> {
        self.events.lock().unwrap().clone()
    }

    pub fn len(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.lock().unwrap().is_empty()
    }
}

#[async_trait]
impl EventSink for CollectingSink {
    async fn emit(&self, event: EventEnvelope) -> Result<(), String> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}
