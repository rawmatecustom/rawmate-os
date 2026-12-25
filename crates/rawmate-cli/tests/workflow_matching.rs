//! End-to-end tests for the new `workflow` and `matching` CLI surface.
//!
//! These drive the real binary (clap wiring, JSON output, exit codes, on-disk
//! store) rather than internal functions, so a change to a flag name or an
//! output shape fails here.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

fn temp_dir(tag: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut path = std::env::temp_dir();
    path.push(format!(
        "rawmate-cli-e2e-{tag}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = temp_dir(tag);
        let config = dir.join("rawmate.toml");
        std::fs::write(
            &config,
            format!(
                "[runtime]\ndb_path = '{}'\n",
                dir.join("rawmate.db").display()
            ),
        )
        .unwrap();
        Self { dir }
    }

    fn file(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn store(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Fixture configured with the offline `mock` provider (default), so agent
    /// runs are deterministic and need no API keys.
    fn new_mock(tag: &str) -> Self {
        let fx = Self::new(tag);
        let config = fx.dir.join("rawmate.toml");
        std::fs::write(
            &config,
            format!(
                "[model]\ndefault_provider = \"mock\"\ndefault_model = \"mock-1\"\n\n[providers.mock]\nkind = \"mock\"\n\n[runtime]\ndb_path = '{}'\n",
                fx.dir.join("rawmate.db").display()
            ),
        )
        .unwrap();
        fx
    }

    /// Write a JSON file (creating parents) and return its path.
    fn json_file(&self, name: &str, value: &Value) -> PathBuf {
        let path = self.dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, serde_json::to_string_pretty(value).unwrap()).unwrap();
        path
    }

    /// Run the CLI with piped stdin (for interactive approval prompts).
    fn run_with_stdin(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rawmate"))
            .arg("--config")
            .arg(self.dir.join("rawmate.toml"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(stdin.as_bytes()).unwrap();
        }
        child.wait_with_output().unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rawmate"))
            .arg("--config")
            .arg(self.dir.join("rawmate.toml"))
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, output: &Output) -> Value {
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("stdout is JSON")
    }
}

const HANDOFF_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/handoff",
  "name": "Handoff e2e",
  "inputs": { "label": { "type": "string" } },
  "steps": [
    { "id": "greet", "kind": "tool_call", "tool": "echo", "args": { "text": "hi" } },
    { "id": "scale", "kind": "tool_call", "tool": "echo", "args": { "text": "{{inputs.label}}" } },
    { "id": "ask", "kind": "handoff", "prompt": "What is the final answer?" },
    { "id": "finish", "kind": "tool_call", "tool": "echo", "args": { "text": "{{steps.ask.output.answer}}" } }
  ]
}"#;

const BAD_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/bad",
  "steps": [
    { "id": "a", "kind": "tool_call", "tool": "echo", "args": { "text": "x" } },
    { "id": "a", "kind": "delay", "duration_secs": 0 }
  ]
}"#;

const AGENT_WORKER: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/worker",
  "name": "Worker",
  "version": "0.1.0",
  "side": "shared",
  "system_prompt": "You are a test worker."
}"#;

const AGENT_BROKEN_PROVIDER: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/broken",
  "name": "Broken",
  "version": "0.1.0",
  "side": "shared",
  "model": { "provider": "absent" },
  "system_prompt": "You are a test agent."
}"#;

const AGENT_RUN_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/agent-run",
  "inputs": { "message": { "type": "string" } },
  "steps": [
    {
      "id": "think",
      "kind": "agent_run",
      "agent": "e2e/worker",
      "input": { "message": "{{inputs.message}}" },
      "timeout_secs": 30
    },
    { "id": "echo", "kind": "tool_call", "tool": "echo", "args": { "text": "{{steps.think.output.answer}}" } }
  ]
}"#;

