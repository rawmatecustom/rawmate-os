//! SDK onboarding example (Phase 11): a custom code agent + closure tools.
//!
//! This mirrors what an external agent author would write against
//! `rawmate-agent-sdk` — no `rawmate-runtime` internals required.

use async_trait::async_trait;
use rawmate_agent_protocol::AgentManifest;
use rawmate_agent_sdk::{
    request_approval, Agent, AgentError, ApprovalGate, ApprovalRequest, BoxedToolFuture,
    CollectingSink, FnTool, RunContext, Tool, ToolContext, ToolError,
};
use rawmate_memory::Memory;
use rawmate_models::mock::Mock;
use serde_json::{json, Value};
use std::sync::Arc;

fn manifest() -> AgentManifest {
    AgentManifest::parse(
        r#"{
            "schema_version": "0.1.0",
            "id": "example/greeter",
            "name": "Greeter",
            "version": "0.1.0",
            "side": "shared",
            "tools": ["echo"],
            "events_emitted": []
        }"#,
    )
    .unwrap()
}

fn ctx() -> RunContext {
    RunContext {
        model: Arc::new(Mock::new("mock", "mock-1")),
        tools: vec![],
        memory: Arc::new(Memory::in_memory().unwrap()),
        events: Arc::new(CollectingSink::default()),
        approvals: Arc::new(rawmate_agent_sdk::AlwaysApprove),
        history: vec![],
    }
}

// ---------- a closure tool ----------

fn echo_tool() -> FnTool {
    FnTool::new(
        "echo",
        "Echo back the `text` argument.",
        json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        }),
        |args: Value, _ctx: ToolContext| -> BoxedToolFuture {
            Box::pin(async move {
                let text = args["text"]
                    .as_str()
                    .ok_or_else(|| ToolError::InvalidArgs("missing `text`".into()))?
                    .to_string();
                Ok(json!({ "echo": text }))
            })
        },
    )
}

// ---------- a custom code agent ----------

/// An agent that doesn't use the model at all: it looks up its `echo` tool
/// from `RunContext` and calls it directly. Real code agents would drive
/// `ctx.model` through their own loop instead.
struct Greeter {
    manifest: AgentManifest,
}

#[async_trait]
impl Agent for Greeter {
    fn manifest(&self) -> &AgentManifest {
        &self.manifest
    }

    async fn run(&self, input: Value, ctx: &RunContext) -> Result<Value, AgentError> {
        // Gated action: ask the human first (denied → hard stop).
        if input["gated"].as_bool().unwrap_or(false) {
            let approved = ApprovalRequest::new("demo_gated_action")
                .detail("this is a harmless onboarding demo")
                .check(ctx.approvals.as_ref())
                .await;
            if !approved {
                return Err(AgentError::Failed("approval denied".into()));
            }
        }

        let tool = ctx
            .tool("echo")
            .ok_or_else(|| AgentError::Failed("echo tool not registered".into()))?;
        let out = tool
            .execute(json!({ "text": "hello from sdk" }), &ctx_tool(ctx))
            .await
            .map_err(|e| AgentError::Failed(e.to_string()))?;
        Ok(json!({ "greeting": out["echo"], "model": ctx.model.model() }))
    }
}

/// Build a minimal `ToolContext` view for direct tool calls inside an agent.
/// (In real agents the runtime owns this; here we assemble one from `ctx`.)
fn ctx_tool(ctx: &RunContext) -> ToolContext {
    ToolContext {
        agent_id: manifest().id,
        agent_version: self::manifest().version,
        events: ctx.events.clone(),
        approvals: ctx.approvals.clone(),
        http: reqwest::Client::new(),
    }
}

#[tokio::test]
async fn fn_tool_executes_and_agent_uses_it() {
    let mut c = ctx();
    let tool: Arc<dyn Tool> = Arc::new(echo_tool());
    c.tools = vec![tool];

    let agent = Greeter {
        manifest: manifest(),
    };
    let out = agent.run(json!({}), &c).await.unwrap();
    assert_eq!(out["greeting"], "hello from sdk");
    assert_eq!(out["model"], "mock-1");
}

#[tokio::test]
async fn approval_gate_can_deny() {
    struct Deny;
    #[async_trait]
    impl ApprovalGate for Deny {
        async fn request(&self, _a: &str, _d: &str) -> bool {
            false
        }
    }

    let mut c = ctx();
    c.approvals = Arc::new(Deny);
    c.tools = vec![Arc::new(echo_tool())];

    let agent = Greeter {
        manifest: manifest(),
    };
    let err = agent.run(json!({ "gated": true }), &c).await.unwrap_err();
    assert!(err.to_string().contains("approval denied"));

    // And the free-function helper agrees.
    assert!(!request_approval(c.approvals.as_ref(), "x", "y").await);
}

#[tokio::test]
async fn collecting_sink_records_events() {
    let sink = CollectingSink::default();
    let envelope = rawmate_agent_protocol::EventEnvelope::new(
        "example/greeter",
        None,
        "demo",
        "company",
        "acme",
        json!({}),
        rawmate_agent_protocol::Provenance {
            source: "test".into(),
            method: rawmate_agent_protocol::ProvenanceMethod::UserInput,
            evidence_refs: vec![],
            confidence: None,
            inferred: false,
        },
        rawmate_agent_protocol::Visibility::Private,
    );
    rawmate_agent_sdk::EventSink::emit(&sink, envelope)
        .await
        .unwrap();
    assert_eq!(sink.len(), 1);
    assert_eq!(sink.events()[0].entity.id, "acme");
}
