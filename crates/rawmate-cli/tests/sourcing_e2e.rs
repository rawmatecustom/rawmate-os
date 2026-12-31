//! End-to-end sourcing chain test — the exact tool sequence the
//! `buyer-sourcing` agent performs, driven through the REAL tools
//! (`default_tools`) against mock servers only:
//!
//!   directory_search → data_catalog_search → data_call →
//!   company_enrich_batch → send_email
//!
//! Mock servers (all on 127.0.0.1 ephemeral ports, zero external network):
//!   * axum mock treg API — catalog search, org balance, and every `/call/*`
//!     endpoint the enrichment pipeline uses. Records every request
//!     (method, path, query, headers minus the token, body) for assertions.
//!   * minimal tokio SMTP server — greeting/EHLO/MAIL/RCPT/DATA/QUIT,
//!     captures the DATA payload for content assertions.
//!
//! The second test proves the approval gate is a hard stop: with a denying
//! gate, every spend/send tool returns `{approved:false}` and NEITHER mock
//! server sees a single new request.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    extract::{Request, State},
    response::IntoResponse,
    routing::any,
    Json, Router,
};
use rawmate_agent_sdk::{ApprovalGate, Tool, ToolContext};
use rawmate_directory::DirectoryIndex;
use rawmate_memory::Memory;
use rawmate_runtime::MemoryEventSink;
use rawmate_tools::default_tools;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Recorded requests + mock treg server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    query: Option<String>,
    /// `x-treg-token` is lifted out into `token`; everything else stays here.
    token: Option<String>,
    headers: Vec<(String, String)>,
    body: String,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Default)]
struct TregMock {
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    /// Monotonic counter for unique `X-Treg-Call-Id` values.
    call_seq: Arc<std::sync::atomic::AtomicUsize>,
}

