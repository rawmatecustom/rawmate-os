//! Integration tests for the v1 workflow engine.
//!
//! These exercise the public API a CLI would call: build an engine with tools
//! and (optionally) an agent runner, run a manifest, inspect the outcome and
//! the persisted store, pause at a handoff, and resume after reloading the
//! store from disk.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rawmate_agent_sdk::{ApprovalGate, Tool, ToolContext, ToolError};
use rawmate_workflow::manifest::WorkflowManifest;
use rawmate_workflow::store::{JsonFileStore, MemoryStore, RunStatus, RunStore, StepStatus};
use rawmate_workflow::{
    AgentRunRequest, AgentRunResult, AgentRunner, AgentRunnerError, EngineConfig, ToolInvoker,
    WorkflowEngine, WorkflowManifestJson,
};
use serde_json::{json, Value};

// ---------------------------------------------------------------- test doubles

struct FnTool {
    name: &'static str,
    f: Arc<dyn Fn(Value) -> Result<Value, ToolError> + Send + Sync>,
}

#[async_trait]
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

/// A tool that executes a fixed script of outcomes, one per call.
enum Scripted {
    Ok(Value),
    Fail(String),
    Invalid(String),
}

struct ScriptedTool {
    name: &'static str,
    script: Arc<Mutex<Vec<Scripted>>>,
    calls: Arc<AtomicUsize>,
    sleep_ms: u64,
}

impl ScriptedTool {
    fn new(name: &'static str, script: Vec<Scripted>) -> Arc<ScriptedTool> {
        Arc::new(ScriptedTool {
            name,
            script: Arc::new(Mutex::new(script)),
            calls: Arc::new(AtomicUsize::new(0)),
            sleep_ms: 0,
        })
    }

    fn with_sleep(name: &'static str, sleep_ms: u64, script: Vec<Scripted>) -> Arc<ScriptedTool> {
        Arc::new(ScriptedTool {
            name,
            script: Arc::new(Mutex::new(script)),
            calls: Arc::new(AtomicUsize::new(0)),
            sleep_ms,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for ScriptedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "scripted test tool"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.sleep_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(self.sleep_ms)).await;
        }
        let next = {
            let mut script = self.script.lock().expect("script poisoned");
            if script.is_empty() {
                Scripted::Fail("no scripted outcome left".into())
            } else {
                script.remove(0)
            }
        };
        match next {
            Scripted::Ok(value) => Ok(value),
            Scripted::Fail(message) => Err(ToolError::Failed(message)),
            Scripted::Invalid(message) => Err(ToolError::InvalidArgs(message)),
        }
    }
}

struct FnAgent {
    f: Arc<dyn Fn(AgentRunRequest) -> Result<AgentRunResult, AgentRunnerError> + Send + Sync>,
}

#[async_trait]
impl AgentRunner for FnAgent {
    async fn run_agent(
        &self,
        request: AgentRunRequest,
    ) -> Result<AgentRunResult, AgentRunnerError> {
        (self.f)(request)
    }
}

