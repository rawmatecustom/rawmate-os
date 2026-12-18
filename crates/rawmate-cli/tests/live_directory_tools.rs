//! Live-directory acceptance for the directory tools and snapshot download.
//!
//! Uses the real 30,418-company snapshot and starts a local mock HTTP
//! directory server on localhost. Set `RAWMATE_ACCEPTANCE_DIR_URL` to point at
//! an external server; otherwise this test starts its own.
//!
//! Covered: HTTP download with SHA-256 sidecar verification, download error
//! paths (404/500/429/oversize/checksum mismatch), `directory_search` ranking,
//! hard filters (country/state/category/company_type), offset pagination at
//! two page sizes, limit clamping, empty results, `company_profile` by id,
//! slug and domain (scheme/www/path), missing keys, and the "not configured"
//! error when no snapshot is loaded.

use async_trait::async_trait;
use axum::{
    extract::{Path as AxumPath, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use rawmate_agent_protocol::EventEnvelope;
use rawmate_agent_sdk::{ApprovalGate, EventSink, Tool, ToolContext};
use rawmate_directory::{DirectoryIndex, DownloadOptions};
use rawmate_tools::{CompanyProfileTool, DirectorySearchTool};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const EXPECTED_COMPANIES: usize = 30_418;

#[derive(Clone)]
struct MockState {
    gz: Vec<u8>,
    sha256: String,
}

async fn serve_snapshot(State(state): State<Arc<MockState>>) -> Response {
    (
        [(header::CONTENT_TYPE, "application/gzip")],
        state.gz.clone(),
    )
        .into_response()
}

async fn serve_sidecar(State(state): State<Arc<MockState>>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain")],
        format!("{}  snapshot.json.gz\n", state.sha256),
    )
        .into_response()
}

async fn serve_error(AxumPath(code): AxumPath<u16>) -> Response {
    (
        StatusCode::from_u16(code).expect("valid status code"),
        "error",
    )
        .into_response()
}

async fn serve_oversize() -> Response {
    // Larger than the 1 KiB cap the download helper is asked to enforce.
    let body = vec![b'x'; 2 * 1024 * 1024];
    ([(header::CONTENT_TYPE, "application/octet-stream")], body).into_response()
}

async fn start_mock_server(gz: Vec<u8>, sha256: String) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/snapshot.json.gz", get(serve_snapshot))
        .route("/snapshot.json.gz.sha256", get(serve_sidecar))
        .route("/error/oversize", get(serve_oversize))
        .route("/error/{code}", get(serve_error))
        .with_state(Arc::new(MockState { gz, sha256 }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("mock server addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Checks {
    n: usize,
}

impl Checks {
    fn check(&mut self, ok: bool, msg: &str) {
        self.n += 1;
        if ok {
            println!("PASS {msg}");
        } else {
            panic!("FAIL: {msg}");
        }
    }

    fn eq(&mut self, actual: &Value, expected: &Value, msg: &str) {
        if actual != expected {
            println!("  actual:  {actual}");
            println!("  expected: {expected}");
        }
        self.check(actual == expected, msg);
    }
}

struct CollectEvents;

#[async_trait]
impl EventSink for CollectEvents {
    async fn emit(&self, _event: EventEnvelope) -> Result<(), String> {
        Ok(())
    }
}

struct ApproveAll;

#[async_trait]
impl ApprovalGate for ApproveAll {
    async fn request(&self, _action: &str, _detail: &str) -> bool {
        true
    }
}

fn test_ctx() -> ToolContext {
    ToolContext {
        agent_id: "live-directory-acceptance".into(),
        agent_version: "0.1.0".into(),
        events: Arc::new(CollectEvents),
        approvals: Arc::new(ApproveAll),
        http: reqwest::Client::new(),
    }
}

async fn run_search(tool: &DirectorySearchTool, args: Value, ctx: &ToolContext) -> Value {
    let label = args.clone();
    tool.execute(args, ctx)
        .await
        .unwrap_or_else(|e| panic!("directory_search {label}: {e}"))
}

async fn run_profile(tool: &CompanyProfileTool, args: Value, ctx: &ToolContext) -> Value {
    let label = args.clone();
    tool.execute(args, ctx)
        .await
        .unwrap_or_else(|e| panic!("company_profile {label}: {e}"))
}

fn all_results(out: &Value, ok: impl Fn(&Value) -> bool) -> bool {
    out["results"]
        .as_array()
        .map(|results| results.iter().all(ok))
        .unwrap_or(false)
}

fn has_category(company: &Value, needle: &str) -> bool {
    company["categories"]
        .as_array()
        .map(|categories| {
            categories
                .iter()
                .filter_map(|c| c.as_str())
                .any(|c| c.to_lowercase().contains(&needle.to_lowercase()))
        })
        .unwrap_or(false)
}

async fn expect_download_error(
    url: &str,
    dest: &Path,
    opts: &DownloadOptions,
    needle: &str,
    checks: &mut Checks,
) {
    match DirectoryIndex::download_snapshot(url, dest, opts).await {
        Ok(downloaded) => panic!(
            "expected download to fail with {needle:?}, but it succeeded ({} bytes)",
            downloaded.bytes
        ),
        Err(err) => checks.check(
            err.to_string().contains(needle),
            &format!("download {url} fails with {needle}: {err}"),
        ),
    }
}

#[tokio::test]
async fn live_directory_tools_acceptance() {
    let snapshot = std::env::var("RAWMATE_ACCEPTANCE_SNAPSHOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/directory-snapshot.json.gz")
        });
    let gz =
        std::fs::read(&snapshot).unwrap_or_else(|e| panic!("read {}: {e}", snapshot.display()));
    assert!(
        gz.len() > 1_000_000 && gz[0] == 0x1f && gz[1] == 0x8b,
        "{} is not the gzipped snapshot",
        snapshot.display()
    );
    let sha256 = sha256_hex(&gz);

    let tmp = std::env::temp_dir().join(format!(
        "rawmate-live-dir-tools-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).expect("create temp dir");

    let (url, server_handle) = match std::env::var("RAWMATE_ACCEPTANCE_DIR_URL") {
        Ok(url) => (url, None),
        Err(_) => {
            let (url, handle) = start_mock_server(gz.clone(), sha256.clone()).await;
            (url, Some(handle))
        }
    };

    let mut checks = Checks { n: 0 };
    let ctx = test_ctx();

    // ---- HTTP download with sidecar verification -------------------------
    let dest = tmp.join("snapshot.json.gz");
    let opts = DownloadOptions {
        sha256: None,
        fetch_sidecar_checksum: true,
        ..Default::default()
    };
    let downloaded =
        DirectoryIndex::download_snapshot(&format!("{url}/snapshot.json.gz"), &dest, &opts)
            .await
            .unwrap_or_else(|e| panic!("download snapshot from mock HTTP server: {e}"));
    checks.check(
        downloaded.checksum_verified,
        "download verifies the sha256 sidecar",
    );
    checks.eq(
        &json!(downloaded.bytes),
        &json!(gz.len() as u64),
        "downloaded byte count matches the snapshot",
    );
    checks.check(
        std::fs::read(&dest).expect("read downloaded snapshot") == gz,
        "downloaded bytes are byte-identical to the snapshot",
    );

    let index = Arc::new(DirectoryIndex::load(&dest).expect("load downloaded snapshot"));
    checks.eq(
        &json!(index.len()),
        &json!(EXPECTED_COMPANIES),
        "snapshot contains 30,418 companies",
    );

    // ---- download error paths -------------------------------------------
    expect_download_error(
        &format!("{url}/error/404"),
        &tmp.join("404.json.gz"),
        &opts,
        "HTTP 404",
        &mut checks,
    )
    .await;
    expect_download_error(
        &format!("{url}/error/500"),
        &tmp.join("500.json.gz"),
        &opts,
        "HTTP 500",
        &mut checks,
    )
    .await;
    expect_download_error(
        &format!("{url}/error/429"),
        &tmp.join("429.json.gz"),
        &opts,
        "HTTP 429",
        &mut checks,
    )
    .await;
    let small_opts = DownloadOptions {
        max_bytes: 1024,
        ..Default::default()
    };
    expect_download_error(
        &format!("{url}/error/oversize"),
        &tmp.join("oversize.json.gz"),
        &small_opts,
        "exceeded size limit",
        &mut checks,
    )
    .await;
    let bad_opts = DownloadOptions {
        sha256: Some("0".repeat(64)),
        fetch_sidecar_checksum: false,
        ..Default::default()
    };
    expect_download_error(
        &format!("{url}/snapshot.json.gz"),
        &tmp.join("bad-checksum.json.gz"),
        &bad_opts,
        "sha256 mismatch",
        &mut checks,
    )
    .await;
    checks.check(
        !tmp.join("bad-checksum.json.gz").exists(),
        "checksum mismatch leaves no partial snapshot",
    );

    // ---- directory_search: ranking, filters, pagination -------------------
    let search = DirectorySearchTool::new(Some(index.clone()));
    let profile = CompanyProfileTool::new(Some(index.clone()));

    let anil = index
        .companies()
        .find(|c| c.slug == "anil-soap-industries")
        .expect("Anil Soap Industries is in the snapshot");
    let anil_id = anil.id.clone();

    let out = run_search(
        &search,
        json!({"query": "soap", "country": "IN", "limit": 10}),
        &ctx,
    )
    .await;
    checks.eq(
        &out["count"],
        &json!(1),
        "directory_search soap/IN returns 1 result",
    );
    checks.eq(
        &out["results"][0]["id"],
        &json!(anil_id),
        "soap/IN returns Anil Soap Industries",
    );
    checks.eq(
        &out["results"][0]["company_name"],
        &json!("Anil Soap Industries"),
        "soap/IN company name",
    );
    checks.eq(
        &out["results"][0]["score"],
        &json!(400),
        "Anil scores 400 for soap/IN",
    );
    checks.eq(
        &out["results"][0]["country"],
        &json!("IN"),
        "soap/IN result is in India",
    );

    // Pagination: 50-row pages and 10-row pages must produce the same order.
    async fn page(
        search: &DirectorySearchTool,
        offset: u32,
        limit: u32,
        ctx: &ToolContext,
    ) -> Value {
        run_search(
            search,
            json!({"query": "soap", "country": "US", "limit": limit, "offset": offset}),
            ctx,
        )
        .await
    }

    let p50_0 = page(&search, 0, 50, &ctx).await;
    let p50_50 = page(&search, 50, 50, &ctx).await;
    let p50_100 = page(&search, 100, 50, &ctx).await;
    let p50_150 = page(&search, 150, 50, &ctx).await;
    checks.eq(&p50_0["count"], &json!(50), "soap/US page 1 has 50 results");
    checks.eq(
        &p50_50["count"],
        &json!(50),
        "soap/US page 2 has 50 results",
    );
    checks.eq(
        &p50_100["count"],
        &json!(20),
        "soap/US page 3 has 20 results",
    );
    checks.eq(&p50_150["count"], &json!(0), "soap/US offset 150 is empty");
    checks.eq(&p50_0["offset"], &json!(0), "soap/US offset 0 is echoed");
    checks.eq(
        &p50_100["offset"],
        &json!(100),
        "soap/US offset 100 is echoed",
    );

    let mut ids50 = Vec::new();
    let mut scores50 = Vec::new();
    for page_out in [p50_0, p50_50, p50_100] {
        for result in page_out["results"].as_array().expect("results array") {
            ids50.push(result["id"].as_str().expect("id").to_string());
            scores50.push(result["score"].as_u64().expect("score"));
        }
    }
    checks.eq(&json!(ids50.len()), &json!(120), "soap/US has 120 matches");

    let mut ids10 = Vec::new();
    let mut scores10 = Vec::new();
    let mut offset = 0u32;
    loop {
        let page_out = page(&search, offset, 10, &ctx).await;
        let batch = page_out["results"].as_array().expect("results array").len();
        if batch == 0 {
            break;
        }
        for result in page_out["results"].as_array().expect("results array") {
            ids10.push(result["id"].as_str().expect("id").to_string());
            scores10.push(result["score"].as_u64().expect("score"));
        }
        offset += 10;
        assert!(offset < 100_000, "pagination did not terminate");
    }
    checks.eq(
        &json!(ids10.len()),
        &json!(120),
        "10-row pagination walk has 120 results",
    );
    checks.check(
        ids50 == ids10,
        "50-row pages concatenate in the same order as 10-row pages",
    );
    checks.check(scores50 == scores10, "scores match across page sizes");
    checks.check(
        ids50.iter().collect::<std::collections::HashSet<_>>().len() == 120,
        "pagination has no duplicate ids",
    );

    // Offset slicing must equal the corresponding slice of a larger page.
    let p20 = page(&search, 0, 20, &ctx).await;
    let p10_offset = page(&search, 10, 10, &ctx).await;
    let p20_results = p20["results"].as_array().expect("results array");
    let p10_results = p10_offset["results"].as_array().expect("results array");
    checks.check(
        p20_results[10..] == p10_results[..],
        "limit 20 offset 0 results[10:] equals limit 10 offset 10",
    );
    let p50 = page(&search, 0, 50, &ctx).await;
    let p10_offset40 = page(&search, 40, 10, &ctx).await;
    let p50_results = p50["results"].as_array().expect("results array");
    let p10_offset40_results = p10_offset40["results"].as_array().expect("results array");
    checks.check(
        p50_results[40..] == p10_offset40_results[..],
        "limit 50 offset 0 results[40:] equals limit 10 offset 40",
    );

    // Hard filters.
    let out = run_search(
        &search,
        json!({"query": "packaging", "country": "US", "state": "NC", "company_type": "manufacturer", "limit": 50}),
        &ctx,
    )
    .await;
    checks.eq(
        &out["count"],
        &json!(2),
        "packaging/US/NC/manufacturer returns 2",
    );
    checks.check(
        all_results(&out, |r| {
            r["country"] == json!("US")
                && r["state_code"] == json!("NC")
                && r["company_type"] == json!("manufacturer")
        }),
        "every packaging/US/NC/manufacturer result satisfies all hard filters",
    );

    let out = run_search(
        &search,
        json!({"query": "packaging", "country": "US", "category": "corrugated", "company_type": "manufacturer", "limit": 50}),
        &ctx,
    )
    .await;
    checks.eq(
        &out["count"],
        &json!(9),
        "packaging/US/corrugated/manufacturer returns 9",
    );
    checks.check(
        all_results(&out, |r| {
            r["country"] == json!("US")
                && r["company_type"] == json!("manufacturer")
                && has_category(r, "corrugated")
        }),
        "every packaging/US/corrugated/manufacturer result satisfies all hard filters",
    );

    let out = run_search(
        &search,
        json!({"query": "packaging", "country": "US", "state": "NC", "category": "corrugated", "company_type": "manufacturer", "limit": 50}),
        &ctx,
    )
    .await;
    checks.eq(
        &out["count"],
        &json!(0),
        "intersected filters are ANDed (NC + corrugated + manufacturer)",
    );

    let out = run_search(
        &search,
        json!({"query": "soap", "country": "IN", "company_type": "supplier", "limit": 10}),
        &ctx,
    )
    .await;
    checks.eq(
        &out["count"],
        &json!(1),
        "soap/IN/supplier returns 1 result",
    );
    checks.eq(
        &out["results"][0]["id"],
        &json!(anil_id),
        "soap/IN/supplier returns Anil Soap Industries",
    );

    let out = run_search(
        &search,
        json!({"query": "soap", "country": "IN", "company_type": "buyer", "limit": 10}),
        &ctx,
    )
    .await;
    checks.eq(&out["count"], &json!(0), "soap/IN/buyer returns 0 results");

    // Limit clamping (tool clamps to 1..=50) and empty/offset-past-end results.
    let out = run_search(
        &search,
        json!({"query": "packaging", "country": "US", "limit": 100}),
        &ctx,
    )
    .await;
    checks.eq(
        &out["limit"],
        &json!(50),
        "directory_search clamps limit 100 to 50",
    );
    checks.eq(
        &out["count"],
        &json!(50),
        "clamped limit returns 50 results",
    );

    let out = run_search(
        &search,
        json!({"query": "packaging", "country": "US", "limit": 1}),
        &ctx,
    )
    .await;
    checks.eq(
        &out["limit"],
        &json!(1),
        "directory_search clamps limit 1 to 1",
    );
    checks.eq(&out["count"], &json!(1), "limit 1 returns 1 result");

    let out = run_search(
        &search,
        json!({"query": "soap", "country": "US", "limit": 10, "offset": 100_000}),
        &ctx,
    )
    .await;
    checks.eq(
        &out["count"],
        &json!(0),
        "offset past the end returns 0 results",
    );
    checks.eq(
        &out["offset"],
        &json!(100_000),
        "offset past the end is echoed",
    );

    let out = run_search(
        &search,
        json!({"query": "zzzqqq123", "country": "US", "limit": 10}),
        &ctx,
    )
    .await;
    checks.eq(
        &out["count"],
        &json!(0),
        "unknown query returns 0 results, not an error",
    );
    checks.check(
        out["results"]
            .as_array()
            .map(|r| r.is_empty())
            .unwrap_or(false),
        "unknown query returns an empty results array",
    );

    // ---- company_profile: id, slug, domain, missing -----------------------
    let profile_by_id = run_profile(&profile, json!({"key": anil_id}), &ctx).await;
    checks.eq(
        &profile_by_id["found"],
        &json!(true),
        "company_profile by id finds the company",
    );
    checks.eq(
        &profile_by_id["company"]["id"],
        &json!(anil_id),
        "company_profile by id returns the right record",
    );
    checks.eq(
        &profile_by_id["company"]["website"],
        &json!(anil.website.clone().expect("Anil has a website")),
        "company_profile by id returns the website",
    );
    checks.eq(
        &profile_by_id["source"],
        &json!("local-directory-snapshot"),
        "company_profile reports the local snapshot source",
    );

    let profile_by_slug = run_profile(&profile, json!({"key": "anil-soap-industries"}), &ctx).await;
    checks.eq(
        &profile_by_slug["company"]["id"],
        &json!(anil_id),
        "company_profile by slug returns the right record",
    );

    let profile_by_domain = run_profile(
        &profile,
        json!({"key": "https://www.anilsoapindustries.co.in/about"}),
        &ctx,
    )
    .await;
    checks.eq(
        &profile_by_domain["company"]["id"],
        &json!(anil_id),
        "company_profile by domain (scheme/www/path) returns the right record",
    );

    let missing = run_profile(&profile, json!({"key": "no-such-company"}), &ctx).await;
    checks.eq(
        &missing["found"],
        &json!(false),
        "company_profile missing key returns found=false",
    );
    checks.eq(
        &missing["key"],
        &json!("no-such-company"),
        "company_profile missing key echoes the key",
    );

    let empty = run_profile(&profile, json!({"key": ""}), &ctx).await;
    checks.eq(
        &empty["found"],
        &json!(false),
        "company_profile empty key returns found=false",
    );

    // ---- missing snapshot is a clear error, not empty results ---------------
    let no_index = DirectorySearchTool::new(None);
    let err = no_index
        .execute(json!({"query": "soap"}), &ctx)
        .await
        .expect_err("directory_search without a snapshot must fail");
    checks.check(
        err.to_string().contains("not configured"),
        &format!("directory_search without a snapshot fails clearly: {err}"),
    );
    let no_profile = CompanyProfileTool::new(None);
    let err = no_profile
        .execute(json!({"key": anil_id}), &ctx)
        .await
        .expect_err("company_profile without a snapshot must fail");
    checks.check(
        err.to_string().contains("not configured"),
        &format!("company_profile without a snapshot fails clearly: {err}"),
    );

    if let Some(handle) = server_handle {
        handle.abort();
    }
    let _ = std::fs::remove_dir_all(&tmp);

    println!("TOOL ACCEPTANCE: PASS ({} checks)", checks.n);
}