impl TregMock {
    fn count_matching(&self, pred: impl Fn(&RecordedRequest) -> bool) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| pred(r))
            .count()
    }

    fn snapshot(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn canned_company_profile(body: &Value) -> Value {
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Co")
        .to_string();
    let domain = body
        .get("domain")
        .and_then(|v| v.as_str())
        .unwrap_or("acme.example")
        .to_string();
    json!({
        "output": {
            "name": name,
            "domain": domain,
            "description": "Regional hotel amenities supplier (e2e fixture).",
            "industry": "Hospitality Supplies",
            "employee_count": "51-200",
            "location": "Austin, TX, US",
            "phone": "+1-555-0100",
            "linkedin_url": "https://www.linkedin.com/company/acme",
            "founded_year": 2009,
            "technologies": ["SAP", "Salesforce"],
            "signals": [{"type": "hiring", "title": "Expanding sales team", "date": "2026-11-01"}]
        }
    })
}

fn canned_people() -> Value {
    json!({
        "data": [
            {
                "full_name": "Jane Doe",
                "headline": "Head of Procurement | Acme",
                "experiences": [{
                    "job_title": "Head of Procurement",
                    "company_linkedin_url": "https://www.linkedin.com/company/acme"
                }],
                "linkedin_url": "https://www.linkedin.com/in/jane-doe",
                "location": {"country_code": "US"}
            },
            {
                "full_name": "Bob Smith",
                "headline": "Sales Director | Acme",
                "experiences": [{
                    "job_title": "Sales Director",
                    "company_linkedin_url": "https://www.linkedin.com/company/acme"
                }],
                "linkedin_url": "https://www.linkedin.com/in/bob-smith",
                "location": {"country_code": "IN"}
            }
        ]
    })
}

fn canned_email_find(body: &Value) -> Value {
    // Distinct emails per person so dedup keeps both decision-makers.
    let email = match body.get("full_name").and_then(|v| v.as_str()) {
        Some("Jane Doe") => "jane.doe@acme.example",
        Some("Bob Smith") => "bob.smith@acme.example",
        _ => "unknown.person@acme.example",
    };
    json!({ "output": { "email": email } })
}

fn cost_headers(state: &TregMock, micro: i64) -> Vec<(String, String)> {
    let n = state
        .call_seq
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1;
    vec![
        ("X-Treg-Cost-Micro".to_string(), micro.to_string()),
        ("X-Treg-Call-Id".to_string(), format!("e2e-call-{n}")),
    ]
}

async fn treg_handler(State(state): State<TregMock>, req: Request) -> impl IntoResponse {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    let path = uri.path().to_string();
    let mut token = None;
    let mut hdrs = Vec::new();
    for (k, v) in headers.iter() {
        let name = k.as_str().to_string();
        let value = v.to_str().unwrap_or("").to_string();
        if name.eq_ignore_ascii_case("x-treg-token") {
            token = Some(value);
        } else {
            hdrs.push((name, value));
        }
    }
    let body_text = String::from_utf8_lossy(&body).to_string();
    let parsed_body: Value = serde_json::from_str(&body_text).unwrap_or(Value::Null);

    state.requests.lock().unwrap().push(RecordedRequest {
        method: method.as_str().to_string(),
        path: path.clone(),
        query: uri.query().map(str::to_string),
        token,
        headers: hdrs,
        body: body_text,
    });

    let (status, body_json, cost_micro) = if path == "/catalog/search" {
        (
            axum::http::StatusCode::OK,
            json!({
                "endpoints": [
                    {
                        "id": "blitzapi.people.search",
                        "name": "People Search",
                        "description": "Search people by title, company, or location",
                        "method": "POST",
                        "cost_usd": 0.02,
                        "price_unit": "per_call"
                    },
                    {
                        "id": "treg.web.search",
                        "name": "Web Search",
                        "description": "Web search returning ranked results",
                        "method": "GET",
                        "cost_usd": 0.005,
                        "price_unit": "per_call"
                    },
                    {
                        "id": "treg.companies.enrich",
                        "name": "Company Enrich",
                        "description": "Firmographic company profile",
                        "method": "POST",
                        "cost_usd": 0.12,
                        "price_unit": "per_call"
                    }
                ]
            }),
            0,
        )
    } else if path.starts_with("/orgs/") && path.ends_with("/balance") {
        (
            axum::http::StatusCode::OK,
            json!({ "balance_usd": 25.0 }),
            0,
        )
    } else if let Some(key) = path.strip_prefix("/call/") {
        let (status, body_json, cost) = match key {
            "treg.companies.enrich" => (
                axum::http::StatusCode::OK,
                canned_company_profile(&parsed_body),
                120_000,
            ),
            "blitzapi.people.employee-finder" => {
                (axum::http::StatusCode::OK, canned_people(), 80_000)
            }
            "treg.people.email.find" => (
                axum::http::StatusCode::OK,
                canned_email_find(&parsed_body),
                25_000,
            ),
            "treg.people.email.verify" => (
                axum::http::StatusCode::OK,
                json!({ "output": { "status": "valid" } }),
                10_000,
            ),
            "treg.web.search" => (
                axum::http::StatusCode::OK,
                json!({
                    "output": {
                        "results": [
                            {"title": "Hotel soap suppliers directory", "url": "https://example.com/dir"},
                            {"title": "Amenity sourcing guide", "url": "https://example.com/guide"}
                        ]
                    }
                }),
                5_000,
            ),
            _ => (
                axum::http::StatusCode::NOT_FOUND,
                json!({"error": "no_route", "endpoint": key}),
                0,
            ),
        };
        (status, body_json, cost)
    } else {
        (
            axum::http::StatusCode::NOT_FOUND,
            json!({"error": "no_route", "path": path}),
            0,
        )
    };

    let mut resp = (status, Json(body_json)).into_response();
    if cost_micro > 0 {
        for (k, v) in cost_headers(&state, cost_micro) {
            resp.headers_mut().insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(&v).unwrap(),
            );
        }
    }
    resp
}

async fn start_treg_mock() -> (String, TregMock) {
    let state = TregMock::default();
    let app = Router::new()
        .route("/catalog/search", any(treg_handler))
        .route("/orgs/{org}/balance", any(treg_handler))
        .route("/call/{*path}", any(treg_handler))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), state)
}