/// Gate that answers from a fixed script and records what the human saw.
struct ScriptedApproval {
    decisions: Arc<Mutex<Vec<bool>>>,
    calls: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl ScriptedApproval {
    fn new(decisions: Vec<bool>) -> Arc<Self> {
        Arc::new(Self {
            decisions: Arc::new(Mutex::new(decisions)),
            calls: Arc::new(AtomicUsize::new(0)),
            seen: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<(String, String)> {
        self.seen.lock().expect("seen lock poisoned").clone()
    }
}

#[async_trait]
impl ApprovalGate for ScriptedApproval {
    async fn request(&self, action: &str, detail: &str) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen
            .lock()
            .expect("seen lock poisoned")
            .push((action.to_string(), detail.to_string()));
        let mut decisions = self.decisions.lock().expect("decisions lock poisoned");
        if decisions.is_empty() {
            false
        } else {
            decisions.remove(0)
        }
    }
}

/// Gate that never answers, so cancellation can be observed while pending.
struct PendingApproval {
    calls: Arc<AtomicUsize>,
}

impl PendingApproval {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ApprovalGate for PendingApproval {
    async fn request(&self, _action: &str, _detail: &str) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<bool>().await
    }
}

// ---------------------------------------------------------------- helpers

fn tool(
    name: &'static str,
    f: impl Fn(Value) -> Result<Value, ToolError> + Send + Sync + 'static,
) -> Arc<dyn Tool> {
    Arc::new(FnTool {
        name,
        f: Arc::new(f),
    })
}

fn engine(tools: Vec<Arc<dyn Tool>>) -> WorkflowEngine {
    WorkflowEngine::builder()
        .tools(tools)
        .config(EngineConfig {
            default_step_timeout_secs: 5,
            ..EngineConfig::default()
        })
        .build()
        .expect("engine builds")
}

fn manifest(json: Value) -> WorkflowManifestJson {
    WorkflowManifest::parse(&json.to_string()).expect("manifest validates")
}

fn steps_json(steps: Value) -> Value {
    json!({ "schema_version": "0.1.0", "id": "test/workflow", "version": "0.1.0", "steps": steps })
}

fn calls(tool: &ScriptedTool) -> usize {
    tool.calls()
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn sequential_execution_with_templates_and_slices() {
    let double = tool("double", |args: Value| {
        let x = args.get("x").and_then(Value::as_i64).unwrap_or(0);
        Ok(json!({ "value": x * 2 }))
    });
    let add = tool("add", |args: Value| {
        let x = args.get("x").and_then(Value::as_i64).unwrap_or(0);
        let y = args.get("y").and_then(Value::as_i64).unwrap_or(0);
        Ok(json!({ "value": x + y }))
    });
    let list = tool("list", |args: Value| Ok(json!({ "items": args.get("xs") })));
    let slice = tool("slice", |args: Value| Ok(json!({ "head": args.get("xs") })));

    let wf = manifest(steps_json(json!([
        { "id": "a", "kind": "tool_call", "tool": "double", "args": { "x": "{{inputs.count}}" } },
        { "id": "b", "kind": "tool_call", "tool": "add", "args": { "x": "{{steps.a.output.value}}", "y": 1 } },
        { "id": "list", "kind": "tool_call", "tool": "list", "args": { "xs": "{{inputs.items}}" } },
        { "id": "head", "kind": "tool_call", "tool": "slice", "args": { "xs": "{{steps.list.output.items[0..2]}}" } }
    ])));
    let echo = tool("echo", |args: Value| Ok(args));

    let engine = engine(vec![double, add, list, slice, echo]);
    let outcome = engine
        .run_manifest(&wf, json!({ "count": 5, "items": [1, 2, 3, 4] }))
        .await
        .expect("run completes");

    assert!(outcome.success(), "unexpected failure: {outcome:?}");
    assert_eq!(outcome.outputs.get("a"), Some(&json!({ "value": 10 })));
    assert_eq!(outcome.outputs.get("b"), Some(&json!({ "value": 11 })));
    assert_eq!(
        outcome.outputs.get("head"),
        Some(&json!({ "head": json!([1, 2]) })),
        "slicing a previous step output must preserve the array type"
    );
}

#[tokio::test]
async fn parallel_collects_child_results() {
    let inc = tool("inc", |args: Value| {
        let x = args.get("x").and_then(Value::as_i64).unwrap_or(0);
        Ok(json!({ "value": x + 1 }))
    });
    let dbl = tool("dbl", |args: Value| {
        let x = args.get("x").and_then(Value::as_i64).unwrap_or(0);
        Ok(json!({ "value": x * 2 }))
    });

    let wf = manifest(steps_json(json!([
        {
            "id": "p",
            "kind": "parallel",
            "steps": [
                { "id": "p1", "kind": "tool_call", "tool": "inc", "args": { "x": "{{inputs.n}}" } },
                { "id": "p2", "kind": "tool_call", "tool": "dbl", "args": { "x": "{{inputs.n}}" } }
            ]
        }
    ])));

    let engine = engine(vec![inc, dbl]);
    let outcome = engine
        .run_manifest(&wf, json!({ "n": 4 }))
        .await
        .expect("parallel run completes");

    assert!(outcome.success(), "unexpected failure: {outcome:?}");
    assert_eq!(
        outcome.outputs.get("p"),
        Some(&json!({ "p1": { "value": 5 }, "p2": { "value": 8 } }))
    );
    assert!(
        outcome.outputs.contains_key("p1") && outcome.outputs.contains_key("p2"),
        "parallel children are recorded as steps and exposed in the outcome"
    );
}

#[tokio::test]
async fn condition_selects_then_branch_and_records_else_as_skipped() {
    let echo = tool("echo", |args: Value| Ok(args));
    let wf = manifest(steps_json(json!([
        {
            "id": "check",
            "kind": "condition",
            "when": "inputs.flag == true",
            "then": [
                { "id": "yes", "kind": "tool_call", "tool": "echo", "args": { "value": "yes" } }
            ],
            "else": [
                { "id": "no", "kind": "tool_call", "tool": "echo", "args": { "value": "no" } }
            ]
        }
    ])));

    let engine = engine(vec![echo]);

    let yes = engine
        .run_manifest(&wf, json!({ "flag": true }))
        .await
        .expect("then run completes");
    assert!(yes.success(), "unexpected failure: {yes:?}");
    assert_eq!(
        yes.outputs.get("check"),
        Some(&json!({ "branch": "then", "results": { "yes": { "value": "yes" } } }))
    );
    assert!(yes.outputs.contains_key("yes"));
    assert!(
        yes.outputs
            .get("no")
            .map(|value| value.is_null())
            .unwrap_or(true),
        "untaken branch is recorded as skipped with a null output"
    );

    let no = engine
        .run_manifest(&wf, json!({ "flag": false }))
        .await
        .expect("else run completes");
    assert!(no.success(), "unexpected failure: {no:?}");
    assert_eq!(
        no.outputs.get("check"),
        Some(&json!({ "branch": "else", "results": { "no": { "value": "no" } } }))
    );
    assert!(
        no.outputs
            .get("yes")
            .map(|value| value.is_null())
            .unwrap_or(true),
        "untaken branch is recorded as skipped with a null output"
    );
}

#[tokio::test]
async fn condition_supports_ge_operator() {
    let echo = tool("echo", |args: Value| Ok(args));
    let wf = manifest(steps_json(json!([
        {
            "id": "check",
            "kind": "condition",
            "when": "inputs.count >= 10",
            "then": [
                { "id": "big", "kind": "tool_call", "tool": "echo", "args": { "value": "big" } }
            ],
            "else": [
                { "id": "small", "kind": "tool_call", "tool": "echo", "args": { "value": "small" } }
            ]
        }
    ])));

    let engine = engine(vec![echo]);
    let outcome = engine
        .run_manifest(&wf, json!({ "count": 10 }))
        .await
        .expect("run completes");
    assert!(outcome.success(), "unexpected failure: {outcome:?}");
    assert_eq!(
        outcome.outputs.get("check"),
        Some(&json!({ "branch": "then", "results": { "big": { "value": "big" } } }))
    )
}

#[tokio::test]
async fn retry_succeeds_after_transient_failures() {
    let flaky = ScriptedTool::new(
        "flaky",
        vec![
            Scripted::Fail("transient boom".into()),
            Scripted::Fail("transient boom".into()),
            Scripted::Ok(json!({ "value": 7 })),
        ],
    );
    let wf = manifest(steps_json(json!([
        {
            "id": "r",
            "kind": "tool_call",
            "tool": "flaky",
            "args": {},
            "retry": { "max_attempts": 3, "backoff_ms": [5, 5, 5], "retry_on": ["transient"] }
        }
    ])));

    let engine = engine(vec![flaky.clone()]);
    let outcome = engine
        .run_manifest(&wf, json!({}))
        .await
        .expect("run completes");

    assert!(outcome.success(), "unexpected failure: {outcome:?}");
    assert_eq!(outcome.outputs.get("r"), Some(&json!({ "value": 7 })));
    assert_eq!(
        calls(flaky.as_ref()),
        3,
        "expected two retries then success"
    );
}

#[tokio::test]
async fn retry_exhaustion_fails_with_transient_class() {
    let always = ScriptedTool::new(
        "always",
        vec![
            Scripted::Fail("transient boom".into()),
            Scripted::Fail("transient boom".into()),
            Scripted::Fail("transient boom".into()),
        ],
    );
    let wf = manifest(steps_json(json!([
        {
            "id": "r",
            "kind": "tool_call",
            "tool": "always",
            "args": {},
            "retry": { "max_attempts": 2, "backoff_ms": [1, 1], "retry_on": ["transient"] }
        }
    ])));

    let engine = engine(vec![always.clone()]);
    let outcome = engine
        .run_manifest(&wf, json!({}))
        .await
        .expect("run returns outcome");

    assert!(!outcome.success());
    assert_eq!(outcome.failed_step.as_deref(), Some("r"));
    assert_eq!(
        outcome.error_class,
        Some(rawmate_workflow::ErrorClass::Transient)
    );
    assert_eq!(calls(always.as_ref()), 2, "must stop after max_attempts");
}

#[tokio::test]
async fn non_retryable_validation_error_is_not_retried() {
    let bad = ScriptedTool::new(
        "bad",
        vec![
            Scripted::Invalid("missing field".into()),
            Scripted::Ok(json!({})),
        ],
    );
    let wf = manifest(steps_json(json!([
        {
            "id": "r",
            "kind": "tool_call",
            "tool": "bad",
            "args": {},
            "retry": { "max_attempts": 5, "backoff_ms": [1, 1, 1, 1, 1], "retry_on": ["transient"] }
        }
    ])));

    let engine = engine(vec![bad.clone()]);
    let outcome = engine
        .run_manifest(&wf, json!({}))
        .await
        .expect("run returns outcome");

    assert!(!outcome.success());
    assert_eq!(outcome.failed_step.as_deref(), Some("r"));
    assert_eq!(
        outcome.error_class,
        Some(rawmate_workflow::ErrorClass::Validation)
    );
    assert_eq!(
        calls(bad.as_ref()),
        1,
        "validation errors must not be retried"
    );
}

#[tokio::test]
async fn step_timeout_fails_without_retry() {
    let slow = ScriptedTool::with_sleep("slow", 2_000, vec![Scripted::Ok(json!({ "value": 1 }))]);
    let wf = manifest(steps_json(json!([
        {
            "id": "s",
            "kind": "tool_call",
            "tool": "slow",
            "args": {},
            "timeout_secs": 1,
            "retry": { "max_attempts": 3, "backoff_ms": [1, 1, 1], "retry_on": ["transient"] }
        }
    ])));

    let engine = engine(vec![slow.clone()]);
    let outcome = engine
        .run_manifest(&wf, json!({}))
        .await
        .expect("run returns outcome");

    assert!(!outcome.success());
    assert_eq!(outcome.failed_step.as_deref(), Some("s"));
    assert_eq!(
        outcome.error_class,
        Some(rawmate_workflow::ErrorClass::Timeout)
    );
    assert_eq!(
        calls(slow.as_ref()),
        1,
        "a timed-out attempt must not be retried by default"
    );
}

#[tokio::test]
async fn workflow_timeout_cancels_the_run() {
    let wf = manifest(steps_json(json!([
        { "id": "wait", "kind": "delay", "duration_secs": 5 }
    ])))
    .with_timeout(1);
    let engine = engine(vec![]);
    let outcome = engine
        .run_manifest(&wf, json!({}))
        .await
        .expect("run returns outcome");

    assert!(!outcome.success());
    assert_eq!(outcome.status, RunStatus::Failed);
    assert_eq!(
        outcome.error_class,
        Some(rawmate_workflow::ErrorClass::Timeout)
    );
    assert_eq!(outcome.failed_step.as_deref(), Some("wait"));
}

#[tokio::test]
async fn cancellation_is_cooperative() {
    let slow = ScriptedTool::with_sleep("slow", 10_000, vec![Scripted::Ok(json!({}))]);
    let wf = manifest(steps_json(json!([
        { "id": "s", "kind": "tool_call", "tool": "slow", "args": {} }
    ])));
    let engine = engine(vec![slow.clone()]);
    let run_id = engine.start(&wf, json!({})).await.expect("start");

    // The engine future is not `Send` (parallel branches are polled in-task
    // with FuturesUnordered), so drive it and the cancel timer with join!
    // instead of spawning the run on the multi-thread runtime.
    let (outcome, cancelled) = tokio::join!(async { engine.run(&run_id).await }, async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        engine.cancel(&run_id).await
    });

    assert!(cancelled.expect("cancel request"), "run must be active");
    let outcome = outcome.expect("run returns outcome");
    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert_eq!(
        outcome.error_class,
        Some(rawmate_workflow::ErrorClass::Cancelled)
    );
}

#[tokio::test]
async fn handoff_pauses_and_resumes_after_reload() {
    let echo = tool("echo", |args: Value| Ok(args));
    let wf = manifest(steps_json(json!([
        { "id": "a", "kind": "tool_call", "tool": "echo", "args": { "value": "{{inputs.msg}}" } },
        { "id": "h", "kind": "handoff", "prompt": "Approve this step?" },
        { "id": "b", "kind": "tool_call", "tool": "echo", "args": { "value": "after" }, "after": ["h"] }
    ])));

    let dir = std::env::temp_dir().join(format!(
        "rawmate-wf-handoff-{}-{}",
        std::process::id(),
        uuid_counter()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let store: Arc<dyn rawmate_workflow::RunStore> =
        Arc::new(JsonFileStore::new(&dir).expect("file store"));
    let engine = WorkflowEngine::builder()
        .tool(echo.clone())
        .store(Arc::clone(&store))
        .build()
        .expect("engine builds");

    let paused = engine
        .run_manifest(&wf, json!({ "msg": "before" }))
        .await
        .expect("run pauses");
    assert_eq!(paused.status, RunStatus::WaitingHandoff);
    let pause = paused.pause.expect("pause info");
    assert_eq!(pause.step_id, "h");
    assert!(pause.prompt.contains("Approve"));

    // Simulate a process restart: a fresh engine over the same on-disk store.
    let reloaded = WorkflowEngine::builder()
        .tool(echo)
        .store(store)
        .build()
        .expect("engine rebuilds");
    let resumed = reloaded
        .resume(&paused.run_id, Some(json!({ "approved": true })))
        .await
        .expect("resume completes");

    assert!(resumed.success(), "unexpected failure: {resumed:?}");
    assert_eq!(resumed.outputs.get("h"), Some(&json!({ "approved": true })));
    assert_eq!(resumed.outputs.get("b"), Some(&json!({ "value": "after" })));
    assert_eq!(
        resumed.outputs.get("a"),
        Some(&json!({ "value": "before" }))
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn uuid_counter() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::SeqCst)
}

#[tokio::test]
async fn agent_run_and_delay_steps() {
    let runner = Arc::new(FnAgent {
        f: Arc::new(|request: AgentRunRequest| {
            assert_eq!(request.agent, "greeter");
            assert_eq!(request.input, json!({ "name": "Ada" }));
            Ok(AgentRunResult {
                output: json!({ "greeting": "hello Ada" }),
                structured: None,
            })
        }),
    });
    let wf = manifest(steps_json(json!([
        { "id": "d", "kind": "delay", "duration_secs": 0 },
        { "id": "a", "kind": "agent_run", "agent": "greeter", "input": { "name": "Ada" } }
    ])));

    let engine = WorkflowEngine::builder()
        .agent_runner(runner)
        .config(EngineConfig {
            default_step_timeout_secs: 5,
            ..EngineConfig::default()
        })
        .build()
        .expect("engine builds");
    let outcome = engine
        .run_manifest(&wf, json!({}))
        .await
        .expect("run completes");

    assert!(outcome.success(), "unexpected failure: {outcome:?}");
    assert_eq!(
        outcome.outputs.get("a"),
        Some(&json!({ "greeting": "hello Ada" }))
    );
}

#[tokio::test]
async fn agent_run_approval_allow_executes_agent_with_stable_output() {
    let gate = ScriptedApproval::new(vec![true, true]);
    let runner = Arc::new(FnAgent {
        f: Arc::new(|request: AgentRunRequest| {
            Ok(AgentRunResult {
                output: json!({
                    "answer": request.input.get("message").cloned().unwrap_or(Value::Null),
                    "steps": [],
                    "model": "mock-1",
                    "provider": "mock",
                }),
                structured: None,
            })
        }),
    });
    let wf = manifest(json!({
        "schema_version": "0.1.0",
        "id": "test/agent-approval-allow",
        "inputs": { "name": { "type": "string" } },
        "steps": [{
            "id": "think",
            "kind": "agent_run",
            "agent": "greeter",
            "input": { "message": "{{inputs.name}}" },
            "requires_approval": {
                "action": "agent.run",
                "detail_template": "Run agent for {{inputs.name}}"
            }
        }]
    }));

    let engine = WorkflowEngine::builder()
        .agent_runner(runner)
        .approvals(gate.clone())
        .build()
        .expect("engine builds");

    let first = engine
        .run_manifest(&wf, json!({ "name": "Ada" }))
        .await
        .expect("approved run completes");
    let second = engine
        .run_manifest(&wf, json!({ "name": "Ada" }))
        .await
        .expect("approved run repeats");

    assert!(first.success(), "unexpected failure: {first:?}");
    assert!(second.success(), "unexpected failure: {second:?}");
    assert_eq!(
        first.outputs, second.outputs,
        "outputs must be deterministic"
    );
    assert_eq!(
        first.outputs.get("think"),
        Some(&json!({
            "answer": "Ada",
            "steps": [],
            "model": "mock-1",
            "provider": "mock",
        }))
    );
    assert_eq!(gate.calls(), 2);
    assert_eq!(
        gate.seen(),
        vec![
            ("agent.run".into(), "Run agent for Ada".into()),
            ("agent.run".into(), "Run agent for Ada".into()),
        ]
    );
}

#[tokio::test]
async fn agent_run_approval_deny_does_not_run_agent_or_retry() {
    let gate = ScriptedApproval::new(vec![false]);
    let agent_calls = Arc::new(AtomicUsize::new(0));
    let agent_calls_in_runner = Arc::clone(&agent_calls);
    let runner = Arc::new(FnAgent {
        f: Arc::new(move |_request: AgentRunRequest| {
            agent_calls_in_runner.fetch_add(1, Ordering::SeqCst);
            Ok(AgentRunResult {
                output: json!({ "answer": "must not run" }),
                structured: None,
            })
        }),
    });
    let wf = manifest(steps_json(json!([
        {
            "id": "think",
            "kind": "agent_run",
            "agent": "greeter",
            "input": { "message": "hi" },
            "retry": { "max_attempts": 3, "backoff_ms": [0], "retry_on": ["approval_denied"] },
            "requires_approval": { "action": "agent.run", "detail_template": "Run agent" }
        },
        { "id": "after", "kind": "tool_call", "tool": "echo", "args": { "value": "after" } }
    ])));

    let dir = std::env::temp_dir().join(format!(
        "rawmate-wf-agent-deny-{}-{}",
        std::process::id(),
        uuid_counter()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Arc::new(JsonFileStore::new(&dir).expect("file store"));
    let engine = WorkflowEngine::builder()
        .store(store.clone())
        .agent_runner(runner)
        .approvals(gate.clone())
        .build()
        .expect("engine builds");

    let outcome = engine
        .run_manifest(&wf, json!({}))
        .await
        .expect("run returns outcome");
    assert!(!outcome.success());
    assert_eq!(outcome.status, RunStatus::Failed);
    assert_eq!(outcome.failed_step.as_deref(), Some("think"));
    assert_eq!(
        outcome.error_class,
        Some(rawmate_workflow::ErrorClass::ApprovalDenied)
    );
    assert!(outcome.outputs.is_empty(), "outputs: {:?}", outcome.outputs);
    assert_eq!(gate.calls(), 1, "denials are not retried");
    assert_eq!(agent_calls.load(Ordering::SeqCst), 0, "agent must not run");

    let stored = store
        .load(&outcome.run_id)
        .await
        .expect("load")
        .expect("run exists");
    let record = stored.steps["think"]
        .values()
        .max_by_key(|record| record.attempt)
        .expect("attempt recorded");
    assert_eq!(record.status, StepStatus::Denied);
    assert_eq!(record.attempt, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn agent_run_approval_can_be_cancelled_while_pending() {
    let gate = PendingApproval::new();
    let runner = Arc::new(FnAgent {
        f: Arc::new(|_request: AgentRunRequest| {
            Ok(AgentRunResult {
                output: json!({ "answer": "must not run" }),
                structured: None,
            })
        }),
    });
    let wf = manifest(steps_json(json!([
        {
            "id": "think",
            "kind": "agent_run",
            "agent": "greeter",
            "input": { "message": "hi" },
            "requires_approval": { "action": "agent.run", "detail_template": "Run agent" }
        }
    ])));

    let store = Arc::new(MemoryStore::new());
    let engine = WorkflowEngine::builder()
        .store(store.clone())
        .agent_runner(runner)
        .approvals(gate.clone())
        .build()
        .expect("engine builds");
    let run_id = engine.start(&wf, json!({})).await.expect("start");

    let (outcome, cancelled) = tokio::join!(
        async { engine.run(&run_id).await.expect("run returns outcome") },
        async {
            while gate.calls() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let stored = store
                .load(&run_id)
                .await
                .expect("load")
                .expect("run exists");
            assert_eq!(
                stored.run.status,
                RunStatus::WaitingApproval,
                "pending approval must be durably visible"
            );
            engine.cancel(&run_id).await
        }
    );

    assert!(cancelled.expect("cancel request"), "run must be active");
    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert_eq!(
        outcome.error_class,
        Some(rawmate_workflow::ErrorClass::Cancelled)
    );
    assert_eq!(gate.calls(), 1);

    // Cancellation during approval is recorded as a deterministic step failure.
    let stored = store
        .load(&run_id)
        .await
        .expect("load")
        .expect("run exists");
    let record = stored.steps["think"]
        .values()
        .max_by_key(|record| record.attempt)
        .expect("attempt recorded");
    assert_eq!(record.status, StepStatus::Failed);
    assert_eq!(record.attempt, 1);
    assert!(record
        .error
        .as_deref()
        .unwrap_or("")
        .contains("cancelled while waiting for approval"));
}

#[tokio::test]
async fn agent_run_approval_cancel_from_other_engine_is_not_overwritten() {
    let gate = PendingApproval::new();
    let agent_calls = Arc::new(AtomicUsize::new(0));
    let agent_calls_in_runner = Arc::clone(&agent_calls);
    let runner = Arc::new(FnAgent {
        f: Arc::new(move |_request: AgentRunRequest| {
            agent_calls_in_runner.fetch_add(1, Ordering::SeqCst);
            Ok(AgentRunResult {
                output: json!({ "answer": "must not run" }),
                structured: None,
            })
        }),
    });
    let wf = manifest(steps_json(json!([
        {
            "id": "think",
            "kind": "agent_run",
            "agent": "greeter",
            "input": { "message": "hi" },
            "requires_approval": { "action": "agent.run", "detail_template": "Run agent" }
        },
        { "id": "after", "kind": "tool_call", "tool": "echo", "args": { "value": "after" } }
    ])));

    // Two engines over the same on-disk store simulate two processes: the
    // second engine has no in-memory token for the first one's active run.
    let dir = std::env::temp_dir().join(format!(
        "rawmate-wf-agent-remote-cancel-{}-{}",
        std::process::id(),
        uuid_counter()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let store_a = Arc::new(JsonFileStore::new(&dir).expect("file store"));
    let store_b = Arc::new(JsonFileStore::new(&dir).expect("file store"));
    let engine_a = WorkflowEngine::builder()
        .store(store_a.clone())
        .agent_runner(runner)
        .approvals(gate.clone())
        .build()
        .expect("engine builds");
    let engine_b = WorkflowEngine::builder()
        .store(store_b.clone())
        .build()
        .expect("engine builds");
    let run_id = engine_a.start(&wf, json!({})).await.expect("start");

    let (outcome, cancelled) = tokio::join!(
        async { engine_a.run(&run_id).await.expect("run returns outcome") },
        async {
            while gate.calls() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let stored = store_a
                .load(&run_id)
                .await
                .expect("load")
                .expect("run exists");
            assert_eq!(
                stored.run.status,
                RunStatus::WaitingApproval,
                "remote cancel must see a durable approval gate"
            );
            engine_b.cancel(&run_id).await
        }
    );

    assert!(cancelled.expect("cancel request"), "run must be active");
    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert_eq!(
        outcome.error_class,
        Some(rawmate_workflow::ErrorClass::Cancelled)
    );
    assert_eq!(gate.calls(), 1);
    assert_eq!(agent_calls.load(Ordering::SeqCst), 0, "agent must not run");

    // The running engine's later writes must not replace the durable cancel.
    let stored = store_b
        .load(&run_id)
        .await
        .expect("load")
        .expect("run exists");
    assert_eq!(stored.run.status, RunStatus::Cancelled);
    let record = stored.steps["think"]
        .values()
        .max_by_key(|record| record.attempt)
        .expect("attempt recorded");
    assert_eq!(record.status, StepStatus::Failed);
    assert_eq!(record.attempt, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn agent_run_approval_timeout_no_input_fails_without_running_agent() {
    let gate = PendingApproval::new();
    let agent_calls = Arc::new(AtomicUsize::new(0));
    let agent_calls_in_runner = Arc::clone(&agent_calls);
    let runner = Arc::new(FnAgent {
        f: Arc::new(move |_request: AgentRunRequest| {
            agent_calls_in_runner.fetch_add(1, Ordering::SeqCst);
            Ok(AgentRunResult {
                output: json!({ "answer": "must not run" }),
                structured: None,
            })
        }),
    });
    let wf = manifest(json!({
        "schema_version": "0.1.0",
        "id": "test/agent-approval-timeout",
        "inputs": { "name": { "type": "string" } },
        "steps": [{
            "id": "think",
            "kind": "agent_run",
            "agent": "greeter",
            "input": { "message": "{{inputs.name}}" },
            "timeout_secs": 1,
            "requires_approval": {
                "action": "agent.run",
                "detail_template": "Run agent for {{inputs.name}}"
            }
        }]
    }));

    let store = Arc::new(MemoryStore::new());
    let engine = WorkflowEngine::builder()
        .store(store.clone())
        .agent_runner(runner)
        .approvals(gate.clone())
        .config(EngineConfig {
            default_step_timeout_secs: 1,
            ..EngineConfig::default()
        })
        .build()
        .expect("engine builds");

    let outcome = engine
        .run_manifest(&wf, json!({ "name": "Ada" }))
        .await
        .expect("run returns outcome");

    assert!(!outcome.success());
    assert_eq!(outcome.status, RunStatus::Failed);
    assert_eq!(outcome.failed_step.as_deref(), Some("think"));
    assert_eq!(
        outcome.error_class,
        Some(rawmate_workflow::ErrorClass::Timeout)
    );
    assert!(outcome
        .error
        .as_deref()
        .unwrap_or("")
        .contains("timed out waiting for approval"));
    assert_eq!(gate.calls(), 1, "approval was requested once");
    assert_eq!(
        agent_calls.load(Ordering::SeqCst),
        0,
        "agent must not run when approval times out"
    );
    assert!(
        !outcome.outputs.contains_key("think"),
        "no fabricated output: {:?}",
        outcome.outputs
    );

    let stored = store
        .load(&outcome.run_id)
        .await
        .expect("load")
        .expect("run exists");
    let record = stored.steps["think"]
        .values()
        .max_by_key(|record| record.attempt)
        .expect("attempt recorded");
    assert_eq!(record.status, StepStatus::Failed);
    assert_eq!(record.attempt, 1);
    assert!(record
        .error
        .as_deref()
        .unwrap_or("")
        .contains("timed out waiting for approval"));
}

#[tokio::test]
async fn manifest_validation_rejects_bad_contracts() {
    let bad_version = json!({
        "schema_version": "0.2.0",
        "id": "x",
        "steps": [{ "id": "a", "kind": "delay", "duration_secs": 0 }]
    });
    assert!(WorkflowManifest::parse(&bad_version.to_string()).is_err());

    let missing_input = json!({
        "schema_version": "0.1.0",
        "id": "x",
        "inputs": { "count": { "type": "number", "required": true } },
        "steps": [{ "id": "a", "kind": "delay", "duration_secs": 0 }]
    });
    let manifest = WorkflowManifest::parse(&missing_input.to_string()).expect("manifest parses");
    assert!(manifest.validate_inputs(&json!({})).is_err());
    assert!(manifest
        .validate_inputs(&json!({ "count": "not a number" }))
        .is_err());
    assert!(manifest.validate_inputs(&json!({ "count": 1 })).is_ok());

    let dangling = json!({
        "schema_version": "0.1.0",
        "id": "x",
        "steps": [
            { "id": "a", "kind": "delay", "duration_secs": 0, "after": ["nope"] }
        ]
    });
    assert!(WorkflowManifest::parse(&dangling.to_string()).is_err());

    let cyclic = json!({
        "schema_version": "0.1.0",
        "id": "x",
        "steps": [
            { "id": "a", "kind": "delay", "duration_secs": 0, "after": ["b"] },
            { "id": "b", "kind": "delay", "duration_secs": 0, "after": ["a"] }
        ]
    });
    assert!(WorkflowManifest::parse(&cyclic.to_string()).is_err());

    let wait_for = json!({
        "schema_version": "0.1.0",
        "id": "x",
        "steps": [
            { "id": "a", "kind": "delay", "duration_secs": 0, "wait_for": ["b"] },
            { "id": "b", "kind": "delay", "duration_secs": 0 }
        ]
    });
    assert!(WorkflowManifest::parse(&wait_for.to_string()).is_err());
}

// ---------------------------------------------------------------- small extension

trait ManifestExt {
    fn with_timeout(self, secs: u64) -> Self;
}

impl ManifestExt for WorkflowManifestJson {
    fn with_timeout(self, secs: u64) -> Self {
        let mut value = serde_json::to_value(&self).expect("manifest serializes");
        value["timeout_secs"] = json!(secs);
        WorkflowManifest::parse(&value.to_string()).expect("manifest with timeout parses")
    }
}

// Ensure the ToolInvoker trait object path is exercised by the builder's tool helper.
#[allow(dead_code)]
fn assert_invoker(tool: Arc<dyn Tool>) -> Arc<dyn ToolInvoker> {
    Arc::new(rawmate_workflow::SdkToolInvoker::new(tool))
}
