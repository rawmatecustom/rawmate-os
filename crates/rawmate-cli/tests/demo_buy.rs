//! End-to-end tests for the deterministic offline mock purchase:
//! `rawmate demo buy`.
//!
//! Each test runs the real binary against a small fixture snapshot with a clean
//! temporary HOME, so the run exercises the directory/approval/emit tools and
//! the local event store without any network access. A separate smoke test uses
//! the repository's 30,418-company snapshot when it is present.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

fn temp_dir(tag: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path =
        std::env::temp_dir().join(format!("rawmate-demo-{tag}-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

struct Firm<'a> {
    id: &'a str,
    name: &'a str,
    slug: &'a str,
    country: &'a str,
    category: &'a str,
    products: &'a [&'a str],
    verified: bool,
    company_type: &'a str,
}

fn company(firm: &Firm<'_>) -> Value {
    serde_json::json!({
        "id": firm.id,
        "slug": firm.slug,
        "company_name": firm.name,
        "company_type": firm.company_type,
        "location": "Testville, TS",
        "country": firm.country,
        "categories": [firm.category],
        "products": firm.products,
        "website": format!("https://{}.example.com", firm.slug),
        "verified": firm.verified,
        "rating": null,
        "rating_count": 0,
        "source": "test-fixture",
    })
}

fn supplier(
    id: &str,
    name: &str,
    slug: &str,
    category: &str,
    products: &[&str],
    verified: bool,
) -> Value {
    company(&Firm {
        id,
        name,
        slug,
        country: "US",
        category,
        products,
        verified,
        company_type: "supplier",
    })
}

fn buyer(id: &str, name: &str, slug: &str, category: &str) -> Value {
    company(&Firm {
        id,
        name,
        slug,
        country: "US",
        category,
        products: &["Operating"],
        verified: true,
        company_type: "buyer",
    })
}

fn write_snapshot(dir: &Path) -> PathBuf {
    let snapshot = serde_json::json!({
        "version": 1,
        "generated_at": "2026-12-15T17:45:28.499Z",
        "companies": [
            // Three suppliers match the demo query; one is unverified.
            supplier(
                "11111111-1111-4111-8111-111111111111",
                "Alpha Hotel Soap",
                "alpha-hotel-soap",
                "hotel soap toiletries",
                &["Hotel Soap", "Shampoo"],
                true,
            ),
            supplier(
                "22222222-2222-4222-8222-222222222222",
                "Beta Toiletries",
                "beta-toiletries",
                "hotel soap toiletries",
                &["Toiletries"],
                false,
            ),
            supplier(
                "33333333-3333-4333-8333-333333333333",
                "Gamma Bath Products",
                "gamma-bath-products",
                "hotel soap toiletries",
                &["Bath Body"],
                true,
            ),
            // A buyer with matching categories must be filtered from the shortlist.
            buyer(
                "55555555-5555-4555-8555-555555555555",
                "Echo Hotel Group",
                "echo-hotel-group",
                "hotel soap toiletries",
            ),
            // An unrelated packaging company must not enter the shortlist.
            supplier(
                "44444444-4444-4444-8444-444444444444",
                "Delta Packaging",
                "delta-packaging",
                "industrial packaging",
                &["Boxes", "Stretch Film"],
                true,
            ),
        ],
    });
    let path = dir.join("directory-snapshot.json");
    std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    path
}

fn clean_env(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("RAWMATE_DIRECTORY_SNAPSHOT")
        .env_remove("RAWMATE_RUNTIME_DB_PATH")
        .env_remove("RAWMATE_DIRECTORY_API_BASE_URL")
        .env_remove("RAWMATE_DIRECTORY_TOKEN_ENV")
        .env_remove("RAWMATE_NETWORK_API_BASE_URL")
        .env_remove("RAWMATE_TOKEN_ENV")
        .env_remove("RAWMATE_ADMIN_TOKEN");
}

fn run_demo(snapshot: &Path, home: &Path, decision: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rawmate"));
    cmd.args(["demo", "buy", "--snapshot"])
        .arg(snapshot)
        .args(["--decision", decision, "--json"])
        .stdin(Stdio::null());
    clean_env(&mut cmd, home);
    cmd.output().expect("failed to run rawmate demo buy")
}

fn run_demo_with_stdin(snapshot: &Path, home: &Path, input: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rawmate"));
    cmd.args(["demo", "buy", "--snapshot"])
        .arg(snapshot)
        .args(["--decision", "prompt", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    clean_env(&mut cmd, home);
    let mut child = cmd.spawn().expect("failed to spawn rawmate demo buy");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write approval stdin");
    child.wait_with_output().expect("wait for rawmate demo buy")
}

fn parse_stdio(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("demo output is JSON on stdout")
}

fn timeline_events(report: &Value) -> Vec<&str> {
    report["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["event"].as_str().unwrap())
        .collect()
}

#[test]
fn approve_run_completes_the_mock_purchase() {
    let root = temp_dir("approve");
    let snapshot = write_snapshot(&root);
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let output = run_demo(&snapshot, &home, "approve");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = parse_stdio(&output);

    assert_eq!(report["status"], "completed");
    assert_eq!(report["exit_code"], 0);
    assert_eq!(report["mock"], true);
    assert_eq!(report["mode"], "mock");
    assert_eq!(report["providers"], "none");
    assert_eq!(report["llm"], "not used (scripted mock workflow)");
    assert!(report["external_calls"].as_array().unwrap().is_empty());
    assert_eq!(report["snapshot"]["companies"].as_u64().unwrap(), 5);
    assert_eq!(report["quotes"].as_array().unwrap().len(), 3);

    // The shortlist is suppliers only: the buyer and the packaging firm are absent.
    let quoted: Vec<&str> = report["quotes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|quote| quote["supplier_id"].as_str().unwrap())
        .collect();
    assert!(!quoted.contains(&"55555555-5555-4555-8555-555555555555"));
    assert!(!quoted.contains(&"44444444-4444-4444-8444-444444444444"));

    // Award rule: lowest total among verified suppliers.
    let quotes = report["quotes"].as_array().unwrap();
    let verified_min = quotes
        .iter()
        .filter(|quote| quote["verified"] == true)
        .map(|quote| quote["total_cents"].as_u64().unwrap())
        .min()
        .expect("at least one verified quote");
    assert_eq!(report["award"]["status"], "approved");
    assert_eq!(report["award"]["total_cents"], verified_min);
    assert_eq!(
        report["award"]["supplier_id"],
        report["order"]["supplier_id"]
    );

    // Approval gate happened before the order and recorded the decision.
    assert_eq!(report["approval"]["decision"], "approved");
    assert_eq!(report["approval"]["gate"], "scripted:approve");
    assert_eq!(
        report["approval"]["amount_cents"],
        report["award"]["total_cents"]
    );
    assert_eq!(report["approval"]["threshold_cents"], 1_000_000);

    // Order, delivery, return, and refund are consistent.
    assert_eq!(report["order"]["status"], "created");
    assert_eq!(
        report["order"]["total_cents"],
        report["award"]["total_cents"]
    );
    assert_eq!(report["delivery"]["status"], "delivered");
    assert_eq!(report["delivery"]["order_id"], report["order"]["order_id"]);
    assert_eq!(report["refund"]["status"], "processed");
    assert_eq!(report["refund"]["return_id"], report["return"]["return_id"]);
    assert_eq!(report["refund"]["rma"], report["return"]["rma"]);
    let line_unit_cents = report["order"]["line_items"][0]["unit_cents"]
        .as_u64()
        .expect("order line unit price");
    assert_eq!(
        report["refund"]["amount_cents"],
        500 * line_unit_cents,
        "refund must cover 500 units at the awarded unit price"
    );

    // Totals reconcile.
    assert_eq!(
        report["totals"]["awarded_cents"],
        report["award"]["total_cents"]
    );
    assert_eq!(
        report["totals"]["refunded_cents"],
        report["refund"]["amount_cents"]
    );
    assert_eq!(
        report["totals"]["net_cents"],
        report["award"]["total_cents"].as_u64().unwrap()
            - report["refund"]["amount_cents"].as_u64().unwrap()
    );

    // The timeline shows the full walk, including the gate and the return/refund.
    let events = timeline_events(&report);
    for expected in [
        "demo.started",
        "directory.search",
        "supplier.profile",
        "quote.created",
        "award.pending_approval",
        "approval.requested",
        "approval.approved",
        "order.created",
        "order.delivered",
        "return.requested",
        "refund.processed",
        "demo.completed",
    ] {
        assert!(
            events.contains(&expected),
            "missing timeline event {expected}"
        );
    }
    let approval_index = events
        .iter()
        .position(|event| *event == "approval.requested")
        .unwrap();
    let order_index = events
        .iter()
        .position(|event| *event == "order.created")
        .unwrap();
    assert!(approval_index < order_index);
}

#[test]
fn deny_run_stops_before_order_and_exits_nonzero() {
    let root = temp_dir("deny");
    let snapshot = write_snapshot(&root);
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let output = run_demo(&snapshot, &home, "deny");
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = parse_stdio(&output);

    assert_eq!(report["status"], "approval_denied");
    assert_eq!(report["exit_code"], 2);
    assert_eq!(report["approval"]["decision"], "denied");
    assert_eq!(report["approval"]["gate"], "scripted:deny");
    assert_eq!(report["award"]["status"], "rejected");
    assert!(
        report["order"].is_null(),
        "denied run must not create an order"
    );
    assert!(report["delivery"].is_null());
    assert!(report["refund"].is_null());
    assert_eq!(report["totals"]["awarded_cents"], 0);
    assert_eq!(report["totals"]["net_cents"], 0);

    let events = timeline_events(&report);
    assert!(events.contains(&"approval.denied"));
    assert!(events.contains(&"award.rejected"));
    assert!(events.contains(&"demo.aborted"));
    assert!(!events.contains(&"order.created"));
    assert!(!events.contains(&"refund.processed"));
}

#[test]
fn repeat_runs_are_deterministic() {
    let root = temp_dir("deterministic");
    let snapshot = write_snapshot(&root);

    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    std::fs::create_dir_all(&home_a).unwrap();
    std::fs::create_dir_all(&home_b).unwrap();

    let first = run_demo(&snapshot, &home_a, "approve");
    let second = run_demo(&snapshot, &home_b, "approve");
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    let first_report: Value = serde_json::from_slice(&first.stdout).unwrap();
    let second_report: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(
        first_report, second_report,
        "same inputs must produce identical JSON"
    );
}

#[test]
fn prompt_gate_accepts_stdin_yes() {
    let root = temp_dir("prompt-yes");
    let snapshot = write_snapshot(&root);
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let output = run_demo_with_stdin(&snapshot, &home, "y\n");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = parse_stdio(&output);
    assert_eq!(report["status"], "completed");
    assert_eq!(report["approval"]["decision"], "approved");
    assert_eq!(report["approval"]["gate"], "interactive:cli");
    assert_eq!(report["order"]["status"], "created");
}

#[test]
fn prompt_gate_denies_on_stdin_no() {
    let root = temp_dir("prompt-no");
    let snapshot = write_snapshot(&root);
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let output = run_demo_with_stdin(&snapshot, &home, "n\n");
    assert_eq!(output.status.code(), Some(2));
    let report = parse_stdio(&output);
    assert_eq!(report["status"], "approval_denied");
    assert_eq!(report["approval"]["decision"], "denied");
    assert_eq!(report["approval"]["gate"], "interactive:cli");
    assert!(report["order"].is_null());
}

/// Smoke test against the real 30,418-company snapshot when present (the file
/// is gitignored and supplied locally, so this test skips in clean checkouts).
#[test]
fn real_snapshot_smoke() {
    let snapshot =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/directory-snapshot.json.gz");
    if !snapshot.is_file() {
        println!(
            "skipping real_snapshot_smoke: {} not present (gitignored fixture)",
            snapshot.display()
        );
        return;
    }

    let root = temp_dir("real");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let output = run_demo(&snapshot, &home, "approve");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = parse_stdio(&output);
    assert_eq!(report["status"], "completed");
    assert_eq!(report["snapshot"]["companies"].as_u64().unwrap(), 30_418);
    assert_eq!(report["quotes"].as_array().unwrap().len(), 3);
    assert_eq!(report["award"]["status"], "approved");
    assert_eq!(report["delivery"]["status"], "delivered");
    assert_eq!(report["refund"]["status"], "processed");
}