// ---------------------------------------------------------------------------
// Minimal SMTP mock — line-based, captures DATA payloads
// ---------------------------------------------------------------------------

async fn smtp_session(stream: tokio::net::TcpStream, captured: Arc<Mutex<Vec<String>>>) {
    let _ = tokio::time::timeout(Duration::from_secs(15), async move {
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        if write_half
            .write_all(b"220 mock-e2e ESMTP ready\r\n")
            .await
            .is_err()
        {
            return;
        }
        let mut in_data = false;
        let mut in_auth = false;
        let mut data = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break, // EOF or read error
                Ok(_) => {}
            }
            let trimmed = line.trim_end();
            // AUTH continuation: after `334 ` the client sends one line of
            // credentials (PLAIN initial response or LOGIN password chain —
            // we only advertise PLAIN so a single blob suffices).
            if in_auth {
                in_auth = false;
                let _ = write_half
                    .write_all(b"235 2.7.0 Authentication successful\r\n")
                    .await;
                continue;
            }
            if in_data {
                data.push_str(&line);
                if trimmed == "." {
                    captured.lock().unwrap().push(std::mem::take(&mut data));
                    in_data = false;
                    let _ = write_half.write_all(b"250 OK queued\r\n").await;
                }
                continue;
            }
            let verb = trimmed
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_uppercase();
            // AUTH with an initial response (`AUTH PLAIN <b64>`) succeeds
            // immediately; bare `AUTH PLAIN` gets a `334` challenge.
            if verb == "AUTH" {
                if trimmed.split_whitespace().count() > 1 {
                    let _ = write_half
                        .write_all(b"235 2.7.0 Authentication successful\r\n")
                        .await;
                } else {
                    in_auth = true;
                    let _ = write_half.write_all(b"334 \r\n").await;
                }
                continue;
            }
            let reply: &[u8] = match verb.as_str() {
                "EHLO" | "HELO" => b"250-mock-e2e greets you\r\n250-AUTH PLAIN\r\n250 OK\r\n",
                "DATA" => {
                    in_data = true;
                    data.clear();
                    b"354 End data with <CR><LF>.<CR><LF>\r\n"
                }
                "QUIT" => {
                    let _ = write_half.write_all(b"221 Bye\r\n").await;
                    break;
                }
                // MAIL, RCPT, RSET, NOOP, VRFY, anything else: accept.
                _ => b"250 OK\r\n",
            };
            if write_half.write_all(reply).await.is_err() {
                break;
            }
        }
    })
    .await;
}

async fn start_smtp_mock() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap = captured.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = cap.clone();
            tokio::spawn(smtp_session(stream, cap));
        }
    });
    (port, captured)
}

// ---------------------------------------------------------------------------
// Approval gate that records every request
// ---------------------------------------------------------------------------

struct RecordingGate {
    approve: bool,
    requests: Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl ApprovalGate for RecordingGate {
    async fn request(&self, action: &str, detail: &str) -> bool {
        self.requests
            .lock()
            .unwrap()
            .push((action.to_string(), detail.to_string()));
        self.approve
    }
}

// ---------------------------------------------------------------------------
// Harness: config + tools + context, mirroring how the CLI assembles them
// ---------------------------------------------------------------------------

struct Harness {
    tools: Vec<Arc<dyn Tool>>,
    ctx: ToolContext,
    memory: Arc<Memory>,
    gate: Arc<RecordingGate>,
    treg: TregMock,
    smtp_messages: Arc<Mutex<Vec<String>>>,
}

fn tool<'a>(tools: &'a [Arc<dyn Tool>], name: &str) -> &'a Arc<dyn Tool> {
    tools
        .iter()
        .find(|t| t.name() == name)
        .unwrap_or_else(|| panic!("tool '{name}' not registered"))
}

fn set_e2e_env() {
    std::env::set_var("RAWMATE_E2E_TREG_TOKEN", "e2e-treg-token");
    std::env::set_var("RAWMATE_E2E_TREG_ADMIN_TOKEN", "e2e-treg-admin-token");
    std::env::set_var("RAWMATE_E2E_SMTP_USER", "e2e-smtp-user");
    std::env::set_var("RAWMATE_E2E_SMTP_PASS", "e2e-smtp-pass");
}