const AGENT_APPROVAL_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/agent-approval",
  "inputs": { "message": { "type": "string" } },
  "steps": [
    {
      "id": "think",
      "kind": "agent_run",
      "agent": "e2e/worker",
      "input": { "message": "{{inputs.message}}" },
      "timeout_secs": 30,
      "requires_approval": {
        "action": "agent.run",
        "detail_template": "Run agent for {{inputs.message}}"
      }
    },
    { "id": "echo", "kind": "tool_call", "tool": "echo", "args": { "text": "{{steps.think.output.answer}}" } }
  ]
}"#;

const AGENT_RUN_MISSING_AGENT_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/agent-missing",
  "steps": [
    { "id": "think", "kind": "agent_run", "agent": "e2e/does-not-exist", "input": { "message": "hi" } },
    { "id": "after", "kind": "tool_call", "tool": "echo", "args": { "text": "after" } }
  ]
}"#;

const AGENT_RUN_BAD_PROVIDER_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/agent-bad-provider",
  "steps": [
    { "id": "think", "kind": "agent_run", "agent": "e2e/broken", "input": { "message": "hi" } },
    { "id": "after", "kind": "tool_call", "tool": "echo", "args": { "text": "after" } }
  ]
}"#;

const AGENT_THEN_HANDOFF_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/agent-handoff",
  "inputs": { "message": { "type": "string" } },
  "steps": [
    { "id": "ask", "kind": "handoff", "prompt": "Start the agent run?" },
    { "id": "think", "kind": "agent_run", "agent": "e2e/worker", "input": { "message": "{{inputs.message}}" } },
    { "id": "echo", "kind": "tool_call", "tool": "echo", "args": { "text": "{{steps.think.output.answer}}" } }
  ]
}"#;

const APPROVAL_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/approval",
  "inputs": { "id": { "type": "string" }, "customer": { "type": "string" } },
  "steps": [
    {
      "id": "guard",
      "kind": "tool_call",
      "tool": "echo",
      "args": { "text": "before" },
      "retry": { "max_attempts": 3, "backoff_ms": [0], "retry_on": ["approval_denied"] },
      "requires_approval": {
        "action": "crm.delete",
        "detail_template": "Delete {{inputs.id}} for {{inputs.customer}}"
      }
    },
    { "id": "after", "kind": "tool_call", "tool": "echo", "args": { "text": "after" } }
  ]
}"#;

const SNAPSHOT: &str = r#"{
  "version": 1,
  "generated_at": "2026-12-18T00:00:00Z",
  "companies": [
    { "id": "a", "slug": "alpha", "company_name": "Alpha Soap", "company_type": "supplier", "country": "IN", "categories": ["soap"], "products": ["bar soap"], "verified": true },
    { "id": "b", "slug": "beta", "company_name": "Beta Soap", "company_type": "supplier", "country": "IN", "categories": ["soap"], "products": ["liquid soap"], "verified": true },
    { "id": "c", "slug": "gamma", "company_name": "Gamma Soap", "company_type": "supplier", "country": "US", "categories": ["soap"], "products": ["bar soap"], "verified": false }
  ]
}"#;

const CRITERIA: &str = r#"{
  "countries": ["IN"],
  "keywords": ["soap"]
}"#;

