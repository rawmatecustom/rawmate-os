//! Integration tests for the v1 workflow engine.
//!
//! These exercise the public API a CLI would call: build an engine with tools
//! and (optionally) an agent runner, run a manifest, inspect the outcome and
//! the persisted store, pause at a handoff, and resume after reloading the
//! store from disk.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rawmate_agent_sdk::{Tool, ToolContext, ToolError};
use rawmate_workflow::manifest::WorkflowManifest;
use rawmate_workflow::store::{JsonFileStore, RunStatus};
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