fn write_snapshot(dir: &Path) -> PathBuf {
    let supplier = |id: &str, name: &str, slug: &str| {
        json!({
            "id": id,
            "slug": slug,
            "company_name": name,
            "company_type": "supplier",
            "location": "Austin, TX",
            "country": "US",
            "categories": ["hotel soap toiletries"],
            "products": ["Hotel Soap", "Shampoo"],
            "website": format!("https://{slug}.example.com"),
            "verified": true,
            "source": "e2e-fixture",
        })
    };
    let snapshot = json!({
        "version": 1,
        "generated_at": "2026-12-30T00:00:00Z",
        "companies": [
            supplier("11111111-1111-4111-8111-111111111111", "Alpha Hotel Soap", "alpha-hotel-soap"),
            supplier("22222222-2222-4222-8222-222222222222", "Beta Toiletries", "beta-toiletries"),
            supplier("33333333-3333-4333-8333-333333333333", "Gamma Bath", "gamma-bath"),
        ],
    });
    let path = dir.join("directory-snapshot.json");
    std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    path
}

async fn build_harness(approve: bool) -> Harness {
    set_e2e_env();
    let (treg_base, treg_mock) = start_treg_mock().await;
    let (smtp_port, smtp_messages) = start_smtp_mock().await;

    // Config — programmatic, same fields `[data_provider]`/`[outreach.email]`/
    // `[directory]` would produce from rawmate.toml.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("rawmate-sourcing-e2e-{nonce}"));
    std::fs::create_dir_all(&root).unwrap();
    let snapshot_path = write_snapshot(&root);

    let cfg = rawmate_config::Config {
        data_provider: rawmate_config::TregConfig {
            base_url: Some(treg_base),
            token_env: Some("RAWMATE_E2E_TREG_TOKEN".into()),
            admin_token_env: Some("RAWMATE_E2E_TREG_ADMIN_TOKEN".into()),
            org_id: Some("e2e-org".into()),
            daily_cap_usd: Some(2.0),
            job_ceiling_usd: Some(0.5),
            min_balance_usd: Some(1.0),
            ..Default::default()
        },
        outreach: rawmate_config::OutreachConfig {
            email: rawmate_config::OutreachEmailConfig {
                host: Some("127.0.0.1".into()),
                port: Some(smtp_port),
                user_env: Some("RAWMATE_E2E_SMTP_USER".into()),
                pass_env: Some("RAWMATE_E2E_SMTP_PASS".into()),
                from_addr: Some("agent@test.local".into()),
                security: Some("plain".into()),
            },
        },
        directory: rawmate_config::DirectoryConfig {
            snapshot_path: Some(snapshot_path.to_string_lossy().to_string()),
            ..Default::default()
        },
        ..Default::default()
    };

    // Same assembly path as the CLI: DirectoryIndex::load + TregClient::new
    // (TregSettings::from_config) + SmtpMailer::from_config + default_tools.
    let directory = Arc::new(DirectoryIndex::load(&snapshot_path).unwrap());
    let memory = Arc::new(Memory::in_memory().unwrap());
    let treg_client = Arc::new(rawmate_treg::TregClient::new(
        rawmate_treg::TregSettings::from_config(&cfg),
        memory.clone(),
        "e2e/buyer",
    ));
    let mailer = rawmate_tools::outreach::SmtpMailer::from_config(&cfg).map(Arc::new);
    assert!(mailer.is_some(), "outreach.email config must resolve");
    let mailbox = rawmate_tools::mailbox::MailboxClient::from_config(&cfg).map(Arc::new);
    let tools = default_tools(
        Some("e2e-install-1".into()),
        Some(directory),
        vec![],
        Some(treg_client),
        mailer,
        memory.clone(),
        mailbox,
    );

    let sink = Arc::new(MemoryEventSink::new(memory.clone()));
    let gate = Arc::new(RecordingGate {
        approve,
        requests: Mutex::new(Vec::new()),
    });
    let ctx = ToolContext {
        agent_id: "e2e/buyer".into(),
        agent_version: "0.1.0".into(),
        events: sink,
        approvals: gate.clone(),
        http: reqwest::Client::new(),
    };

    Harness {
        tools,
        ctx,
        memory,
        gate,
        treg: treg_mock,
        smtp_messages,
    }
}

