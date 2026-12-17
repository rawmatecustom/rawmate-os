//! End-to-end test: a scripted model provider drives the real tool loop,
//! tool registry, event sink, and SQLite persistence — no network, no keys.

use async_trait::async_trait;
use rawmate_agent_protocol::{
    AgentManifest, EventEnvelope, Provenance, ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{Tool, ToolContext, ToolError};
use rawmate_memory::Memory;
use rawmate_models::{
    Capabilities, ChatMessage, ChatResult, ChatRole, ModelError, ModelProvider, ModelResult,
    ToolCall, ToolSpec, Usage,
};
use rawmate_runtime::{AgentRuntime, DenyAllApprovals, MemoryEventSink};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

// ---------- Test doubles ----------

/// Deterministic model: pops scripted ChatResults in order.
struct Scripted {
    responses: Mutex<VecDeque<ChatResult>>,
}

impl Scripted {
    fn new(responses: Vec<ChatResult>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
        }
    }
}

fn scripted_result(content: &str, tool_calls: Vec<ToolCall>) -> ChatResult {
    ChatResult {
        content: content.into(),
        tool_calls,
        usage: Usage {
            prompt_tokens: 11,
            completion_tokens: 7,
        },
        model: "scripted-1".into(),
        provider: "fake".into(),
    }
}

#[async_trait]
impl ModelProvider for Scripted {
    fn name(&self) -> &str {
        "fake"
    }
    fn model(&self) -> &str {
        "scripted-1"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_calling: true,
            ..Default::default()
        }
    }
    async fn chat(
        &self,
        _messages: &[ChatMessage],
        _tools: &[ToolSpec],
    ) -> ModelResult<ChatResult> {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ModelError::Provider {
                provider: "fake".into(),
                message: "script exhausted".into(),
            })
    }
}

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "Returns its arguments unchanged."
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "additionalProperties": true})
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        Ok(json!({"echo": args}))
    }
}

/// Emits a private event through the real EventSink path (validate + persist).
struct EmitTool;

#[async_trait]
impl Tool for EmitTool {
    fn name(&self) -> &str {
        "emit_test"
    }
    fn description(&self) -> &str {
        "Emits a test event."
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"note": {"type": "string"}}, "required": ["note"]})
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let note = args["note"].as_str().unwrap_or("").to_string();
        let event = EventEnvelope::new(
            ctx.agent_id.clone(),
            Some(ctx.agent_version.clone()),
            "test.emitted",
            "test",
            "e2e",
            json!({"note": note}),
            Provenance {
                source: format!("{}/{}", ctx.agent_id, ctx.agent_version),
                method: ProvenanceMethod::ApiCall,
                evidence_refs: vec![],
                confidence: None,
                inferred: false,
            },
            Visibility::Private,
        );
        ctx.events.emit(event).await.map_err(ToolError::Failed)?;
        Ok(json!({"emitted": true}))
    }
}

// ---------- Helpers ----------

fn manifest(tools: &[&str]) -> AgentManifest {
    manifest_full(tools, &[])
}

fn manifest_full(tools: &[&str], events_emitted: &[&str]) -> AgentManifest {
    let tools_json = tools
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(",");
    let events_json = events_emitted
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(",");
    AgentManifest::parse(&format!(
        r#"{{
            "schema_version": "0.1.0",
            "id": "test/e2e-agent",
            "name": "E2E Test Agent",
            "version": "0.1.0",
            "side": "buyer",
            "system_prompt": "You are a test agent.",
            "model": {{"provider": "fake"}},
            "tools": [{tools_json}],
            "events_emitted": [{events_json}]
        }}"#
    ))
    .unwrap()
}

// ---------- Tests ----------

