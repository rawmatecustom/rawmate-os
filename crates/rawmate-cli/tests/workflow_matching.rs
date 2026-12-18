//! End-to-end tests for the new `workflow` and `matching` CLI surface.
//!
//! These drive the real binary (clap wiring, JSON output, exit codes, on-disk
//! store) rather than internal functions, so a change to a flag name or an
//! output shape fails here.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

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

const AGENT_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "e2e/agent",
  "steps": [
    { "id": "think", "kind": "agent_run", "agent": "buyer-discovery", "input": { "message": "hi" } },
    { "id": "echo", "kind": "tool_call", "tool": "echo", "args": { "text": "x" } }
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
fn workflow_run_refuses_agent_run_and_names_the_step() {
    let fx = Fixture::new("agent");
    let manifest = fx.file("agent.json", AGENT_MANIFEST);
    let store = fx.store("store");

    let output = fx.run(&[
        "workflow",
        "run",
        manifest.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("agent_run"), "{stderr}");
    assert!(stderr.contains("'think'"), "{stderr}");
    assert!(stderr.contains("no agent runner"), "{stderr}");
    // Nothing was persisted: no fake run/step output.
    assert!(
        !store.exists(),
        "store should not be created before the refusal"
    );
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
    assert!(String::from_utf8_lossy(&output.stderr).contains("duplicate step id"));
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