// ---------------------------------------------------------------------------
// Assertions on recorded treg wire traffic
// ---------------------------------------------------------------------------

fn assert_call_headers(h: &Harness) {
    let calls = h.treg.snapshot();
    let call_reqs: Vec<&RecordedRequest> = calls
        .iter()
        .filter(|r| r.path.starts_with("/call/"))
        .collect();
    assert!(!call_reqs.is_empty(), "expected /call/* traffic");
    for r in &call_reqs {
        // Token sent on every call (value asserted once below).
        assert_eq!(r.token.as_deref(), Some("e2e-treg-token"), "{}", r.path);
        // Sanitised customer + feature tagging.
        let meta = r.header("x-treg-meta").expect("X-Treg-Meta missing");
        assert!(meta.contains("customer=e2e_buyer"), "meta: {meta}");
        assert!(meta.contains("feature="), "meta: {meta}");
        // Idempotency key always present.
        let idem = r
            .header("idempotency-key")
            .expect("Idempotency-Key missing");
        assert!(!idem.is_empty());
        // Per-call cost ceiling present, positive, and within the daily cap.
        let max_cost: f64 = r
            .header("x-treg-route-max-cost")
            .expect("X-Treg-Route-Max-Cost missing")
            .parse()
            .expect("max-cost not a number");
        assert!(max_cost > 0.0 && max_cost <= 2.0, "max_cost={max_cost}");
    }
    // The balance endpoint uses the admin token.
    let balance_reqs: Vec<&RecordedRequest> = calls
        .iter()
        .filter(|r| r.path.contains("/balance"))
        .collect();
    assert!(!balance_reqs.is_empty(), "expected balance reads");
    for r in balance_reqs {
        assert_eq!(
            r.token.as_deref(),
            Some("e2e-treg-admin-token"),
            "{}",
            r.path
        );
    }
}

fn event_types(h: &Harness) -> Vec<String> {
    h.memory
        .unsynced_events(100)
        .unwrap()
        .iter()
        .map(|e| e.event_type.clone())
        .collect()
}