#[tokio::test]
async fn full_loop_tools_events_and_persistence() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let model = Arc::new(Scripted::new(vec![
        scripted_result(
            "",
            vec![
                ToolCall {
                    id: "c1".into(),
                    name: "echo".into(),
                    arguments: r#"{"msg":"hi"}"#.into(),
                },
                ToolCall {
                    id: "c2".into(),
                    name: "emit_test".into(),
                    arguments: r#"{"note":"e2e"}"#.into(),
                },
            ],
        ),
        scripted_result("done", vec![]),
    ]));

    let events: Arc<dyn rawmate_agent_sdk::EventSink> =
        Arc::new(MemoryEventSink::new(memory.clone()));
    let runtime = AgentRuntime::new(
        memory.clone(),
        rawmate_config::Config::default(),
        vec![Arc::new(EchoTool), Arc::new(EmitTool)],
        events,
        Arc::new(DenyAllApprovals),
    );
    runtime
        .models
        .lock()
        .await
        .insert("fake".into(), model.clone());

    let out = runtime
        .run_prompt(
            manifest(&["echo", "emit_test"]),
            "You are a test agent.".into(),
            json!({"message": "run the tools"}),
            vec![],
        )
        .await
        .unwrap();

    assert_eq!(out["answer"], "done");
    assert_eq!(out["steps"].as_array().unwrap().len(), 2);
    assert_eq!(out["tokens_in"], 22);
    assert_eq!(out["tokens_out"], 14);

    // Run persisted as completed.
    let run_id = out["run_id"].as_str().unwrap().to_string();
    let run = memory.get_run(&run_id).unwrap().unwrap();
    assert_eq!(run.status, "completed");
    assert_eq!(run.tokens_in, Some(22));

    // Event emitted through the sink landed in the local queue, alongside the
    // runtime lifecycle events (started/completed), which bypass the manifest
    // allowlist by design.
    let events = memory.unsynced_events(10).unwrap();
    assert_eq!(events.len(), 3);
    let emitted: Vec<_> = events
        .iter()
        .filter(|e| e.event_type == "test.emitted")
        .collect();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].visibility, "private");
    assert!(events.iter().any(|e| e.event_type == "agent.run.started"));
    assert!(events.iter().any(|e| e.event_type == "agent.run.completed"));
}

#[tokio::test]
async fn undeclared_tool_is_refused() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let model = Arc::new(Scripted::new(vec![
        scripted_result(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "emit_test".into(),
                arguments: r#"{"note":"nope"}"#.into(),
            }],
        ),
        scripted_result("cannot do that", vec![]),
    ]));

    let events: Arc<dyn rawmate_agent_sdk::EventSink> =
        Arc::new(MemoryEventSink::new(memory.clone()));
    let runtime = AgentRuntime::new(
        memory.clone(),
        rawmate_config::Config::default(),
        vec![Arc::new(EchoTool), Arc::new(EmitTool)],
        events,
        Arc::new(DenyAllApprovals),
    );
    runtime
        .models
        .lock()
        .await
        .insert("fake".into(), model.clone());

    let out = runtime
        .run_prompt(
            manifest(&["echo"]), // emit_test NOT declared
            "You are a test agent.".into(),
            json!({"message": "emit something"}),
            vec![],
        )
        .await
        .unwrap();

    let steps = out["steps"].as_array().unwrap();
    assert_eq!(steps[0]["ok"], false);
    assert_eq!(steps[0]["error"], "tool_not_declared");
    // The refused tool produced no event; runtime lifecycle events are allowed.
    let events = memory.unsynced_events(10).unwrap();
    let non_lifecycle: Vec<_> = events
        .iter()
        .filter(|e| {
            !matches!(
                e.event_type.as_str(),
                "agent.run.started" | "agent.run.completed" | "agent.run.failed"
            )
        })
        .collect();
    assert!(
        non_lifecycle.is_empty(),
        "unexpected agent events: {:?}",
        non_lifecycle
            .iter()
            .map(|e| e.event_type.as_str())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn history_is_passed_to_model() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    // Provider that records what it saw.
    struct Spy {
        seen: Mutex<Vec<ChatMessage>>,
    }
    #[async_trait]
    impl ModelProvider for Spy {
        fn name(&self) -> &str {
            "fake"
        }
        fn model(&self) -> &str {
            "spy-1"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn chat(
            &self,
            messages: &[ChatMessage],
            _tools: &[ToolSpec],
        ) -> ModelResult<ChatResult> {
            *self.seen.lock().unwrap() = messages.to_vec();
            Ok(scripted_result("ok", vec![]))
        }
    }
    let spy = Arc::new(Spy {
        seen: Mutex::new(vec![]),
    });

    let events: Arc<dyn rawmate_agent_sdk::EventSink> =
        Arc::new(MemoryEventSink::new(memory.clone()));
    let runtime = AgentRuntime::new(
        memory,
        rawmate_config::Config::default(),
        vec![],
        events,
        Arc::new(DenyAllApprovals),
    );
    runtime
        .models
        .lock()
        .await
        .insert("fake".into(), spy.clone());

    let history = vec![ChatMessage::user("earlier question")];
    runtime
        .run_prompt(
            manifest(&[]),
            "sys".into(),
            json!({"message": "now this"}),
            history,
        )
        .await
        .unwrap();

    let seen = spy.seen.lock().unwrap();
    assert_eq!(seen[0].role, ChatRole::System);
    assert!(seen.iter().any(|m| m.content == "earlier question"));
    assert!(seen.iter().any(|m| m.content == "now this"));
}

#[tokio::test]
async fn events_emitted_allowlist_is_enforced() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let model = Arc::new(Scripted::new(vec![
        scripted_result(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "emit_test".into(),
                arguments: r#"{"note":"blocked"}"#.into(),
            }],
        ),
        scripted_result("could not emit", vec![]),
    ]));

    let events: Arc<dyn rawmate_agent_sdk::EventSink> =
        Arc::new(MemoryEventSink::new(memory.clone()));
    let runtime = AgentRuntime::new(
        memory.clone(),
        rawmate_config::Config::default(),
        vec![Arc::new(EmitTool)],
        events,
        Arc::new(DenyAllApprovals),
    );
    runtime
        .models
        .lock()
        .await
        .insert("fake".into(), model.clone());

    // Manifest declares only "allowed.type"; EmitTool emits "test.emitted".
    let out = runtime
        .run_prompt(
            manifest_full(&["emit_test"], &["allowed.type"]),
            "sys".into(),
            json!({"message": "emit"}),
            vec![],
        )
        .await
        .unwrap();

    let steps = out["steps"].as_array().unwrap();
    assert_eq!(steps[0]["ok"], false);
    assert!(steps[0]["error"]
        .as_str()
        .unwrap()
        .contains("events_emitted"));
    // The disallowed tool event never lands; lifecycle events are allowed.
    let events = memory.unsynced_events(10).unwrap();
    let non_lifecycle: Vec<_> = events
        .iter()
        .filter(|e| {
            !matches!(
                e.event_type.as_str(),
                "agent.run.started" | "agent.run.completed" | "agent.run.failed"
            )
        })
        .collect();
    assert!(
        non_lifecycle.is_empty(),
        "unexpected agent events: {:?}",
        non_lifecycle
            .iter()
            .map(|e| e.event_type.as_str())
            .collect::<Vec<_>>()
    );
    assert!(events.iter().all(|e| e.event_type != "test.emitted"));
}