#[test]
fn workflow_run_status_resume_handoff_round_trip() {
    let fx = Fixture::new("handoff");
    let manifest = fx.file("workflow.json", HANDOFF_MANIFEST);
    let store = fx.store("store");

    let run = fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--input",
        "label=find HVAC",
        "--store",
        store.to_str().unwrap(),
    ]);
    assert!(
        run.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let summary: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(summary["status"], "paused");
    assert_eq!(summary["pause"]["step_id"], "ask");
    assert_eq!(summary["outputs"]["scale"]["echo"], "find HVAC");

    let run_id = summary["run_id"].as_str().unwrap();
    assert!(
        summary["resume_command"].as_str().unwrap().contains(run_id),
        "resume_command should include the run id: {}",
        summary["resume_command"]
    );

    // Paused state is visible from a separate process/store read.
    let status = fx.json(&fx.run(&[
        "workflow",
        "status",
        run_id,
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(status["status"], "paused");
    assert_eq!(status["current_step"], "ask");
    assert_eq!(
        status["completed_steps"],
        serde_json::json!(["greet", "scale"])
    );

    // Resuming passes the handoff object as the step output; values stay
    // strings so numeric-looking replies still work in templates.
    let resumed = fx.json(&fx.run(&[
        "workflow",
        "resume",
        run_id,
        "--input",
        "answer=42",
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(resumed["status"], "completed");
    assert_eq!(
        resumed["outputs"]["ask"],
        serde_json::json!({ "answer": "42" })
    );
    assert_eq!(resumed["outputs"]["finish"]["echo"], "42");

    let final_status = fx.json(&fx.run(&[
        "workflow",
        "status",
        run_id,
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(final_status["status"], "completed");
    assert_eq!(final_status["current_step"], Value::Null);
    assert_eq!(final_status["steps"]["finish"]["status"], "completed");
    assert_eq!(final_status["step_count"], 4);
}

#[test]
fn workflow_run_executes_agent_run_with_mock_provider() {
    let fx = Fixture::new_mock("agent-run");
    let agent = fx.json_file(
        "agents/worker.json",
        &serde_json::from_str::<Value>(AGENT_WORKER).unwrap(),
    );
    let manifest = fx.file("workflow.json", AGENT_RUN_MANIFEST);
    let store = fx.store("store");
    let agents = fx.dir.join("agents");

    let summary = fx.json(&fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--input",
        "message=hello",
        "--agents-dir",
        agents.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["failed_step"], Value::Null);
    // The sub-run output is the stable projection, not the raw runtime object.
    assert_eq!(
        summary["outputs"]["think"]["answer"],
        json!("mock response: hello")
    );
    assert_eq!(summary["outputs"]["think"]["provider"], json!("mock"));
    assert_eq!(summary["outputs"]["think"]["model"], json!("mock-1"));
    assert!(
        summary["outputs"]["think"].get("run_id").is_none(),
        "sub-run id leaked into step output: {}",
        summary["outputs"]["think"]
    );
    // The agent output feeds the next step through templates.
    assert_eq!(
        summary["outputs"]["echo"]["echo"],
        json!("mock response: hello")
    );
    assert!(agent.exists());
}

#[test]
fn workflow_agent_run_approval_allow_runs_and_projects_output() {
    let fx = Fixture::new_mock("agent-approval-allow");
    fx.json_file(
        "agents/worker.json",
        &serde_json::from_str::<Value>(AGENT_WORKER).unwrap(),
    );
    let manifest = fx.file("workflow.json", AGENT_APPROVAL_MANIFEST);
    let store = fx.store("store");
    let agents = fx.dir.join("agents");

    let output = fx.run_with_stdin(
        &[
            "workflow",
            "run",
            manifest.to_str().unwrap(),
            "--input",
            "message=hello",
            "--agents-dir",
            agents.to_str().unwrap(),
            "--store",
            store.to_str().unwrap(),
        ],
        "y\n",
    );
    let summary = fx.json(&output);
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["failed_step"], Value::Null);
    assert_eq!(
        summary["outputs"]["think"]["answer"],
        json!("mock response: hello")
    );
    assert_eq!(summary["outputs"]["think"]["provider"], json!("mock"));
    assert_eq!(summary["outputs"]["think"]["model"], json!("mock-1"));
    assert!(
        summary["outputs"]["think"].get("run_id").is_none(),
        "sub-run id leaked into step output: {}",
        summary["outputs"]["think"]
    );
    assert_eq!(
        summary["outputs"]["echo"]["echo"],
        json!("mock response: hello")
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("agent.run"),
        "prompt missing action: {stderr}"
    );
    assert!(
        stderr.contains("Run agent for hello"),
        "prompt missing templated detail: {stderr}"
    );
    assert!(
        stderr.contains("Approve?"),
        "prompt missing question: {stderr}"
    );
}

#[test]
fn workflow_agent_run_approval_no_input_denies_without_running_agent() {
    let fx = Fixture::new_mock("agent-approval-no-input");
    fx.json_file(
        "agents/worker.json",
        &serde_json::from_str::<Value>(AGENT_WORKER).unwrap(),
    );
    let manifest = fx.file("workflow.json", AGENT_APPROVAL_MANIFEST);
    let store = fx.store("store");
    let agents = fx.dir.join("agents");

    // An empty piped stdin reaches EOF immediately: fail closed, never run the
    // agent, and never fabricate output for the later template.
    let output = fx.run_with_stdin(
        &[
            "workflow",
            "run",
            manifest.to_str().unwrap(),
            "--input",
            "message=hello",
            "--agents-dir",
            agents.to_str().unwrap(),
            "--store",
            store.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(output.status.code(), Some(2));
    let summary: Value = serde_json::from_slice(&output.stdout).expect("stdout JSON");
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["failed_step"], "think");
    assert_eq!(summary["error_class"], "approval_denied");
    assert!(summary["error"]
        .as_str()
        .unwrap()
        .contains("approval denied"));
    assert!(summary["outputs"].get("think").is_none());
    assert!(summary["outputs"].get("echo").is_none());

    let status = fx.json(&fx.run(&[
        "workflow",
        "status",
        summary["run_id"].as_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(status["status"], "failed");
    assert_eq!(status["steps"]["think"]["status"], "denied");
    assert_eq!(status["steps"]["think"]["attempt"], 1);
    assert_eq!(status["steps"]["echo"], Value::Null);
}

/// Cross-process cancellation: a second CLI process cancels a run that is
/// blocked on an approval in the first process. The first process must stop,
/// the durable state must stay `cancelled`, and the agent must not run.
#[test]
fn workflow_cancel_from_other_process_while_approval_pending() {
    let fx = Fixture::new_mock("agent-approval-remote-cancel");
    fx.json_file(
        "agents/worker.json",
        &serde_json::from_str::<Value>(AGENT_WORKER).unwrap(),
    );
    let manifest = fx.file("workflow.json", AGENT_APPROVAL_MANIFEST);
    let store = fx.store("store");
    let agents = fx.dir.join("agents");

    // Keep stdin open: the approval must stay pending instead of EOF-denying.
    let child = Command::new(env!("CARGO_BIN_EXE_rawmate"))
        .arg("--config")
        .arg(fx.dir.join("rawmate.toml"))
        .args([
            "workflow",
            "run",
            manifest.to_str().unwrap(),
            "--input",
            "message=hello",
            "--agents-dir",
            agents.to_str().unwrap(),
            "--store",
            store.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn workflow run");

    let run_id = wait_for_waiting_approval(&store, Duration::from_secs(20));

    let cancel = fx.run(&[
        "workflow",
        "cancel",
        &run_id,
        "--store",
        store.to_str().unwrap(),
    ]);
    assert!(
        cancel.status.success(),
        "cancel failed: {}",
        String::from_utf8_lossy(&cancel.stderr)
    );
    let cancel_json: Value = serde_json::from_slice(&cancel.stdout).expect("cancel stdout is JSON");
    assert_eq!(cancel_json["cancelled"], true, "{cancel_json}");
    assert_eq!(cancel_json["status"], "cancelled", "{cancel_json}");

    let output = child.wait_with_output().expect("workflow run exits");
    let summary: Value = serde_json::from_slice(&output.stdout).expect("run stdout is JSON");
    assert_eq!(summary["status"], "cancelled", "{summary}");
    assert!(
        summary["outputs"].get("think").is_none(),
        "agent must not run after a remote cancel: {summary}"
    );
    assert!(
        summary["outputs"].get("echo").is_none(),
        "later steps must not run after a remote cancel: {summary}"
    );

    let status = fx.json(&fx.run(&[
        "workflow",
        "status",
        &run_id,
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(status["status"], "cancelled");
    assert_eq!(status["error_class"], "cancelled");
    assert_eq!(status["steps"]["think"]["status"], "failed");
    assert!(
        status["steps"]["think"]["error"]
            .as_str()
            .unwrap()
            .contains("cancelled"),
        "unexpected approval error: {}",
        status["steps"]["think"]["error"]
    );
    assert_eq!(status["steps"]["echo"], Value::Null);
}

/// Poll the JSON workflow store from another process until a run is durable in
/// `waiting_approval`; return its run id (the store file name).
fn wait_for_waiting_approval(store: &PathBuf, timeout: Duration) -> String {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(entries) = std::fs::read_dir(store) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                if value["run"]["status"] == "waiting_approval" {
                    return path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .expect("run id")
                        .to_string();
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for a waiting_approval run in {store:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn workflow_run_resolves_agent_from_custom_agents_dir() {
    let fx = Fixture::new_mock("agent-dir");
    let agents = fx.dir.join("custom-agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(agents.join("worker.json"), AGENT_WORKER).unwrap();
    let manifest = fx.file("workflow.json", AGENT_RUN_MANIFEST);
    let store = fx.store("store");

    let summary = fx.json(&fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--input",
        "message=from-custom-dir",
        "--agents-dir",
        agents.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(summary["status"], "completed");
    assert_eq!(
        summary["outputs"]["think"]["answer"],
        json!("mock response: from-custom-dir")
    );
}

#[test]
fn workflow_resume_executes_agent_step_after_handoff() {
    let fx = Fixture::new_mock("agent-resume");
    fx.json_file(
        "agents/worker.json",
        &serde_json::from_str::<Value>(AGENT_WORKER).unwrap(),
    );
    let manifest = fx.file("workflow.json", AGENT_THEN_HANDOFF_MANIFEST);
    let store = fx.store("store");
    let agents = fx.dir.join("agents");

    let paused = fx.json(&fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--input",
        "message=resume-me",
        "--agents-dir",
        agents.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(paused["status"], "paused");
    assert_eq!(paused["pause"]["step_id"], "ask");

    // The resume path builds the same engine wiring, so the agent step that
    // comes after the handoff runs with the mock provider.
    let resumed = fx.json(&fx.run(&[
        "workflow",
        "resume",
        paused["run_id"].as_str().unwrap(),
        "--input",
        "answer=go",
        "--agents-dir",
        agents.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(resumed["status"], "completed");
    assert_eq!(
        resumed["outputs"]["think"]["answer"],
        json!("mock response: resume-me")
    );
    assert_eq!(
        resumed["outputs"]["echo"]["echo"],
        json!("mock response: resume-me")
    );
}

#[test]
fn workflow_run_refuses_when_no_provider_is_configured() {
    // Production-shaped config: no [providers.*] section, so the default
    // openai-compatible provider has no backend. The runner must refuse with a
    // clear configuration error instead of fabricating an agent output.
    let fx = Fixture::new("no-provider");
    fx.json_file(
        "agents/worker.json",
        &serde_json::from_str::<Value>(AGENT_WORKER).unwrap(),
    );
    let manifest = fx.file("workflow.json", AGENT_RUN_MANIFEST);
    let store = fx.store("store");

    let output = fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--input",
        "message=hi",
        "--agents-dir",
        fx.dir.join("agents").to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2));
    let summary: Value = serde_json::from_slice(&output.stdout).expect("stdout JSON");
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["failed_step"], "think");
    assert_eq!(summary["error_class"], "validation");
    assert!(
        summary["error"]
            .as_str()
            .unwrap()
            .contains("provider 'openai-compatible' is not configured"),
        "error: {}",
        summary["error"]
    );
    assert!(summary["outputs"].get("think").is_none());
    assert!(summary["outputs"].get("after").is_none());
}

#[test]
fn workflow_run_rejects_unknown_agent_without_faking_output() {
    let fx = Fixture::new_mock("agent-missing");
    let manifest = fx.file("workflow.json", AGENT_RUN_MISSING_AGENT_MANIFEST);
    let store = fx.store("store");

    let output = fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--agents-dir",
        fx.dir.join("agents").to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: Value = serde_json::from_slice(&output.stdout).expect("stdout JSON");
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["failed_step"], "think");
    assert_eq!(summary["error_class"], "agent_not_found");
    assert!(
        summary["error"].as_str().unwrap().contains("not found"),
        "error: {}",
        summary["error"]
    );
    // No fabricated output: the failed agent step is absent and the run stopped.
    assert!(
        summary["outputs"].get("think").is_none(),
        "outputs: {}",
        summary["outputs"]
    );
    assert!(summary["outputs"].get("after").is_none());
}

#[test]
fn workflow_run_rejects_unconfigured_provider_without_faking_output() {
    let fx = Fixture::new_mock("agent-bad-provider");
    let _agent = fx.json_file(
        "agents/broken.json",
        &serde_json::from_str::<Value>(AGENT_BROKEN_PROVIDER).unwrap(),
    );
    let manifest = fx.file("workflow.json", AGENT_RUN_BAD_PROVIDER_MANIFEST);
    let store = fx.store("store");

    let output = fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--agents-dir",
        fx.dir.join("agents").to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: Value = serde_json::from_slice(&output.stdout).expect("stdout JSON");
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["failed_step"], "think");
    // A missing provider is a configuration error, not a transient failure:
    // it must not be retried or reported as success.
    assert_eq!(summary["error_class"], "validation");
    assert!(
        summary["error"]
            .as_str()
            .unwrap()
            .contains("not configured"),
        "error: {}",
        summary["error"]
    );
    assert!(summary["outputs"].get("think").is_none());
    assert!(summary["outputs"].get("after").is_none());
}

#[test]
fn workflow_approval_allow_completes_and_prompts_with_action_and_detail() {
    let fx = Fixture::new("approval-allow");
    let manifest = fx.file("workflow.json", APPROVAL_MANIFEST);
    let store = fx.store("store");

    let output = fx.run_with_stdin(
        &[
            "workflow",
            "run",
            manifest.to_str().unwrap(),
            "--input",
            "id=cust-1",
            "--input",
            "customer=Acme",
            "--store",
            store.to_str().unwrap(),
        ],
        "y\n",
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["outputs"]["guard"]["echo"], json!("before"));
    assert_eq!(summary["outputs"]["after"]["echo"], json!("after"));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("crm.delete"),
        "prompt missing action: {stderr}"
    );
    assert!(
        stderr.contains("Delete cust-1 for Acme"),
        "prompt missing templated detail: {stderr}"
    );
    assert!(
        stderr.contains("Approve?"),
        "prompt missing question: {stderr}"
    );
}

#[test]
fn workflow_approval_deny_fails_and_is_not_retried() {
    let fx = Fixture::new("approval-deny");
    let manifest = fx.file("workflow.json", APPROVAL_MANIFEST);
    let store = fx.store("store");

    let output = fx.run_with_stdin(
        &[
            "workflow",
            "run",
            manifest.to_str().unwrap(),
            "--input",
            "id=cust-1",
            "--input",
            "customer=Acme",
            "--store",
            store.to_str().unwrap(),
        ],
        "n\n",
    );
    assert_eq!(output.status.code(), Some(2));
    let summary: Value = serde_json::from_slice(&output.stdout).expect("stdout JSON");
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["failed_step"], "guard");
    assert_eq!(summary["error_class"], "approval_denied");
    assert!(summary["error"]
        .as_str()
        .unwrap()
        .contains("approval denied"));
    assert!(summary["outputs"].get("after").is_none());

    // The step recorded a single attempt (denied steps are not retried, even
    // when the manifest retries approval_denied) and the run stopped there.
    let status = fx.json(&fx.run(&[
        "workflow",
        "status",
        summary["run_id"].as_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]));
    assert_eq!(status["status"], "failed");
    assert_eq!(status["steps"]["guard"]["status"], "denied");
    assert_eq!(status["steps"]["guard"]["attempt"], 1);
    assert_eq!(status["steps"]["after"], Value::Null);
}

#[test]
fn workflow_yes_denies_all_approvals_without_prompting() {
    let fx = Fixture::new("approval-yes");
    let manifest = fx.file("workflow.json", APPROVAL_MANIFEST);
    let store = fx.store("store");

    let output = fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--input",
        "id=cust-1",
        "--input",
        "customer=Acme",
        "--yes",
        "--store",
        store.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(2));
    let summary: Value = serde_json::from_slice(&output.stdout).expect("stdout JSON");
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["failed_step"], "guard");
    assert_eq!(summary["error_class"], "approval_denied");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Approve?"),
        "--yes must deny non-interactively, not prompt: {stderr}"
    );
}

#[test]
fn workflow_approval_eof_no_input_denies_deterministically() {
    let fx = Fixture::new("approval-eof");
    let manifest = fx.file("workflow.json", APPROVAL_MANIFEST);
    let store = fx.store("store");

    // Closed/empty stdin => EOF on read_line => treated as denial.
    let output = fx.run_with_stdin(
        &[
            "workflow",
            "run",
            manifest.to_str().unwrap(),
            "--input",
            "id=cust-1",
            "--input",
            "customer=Acme",
            "--store",
            store.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(output.status.code(), Some(2));
    let summary: Value = serde_json::from_slice(&output.stdout).expect("stdout JSON");
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["failed_step"], "guard");
    assert_eq!(summary["error_class"], "approval_denied");
    assert!(summary["outputs"].get("after").is_none());
}

#[test]
fn workflow_validate_reports_structure_and_rejects_invalid_manifests() {
    let fx = Fixture::new("validate");
    let manifest = fx.file("workflow.json", HANDOFF_MANIFEST);

    let report = fx.json(&fx.run(&["workflow", "validate", manifest.to_str().unwrap()]));
    assert_eq!(report["valid"], true);
    assert_eq!(report["step_count"], 4);
    assert_eq!(
        report["execution_order"],
        serde_json::json!(["greet", "scale", "ask", "finish"])
    );
    assert_eq!(report["agent_runs"], serde_json::json!([]));
    assert_eq!(report["warnings"], serde_json::json!([]));

    let bad = fx.file("bad.json", BAD_MANIFEST);
    let output = fx.run(&["workflow", "validate", bad.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("duplicate step id"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn matching_rank_pages_are_stable_and_show_exclusions() {
    let fx = Fixture::new("matching");
    let snapshot = fx.file("snapshot.json", SNAPSHOT);
    let criteria = fx.file("criteria.json", CRITERIA);
    let snapshot_arg = snapshot.to_str().unwrap();
    let criteria_arg = criteria.to_str().unwrap();

    let page0 = fx.json(&fx.run(&[
        "matching",
        "rank",
        "--criteria",
        criteria_arg,
        "--snapshot",
        snapshot_arg,
        "--limit",
        "2",
        "--offset",
        "0",
    ]));
    assert_eq!(page0["total"], 3);
    assert_eq!(page0["eligible_total"], 2);
    assert_eq!(page0["excluded_total"], 1);
    assert_eq!(page0["count"], 2);
    assert_eq!(page0["has_more"], true);
    assert_eq!(page0["results"][0]["company_id"], "a");
    assert_eq!(page0["results"][1]["company_id"], "b");
    assert!(page0["results"][0]["score"].as_f64().unwrap() > 0.0);
    assert!(page0["results"][0]["exclusion_reasons"]
        .as_array()
        .unwrap()
        .is_empty());

    let page1 = fx.json(&fx.run(&[
        "matching",
        "rank",
        "--criteria",
        criteria_arg,
        "--snapshot",
        snapshot_arg,
        "--limit",
        "2",
        "--offset",
        "2",
    ]));
    assert_eq!(page1["count"], 1);
    assert_eq!(page1["has_more"], false);
    assert_eq!(page1["results"][0]["rank"], 3);
    assert_eq!(page1["results"][0]["company_id"], "c");
    assert_eq!(page1["results"][0]["excluded"], true);
    assert!(
        page1["results"][0]["exclusion_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason.as_str().unwrap().contains("country")),
        "exclusion reasons missing: {}",
        page1["results"][0]["exclusion_reasons"]
    );

    let all_output = fx.run(&[
        "matching",
        "rank",
        "--criteria",
        criteria_arg,
        "--snapshot",
        snapshot_arg,
        "--all",
    ]);
    let all: Value = serde_json::from_slice(&all_output.stdout).unwrap();
    assert_eq!(all["count"], 3);
    assert_eq!(all["results"][2]["rank"], 3);
    assert_eq!(all["results"][2]["excluded"], true);

    // Deterministic: byte-identical output on a repeat invocation.
    let again = fx.run(&[
        "matching",
        "rank",
        "--criteria",
        criteria_arg,
        "--snapshot",
        snapshot_arg,
        "--all",
    ]);
    assert_eq!(all_output.stdout, again.stdout);
}

#[test]
fn matching_rank_falls_back_to_env_snapshot_and_errors_without_one() {
    let fx = Fixture::new("matching-env");
    let snapshot = fx.file("snapshot.json", SNAPSHOT);
    let criteria = fx.file("criteria.json", CRITERIA);

    let via_env = Command::new(env!("CARGO_BIN_EXE_rawmate"))
        .arg("--config")
        .arg(fx.dir.join("rawmate.toml"))
        .args([
            "matching",
            "rank",
            "--criteria",
            criteria.to_str().unwrap(),
            "--limit",
            "1",
        ])
        .env("RAWMATE_DIRECTORY_SNAPSHOT", &snapshot)
        .output()
        .unwrap();
    assert!(
        via_env.status.success(),
        "{}",
        String::from_utf8_lossy(&via_env.stderr)
    );
    let output: Value = serde_json::from_slice(&via_env.stdout).unwrap();
    assert_eq!(output["snapshot_path"], snapshot.to_str().unwrap());
    assert_eq!(output["count"], 1);

    let no_snapshot = fx.run(&["matching", "rank", "--criteria", criteria.to_str().unwrap()]);
    assert_eq!(no_snapshot.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&no_snapshot.stderr).contains("no directory snapshot"));
}

#[test]
fn matching_rank_rejects_missing_snapshot_and_bad_criteria() {
    let fx = Fixture::new("matching-errors");
    let criteria = fx.file("criteria.json", CRITERIA);

    let missing = fx.run(&[
        "matching",
        "rank",
        "--criteria",
        criteria.to_str().unwrap(),
        "--snapshot",
        fx.dir.join("nope.json").to_str().unwrap(),
    ]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("snapshot not found"));

    let bad = fx.file("bad-criteria.json", "{ not json");
    let snapshot = fx.file("snapshot.json", SNAPSHOT);
    let output = fx.run(&[
        "matching",
        "rank",
        "--criteria",
        bad.to_str().unwrap(),
        "--snapshot",
        snapshot.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("not valid JSON"));
}

#[test]
fn workflow_status_reports_unknown_run_and_missing_inputs_clearly() {
    let fx = Fixture::new("errors");
    let manifest = fx.file("workflow.json", HANDOFF_MANIFEST);
    let store = fx.store("store");

    let unknown = fx.run(&[
        "workflow",
        "status",
        "does-not-exist",
        "--store",
        store.to_str().unwrap(),
    ]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("not found"));

    let missing_input = fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]);
    assert_eq!(missing_input.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_input.stderr).contains("missing required input 'label'")
    );

    let malformed = fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--input",
        "label",
        "--store",
        store.to_str().unwrap(),
    ]);
    assert_eq!(malformed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&malformed.stderr).contains("KEY=VALUE"));

    // Resuming a paused handoff without a response is refused, not defaulted.
    let paused = fx.json(&fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--input",
        "label=x",
        "--store",
        store.to_str().unwrap(),
    ]));
    let paused_id = paused["run_id"].as_str().unwrap();
    let resume_without_input = fx.run(&[
        "workflow",
        "resume",
        paused_id,
        "--store",
        store.to_str().unwrap(),
    ]);
    assert_eq!(resume_without_input.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&resume_without_input.stderr)
        .contains("paused at handoff step 'ask'"));
}

#[test]
fn workflow_validate_reports_cyclic_dag_invalid() {
    let fx = Fixture::new("cycle");
    let manifest = fx.file(
        "cycle.json",
        r#"{
          "schema_version": "0.1.0",
          "id": "e2e/cycle",
          "steps": [
            {"id": "a", "kind": "delay", "duration_secs": 0, "after": ["b"]},
            {"id": "b", "kind": "delay", "duration_secs": 0, "after": ["a"]}
          ]
        }"#,
    );

    let output = fx.run(&["workflow", "validate", manifest.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("cycle"));
}