// ---------------------------------------------------------------------------
// Test 1 — the full sourcing chain, approved
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sourcing_chain_end_to_end() {
    let h = build_harness(true).await;

    // (a) directory_search — local snapshot, no approval, no network.
    let out = tool(&h.tools, "directory_search")
        .execute(json!({"query": "hotel soap", "limit": 5}), &h.ctx)
        .await
        .unwrap();
    assert!(out["count"].as_u64().unwrap() >= 1, "{out}");
    assert_eq!(out["results"][0]["company_name"], "Alpha Hotel Soap");

    // (b) data_catalog_search — free discovery against the mock catalog.
    let out = tool(&h.tools, "data_catalog_search")
        .execute(json!({"query": "people search", "limit": 10}), &h.ctx)
        .await
        .unwrap();
    assert!(out["count"].as_u64().unwrap() >= 2, "{out}");
    let ids: Vec<&str> = out["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"blitzapi.people.search"), "{ids:?}");
    assert!(ids.contains(&"treg.web.search"), "{ids:?}");
    assert!(
        out["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["estimated_cost_usd"].as_f64().unwrap() > 0.0),
        "catalog endpoints must carry cost estimates"
    );

    // (c) data_call — generic paid call, approval-gated.
    let out = tool(&h.tools, "data_call")
        .execute(
            json!({
                "endpoint_id": "treg.web.search",
                "feature": "catalog_probe",
                "params": {"q": "hotel soap"},
                "max_cost_usd": 0.05
            }),
            &h.ctx,
        )
        .await
        .unwrap();
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["cost_micro"], 5_000);
    assert!(out["call_id"].as_str().unwrap().starts_with("e2e-call-"));
    assert_eq!(
        out["data"]["output"]["results"][0]["title"],
        "Hotel soap suppliers directory"
    );

    // (d) company_enrich_batch — two companies through the real pipeline.
    let out = tool(&h.tools, "company_enrich_batch")
        .execute(
            json!({
                "companies": [
                    {"name": "Acme Soap Co", "domain": "acme.example"},
                    {"name": "Beta Amenities", "domain": "beta.example"}
                ],
                "focus": "sourcing-e2e"
            }),
            &h.ctx,
        )
        .await
        .unwrap();
    assert_eq!(out["approved"], true, "{out}");
    assert_eq!(out["succeeded"], 2, "{out}");
    assert_eq!(out["failed"], 0, "{out}");
    // Per job: company 120000 + people 80000 + email_find 2x25000 + verify 2x10000.
    assert_eq!(out["total_cost_micro"], 540_000, "{out}");
    let results = out["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    for (i, company) in ["acme.example", "beta.example"].iter().enumerate() {
        assert_eq!(results[i]["ok"], true, "{results:?}");
        assert_eq!(results[i]["outcome"]["status"], "complete");
        assert_eq!(results[i]["outcome"]["input"]["domain"], *company);
        let dms = results[i]["outcome"]["decision_makers"].as_array().unwrap();
        assert_eq!(dms.len(), 2, "{dms:?}");
        // Both people got emails found AND verified.
        assert!(
            dms.iter()
                .all(|p| p["email_status"] == "verified" && p["email"].is_string()),
            "{dms:?}"
        );
    }
    // Pipeline stage order visible in the recorded wire calls.
    let paths: Vec<String> = h
        .treg
        .snapshot()
        .iter()
        .filter(|r| r.path.starts_with("/call/"))
        .map(|r| r.path.clone())
        .collect();
    for expected in [
        "/call/treg.companies.enrich",
        "/call/blitzapi.people.employee-finder",
        "/call/treg.people.email.find",
        "/call/treg.people.email.verify",
    ] {
        assert!(
            paths.iter().any(|p| p == expected),
            "missing {expected} in {paths:?}"
        );
    }
    // email.find bodies carried the person's LinkedIn URL; verify carried the email.
    let calls = h.treg.snapshot();
    // HTTP verbs: reads are GET, paid pipeline calls carry JSON bodies → POST.
    for p in [
        "/call/treg.companies.enrich",
        "/call/blitzapi.people.employee-finder",
        "/call/treg.people.email.find",
        "/call/treg.people.email.verify",
    ] {
        assert!(
            calls.iter().any(|r| r.path == p && r.method == "POST"),
            "{p} should be POST"
        );
    }
    assert!(calls
        .iter()
        .any(|r| r.path == "/call/treg.web.search" && r.method == "GET"));
    assert!(calls
        .iter()
        .any(|r| r.path == "/catalog/search" && r.method == "GET"));
    assert!(calls
        .iter()
        .any(|r| r.path.contains("/balance") && r.method == "GET"));
    // Query params flowed through on the GET calls.
    assert!(calls
        .iter()
        .any(|r| r.path == "/call/treg.web.search"
            && r.query.as_deref().unwrap_or("").contains("q=")));
    assert!(calls
        .iter()
        .any(|r| r.path == "/catalog/search" && r.query.as_deref().unwrap_or("").contains("q=")));
    let find_bodies: Vec<&str> = calls
        .iter()
        .filter(|r| r.path == "/call/treg.people.email.find")
        .map(|r| r.body.as_str())
        .collect();
    assert_eq!(find_bodies.len(), 4, "2 people x 2 companies");
    assert!(find_bodies.iter().all(|b| b.contains("linkedin_url")));
    let verify_bodies: Vec<&str> = calls
        .iter()
        .filter(|r| r.path == "/call/treg.people.email.verify")
        .map(|r| r.body.as_str())
        .collect();
    assert_eq!(verify_bodies.len(), 4);
    assert!(verify_bodies
        .iter()
        .any(|b| b.contains("jane.doe@acme.example")));

    // company.enriched events — one per successful company — landed in memory.
    let enriched: Vec<_> = h
        .memory
        .unsynced_events(100)
        .unwrap()
        .into_iter()
        .filter(|e| e.event_type == "company.enriched")
        .collect();
    assert_eq!(enriched.len(), 2, "{:?}", event_types(&h));
    assert!(enriched.iter().all(|e| e.entity_type == "company"));
    assert!(enriched.iter().any(|e| e.entity_id == "acme.example"));
    assert!(enriched.iter().any(|e| e.entity_id == "beta.example"));

    // Spend ledger: treg:spend:{date}:e2e_buyer accumulated every cost.
    // 5000 (data_call) + 540000 (batch) = 545000 micro-USD.
    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let spend_key = format!("treg:spend:{date}:e2e_buyer");
    let spend = h.memory.kv_get(&spend_key).unwrap().expect("spend key");
    assert_eq!(
        spend.as_i64().or_else(|| spend.as_f64().map(|f| f as i64)),
        Some(545_000)
    );
    assert!(h.memory.kv_get_typed::<i64>(&spend_key).unwrap().unwrap() > 0);

    // Wire-level header assertions across ALL recorded traffic.
    assert_call_headers(&h);
    // Catalog search is unauthenticated-cost-free but still carries the token.
    let all_reqs = h.treg.snapshot();
    let catalog_reqs: Vec<&RecordedRequest> = all_reqs
        .iter()
        .filter(|r| r.path == "/catalog/search")
        .collect();
    assert!(!catalog_reqs.is_empty());
    assert!(catalog_reqs
        .iter()
        .all(|r| r.token.as_deref() == Some("e2e-treg-token")));

    // (e) send_email — approval-gated SMTP through the mock server.
    const MARKER: &str = "E2E-MARKER-7741";
    let out = tool(&h.tools, "send_email")
        .execute(
            json!({
                "to": "buyer@supplier.example",
                "subject": "RFQ: hotel soap 400 rooms",
                "body_text": format!("Hi — sourcing e2e probe. Marker: {MARKER}. Please quote 400 rooms of hotel soap, 30ml, 6-month contract.")
            }),
            &h.ctx,
        )
        .await
        .unwrap();
    assert_eq!(out["approved"], true, "{out}");
    assert_eq!(out["ok"], true, "{out}");
    assert!(out["message_id"]
        .as_str()
        .unwrap()
        .contains("@rawmate-os.local"));

    let messages = h.smtp_messages.lock().unwrap().clone();
    assert_eq!(messages.len(), 1, "expected exactly one SMTP DATA capture");
    let data = &messages[0];
    assert!(data.contains("buyer@supplier.example"), "{data}");
    assert!(data.contains("RFQ: hotel soap 400 rooms"), "{data}");
    assert!(data.contains(MARKER), "{data}");
    assert!(
        data.contains("agent@test.local"),
        "From header missing: {data}"
    );

    // outreach.email_sent event recorded.
    let types = event_types(&h);
    assert!(
        types.iter().any(|t| t == "outreach.email_sent"),
        "{types:?}"
    );
    let mail_event = h
        .memory
        .unsynced_events(100)
        .unwrap()
        .into_iter()
        .find(|e| e.event_type == "outreach.email_sent")
        .unwrap();
    assert_eq!(mail_event.entity_type, "contact");
    assert_eq!(mail_event.entity_id, "buyer@supplier.example");

    // (f) The approval gate saw every gated action with readable detail.
    let reqs = h.gate.requests.lock().unwrap().clone();
    let actions: Vec<&str> = reqs.iter().map(|(a, _)| a.as_str()).collect();
    assert!(actions.contains(&"data.call"), "{actions:?}");
    assert!(actions.contains(&"data.enrich_batch"), "{actions:?}");
    assert!(actions.contains(&"outreach.send_email"), "{actions:?}");
    // Ungated tools never asked.
    assert!(!actions.contains(&"directory_search"));
    assert!(!actions.contains(&"data_catalog_search"));

    let batch_detail = reqs
        .iter()
        .find(|(a, _)| a == "data.enrich_batch")
        .map(|(_, d)| d.clone())
        .unwrap();
    assert!(batch_detail.contains("Acme Soap Co"), "{batch_detail}");
    assert!(batch_detail.contains("Beta Amenities"), "{batch_detail}");
    assert!(batch_detail.contains("worst_case"), "{batch_detail}");

    let mail_detail = reqs
        .iter()
        .find(|(a, _)| a == "outreach.send_email")
        .map(|(_, d)| d.clone())
        .unwrap();
    assert!(
        mail_detail.contains("buyer@supplier.example"),
        "{mail_detail}"
    );
    assert!(
        mail_detail.contains("RFQ: hotel soap 400 rooms"),
        "{mail_detail}"
    );

    let call_detail = reqs
        .iter()
        .find(|(a, _)| a == "data.call")
        .map(|(_, d)| d.clone())
        .unwrap();
    assert!(call_detail.contains("treg.web.search"), "{call_detail}");

    // Directory/catalog calls emitted no events and no approvals.
    assert_eq!(reqs.len(), 3, "{reqs:?}");
}

// ---------------------------------------------------------------------------
// Test 2 — denied approvals: zero spend, zero sends, zero new mock traffic
// ---------------------------------------------------------------------------

#[tokio::test]
async fn denied_approvals_block_all_spend_and_send() {
    let h = build_harness(false).await;

    // Read-only tools still work under a denying gate.
    let out = tool(&h.tools, "directory_search")
        .execute(json!({"query": "hotel soap"}), &h.ctx)
        .await
        .unwrap();
    assert!(out["count"].as_u64().unwrap() >= 1);
    let out = tool(&h.tools, "data_catalog_search")
        .execute(json!({"query": "people search"}), &h.ctx)
        .await
        .unwrap();
    assert!(out["count"].as_u64().unwrap() >= 2);

    // Every gated tool refuses before touching the network.
    let out = tool(&h.tools, "data_call")
        .execute(
            json!({"endpoint_id": "treg.web.search", "feature": "catalog_probe"}),
            &h.ctx,
        )
        .await
        .unwrap();
    assert_eq!(out["approved"], false, "{out}");

    let out = tool(&h.tools, "company_enrich_batch")
        .execute(
            json!({"companies": [{"name": "Acme Soap Co", "domain": "acme.example"}]}),
            &h.ctx,
        )
        .await
        .unwrap();
    assert_eq!(out["approved"], false, "{out}");

    let out = tool(&h.tools, "send_email")
        .execute(
            json!({
                "to": "buyer@supplier.example",
                "subject": "RFQ",
                "body_text": "should never send"
            }),
            &h.ctx,
        )
        .await
        .unwrap();
    assert_eq!(out["approved"], false, "{out}");

    // ZERO paid/provider traffic: no /call/*, no balance reads.
    // (catalog/search GETs from step (b) are the only treg requests allowed.)
    assert_eq!(
        h.treg.count_matching(|r| r.path.starts_with("/call/")),
        0,
        "denied calls must never reach /call/*"
    );
    assert_eq!(
        h.treg.count_matching(|r| r.path.contains("/balance")),
        0,
        "denied enrichment must never read balance"
    );
    // ZERO SMTP sessions.
    assert!(h.smtp_messages.lock().unwrap().is_empty());
    // ZERO events, ZERO spend.
    assert!(h.memory.unsynced_events(100).unwrap().is_empty());
    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    assert!(h
        .memory
        .kv_get(&format!("treg:spend:{date}:e2e_buyer"))
        .unwrap()
        .is_none());

    // The gate still SAW all three requests (audit trail intact).
    let reqs = h.gate.requests.lock().unwrap();
    let actions: Vec<&str> = reqs.iter().map(|(a, _)| a.as_str()).collect();
    assert!(actions.contains(&"data.call"), "{actions:?}");
    assert!(actions.contains(&"data.enrich_batch"), "{actions:?}");
    assert!(actions.contains(&"outreach.send_email"), "{actions:?}");
    assert_eq!(reqs.len(), 3);
}