#[tokio::test]
async fn events_emitted_declared_type_lands() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let model = Arc::new(Scripted::new(vec![
        scripted_result(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "emit_test".into(),
                arguments: r#"{"note":"ok"}"#.into(),
            }],
        ),
        scripted_result("emitted", vec![]),
    ]));

    let events: Arc<dyn rawmate_agent_sdk::EventSink> =
        Arc::new(MemoryEventSink::new(memory.clone()));
    let runtime = AgentRuntime::new(
        memory.clone(),
        rawmate_config::Config::default(),
        vec![Arc::new(EmitTool)],
        events,
        Arc::new(DenyAllApprovals),
    );
    runtime
        .models
        .lock()
        .await
        .insert("fake".into(), model.clone());

    runtime
        .run_prompt(
            manifest_full(&["emit_test"], &["test.emitted"]),
            "sys".into(),
            json!({"message": "emit"}),
            vec![],
        )
        .await
        .unwrap();

    let events = memory.unsynced_events(10).unwrap();
    assert_eq!(events.len(), 3);
    assert!(events.iter().any(|e| e.event_type == "test.emitted"));
    assert!(events.iter().any(|e| e.event_type == "agent.run.started"));
    assert!(events.iter().any(|e| e.event_type == "agent.run.completed"));
}

#[tokio::test]
async fn run_timeout_marks_run_failed() {
    struct Sleepy;
    #[async_trait]
    impl ModelProvider for Sleepy {
        fn name(&self) -> &str {
            "fake"
        }
        fn model(&self) -> &str {
            "sleepy-1"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn chat(
            &self,
            _messages: &[ChatMessage],
            _tools: &[ToolSpec],
        ) -> ModelResult<ChatResult> {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            Ok(scripted_result("too late", vec![]))
        }
    }

    let memory = Arc::new(Memory::in_memory().unwrap());
    let sleepy = Arc::new(Sleepy);
    let events: Arc<dyn rawmate_agent_sdk::EventSink> =
        Arc::new(MemoryEventSink::new(memory.clone()));
    let mut cfg = rawmate_config::Config::default();
    cfg.runtime.run_timeout_secs = 1;
    let runtime = AgentRuntime::new(
        memory.clone(),
        cfg,
        vec![],
        events,
        Arc::new(DenyAllApprovals),
    );
    runtime
        .models
        .lock()
        .await
        .insert("fake".into(), sleepy.clone());

    let result = runtime
        .run_prompt(
            manifest(&[]),
            "sys".into(),
            json!({"message": "hang"}),
            vec![],
        )
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("timed out"));

    let runs = memory.list_runs(5).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "failed");
    assert!(runs[0].error.as_deref().unwrap().contains("timed out"));
}
