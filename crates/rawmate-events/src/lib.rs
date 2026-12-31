//! Event sync: local queue → official RawMate network.
//!
//! Phase 1 ships `NullSync` (events stay local). `HttpSync` posts batches to
//! `POST {api_base}/api/v1/events` with the install token; server-side
//! validation and token issuance are Phase 2b. The trait boundary is the
//! contract — local agents never know which impl they're using.

use async_trait::async_trait;
use rawmate_agent_protocol::EventEnvelope;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("sync not configured (offline mode)")]
    NotConfigured,
    #[error("network error: {0}")]
    Network(String),
    #[error("server rejected batch: {0}")]
    Rejected(String),
}

#[async_trait]
pub trait EventSync: Send + Sync {
    /// Whether this sync can actually deliver (false = offline/null impl).
    fn is_online(&self) -> bool;
    /// Push a batch of validated envelopes. Implementations must be idempotent
    /// (server dedupes on installation_id + idempotency_key).
    async fn push(&self, events: &[EventEnvelope]) -> Result<SyncReport, SyncError>;
}

#[derive(Debug, Default, Clone)]
pub struct SyncReport {
    pub accepted: usize,
    pub duplicates: usize,
    pub rejected: usize,
}

/// Offline implementation — events accumulate locally until a real sync is
/// configured. `push` always reports NotConfigured so callers keep them queued.
pub struct NullSync;

#[async_trait]
impl EventSync for NullSync {
    fn is_online(&self) -> bool {
        false
    }
    async fn push(&self, _events: &[EventEnvelope]) -> Result<SyncReport, SyncError> {
        Err(SyncError::NotConfigured)
    }
}

/// HTTP sync to the official network (Phase 3). Constructed only when
/// `network.api_base_url` + token env are configured.
pub struct HttpSync {
    client: reqwest::Client,
    base_url: String,
    token: String,
}

impl HttpSync {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token: token.into(),
        }
    }
}

#[async_trait]
impl EventSync for HttpSync {
    fn is_online(&self) -> bool {
        true
    }

    async fn push(&self, events: &[EventEnvelope]) -> Result<SyncReport, SyncError> {
        if events.is_empty() {
            return Ok(SyncReport::default());
        }
        // Envelopes serialize directly — the server re-validates everything.
        let body = serde_json::json!({ "events": events });
        let res = self
            .client
            .post(format!("{}/api/v1/events", self.base_url))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| SyncError::Network(e.to_string()))?;

        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(SyncError::Rejected(format!(
                "HTTP {}: {}",
                status,
                &text[..text.len().min(300)]
            )));
        }
        let v: Value = res
            .json()
            .await
            .map_err(|e| SyncError::Network(e.to_string()))?;
        Ok(SyncReport {
            accepted: v["accepted"].as_u64().unwrap_or(0) as usize,
            duplicates: v["duplicates"].as_u64().unwrap_or(0) as usize,
            rejected: v["rejected"].as_u64().unwrap_or(0) as usize,
        })
    }
}

/// Build the right sync impl from config. Returns NullSync when offline.
pub fn sync_from_config(cfg: &rawmate_config::Config) -> Arc<dyn EventSync> {
    if let (Some(base), Some(token_env)) = (&cfg.network.api_base_url, &cfg.network.token_env) {
        if let Ok(token) = std::env::var(token_env) {
            if !token.is_empty() {
                return Arc::new(HttpSync::new(base.clone(), token));
            }
        }
    }
    Arc::new(NullSync)
}

/// Client for the optional "os sync" cloud mirror — a Cloudflare Worker + D1
/// endpoint configured via `[os_sync]` in rawmate.toml.
///
/// Contract (fixed with the worker implementation):
/// - `GET  {base}/health` → `{ok: true}`
/// - `POST {base}/v1/events`  `{events: [...]}` → `{accepted, duplicates, rejected}` (cap 500/batch)
/// - `POST {base}/v1/runs`    `{runs: [...]}`   → `{accepted}` (upsert)
/// - `PUT  {base}/v1/kv/{key}` `{value: <json>}` → upsert
///
/// All `/v1/*` routes take `Authorization: Bearer <token>`. The mirror is
/// best-effort: local SQLite stays the source of truth and every push is
/// idempotent, so failures simply leave local state queued for the next
/// `rawmate sync`.
pub struct OsSyncClient {
    client: reqwest::Client,
    base_url: String,
    token: String,
}

/// Worker-side cap on `POST /v1/events` batches.
const OS_SYNC_EVENTS_BATCH_CAP: usize = 500;

impl OsSyncClient {
    pub fn new(api_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            // Bounded timeout so a hung worker cannot stall `rawmate sync`.
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            base_url: api_url.into().trim_end_matches('/').to_string(),
            token: token.into(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base_url, path.trim_start_matches('/'))
    }

    /// Cheap liveness probe for `rawmate doctor`. Never fails hard — returns
    /// false on any transport/HTTP error.
    pub async fn health(&self) -> bool {
        self.client
            .get(self.url("health"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// Push event envelopes in worker-sized chunks. Returns the aggregated
    /// report; a `rejected > 0` or count mismatch means the caller must keep
    /// the batch queued (same conservative semantics as `HttpSync`).
    pub async fn push_events(&self, events: &[EventEnvelope]) -> Result<SyncReport, SyncError> {
        let mut total = SyncReport::default();
        for chunk in events.chunks(OS_SYNC_EVENTS_BATCH_CAP) {
            if chunk.is_empty() {
                continue;
            }
            let body = serde_json::json!({ "events": chunk });
            let res = self
                .client
                .post(self.url("v1/events"))
                .bearer_auth(&self.token)
                .json(&body)
                .send()
                .await
                .map_err(|e| SyncError::Network(e.to_string()))?;
            if !res.status().is_success() {
                let status = res.status();
                let text = res.text().await.unwrap_or_default();
                return Err(SyncError::Rejected(format!(
                    "HTTP {}: {}",
                    status,
                    &text[..text.len().min(300)]
                )));
            }
            let v: Value = res
                .json()
                .await
                .map_err(|e| SyncError::Network(e.to_string()))?;
            total.accepted += v["accepted"].as_u64().unwrap_or(0) as usize;
            total.duplicates += v["duplicates"].as_u64().unwrap_or(0) as usize;
            total.rejected += v["rejected"].as_u64().unwrap_or(0) as usize;
        }
        Ok(total)
    }

    /// Upsert run records. `runs` are pre-shaped JSON objects matching the
    /// worker contract (`id`, `agent_id`, `status`, `answer`, `steps`,
    /// `tokens_in`, `tokens_out`, `model`, `provider`, `created_at`,
    /// `finished_at`). Returns the server's `accepted` count.
    pub async fn push_runs(&self, runs: &[Value]) -> Result<usize, SyncError> {
        if runs.is_empty() {
            return Ok(0);
        }
        let res = self
            .client
            .post(self.url("v1/runs"))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "runs": runs }))
            .send()
            .await
            .map_err(|e| SyncError::Network(e.to_string()))?;
        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(SyncError::Rejected(format!(
                "HTTP {}: {}",
                status,
                &text[..text.len().min(300)]
            )));
        }
        let v: Value = res
            .json()
            .await
            .map_err(|e| SyncError::Network(e.to_string()))?;
        Ok(v["accepted"].as_u64().unwrap_or(0) as usize)
    }

    /// Upsert one KV entry: `PUT /v1/kv/{key}` with body `{value: <json>}`.
    pub async fn put_kv(&self, key: &str, value: &Value) -> Result<(), SyncError> {
        let res = self
            .client
            .put(self.url(&format!("v1/kv/{}", encode_path_segment(key))))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "value": value }))
            .send()
            .await
            .map_err(|e| SyncError::Network(e.to_string()))?;
        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(SyncError::Rejected(format!(
                "HTTP {}: {}",
                status,
                &text[..text.len().min(300)]
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl EventSync for OsSyncClient {
    fn is_online(&self) -> bool {
        true
    }

    async fn push(&self, events: &[EventEnvelope]) -> Result<SyncReport, SyncError> {
        self.push_events(events).await
    }
}

/// Percent-encode a KV key for use as a single URL path segment. Only
/// unreserved characters (RFC 3986) are kept literal; `:` and other key
/// punctuation become `%XX` so keys like `treg:spend:2026-01-01:acme`
/// survive routing intact.
fn encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_protocol::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    fn env() -> EventEnvelope {
        EventEnvelope::new(
            "a",
            None,
            "t",
            "company",
            "x",
            serde_json::json!({}),
            Provenance {
                source: "t".into(),
                method: ProvenanceMethod::UserInput,
                evidence_refs: vec![],
                confidence: None,
                inferred: false,
            },
            Visibility::Private,
        )
    }

    #[tokio::test]
    async fn null_sync_is_offline() {
        let s = NullSync;
        assert!(!s.is_online());
        assert!(matches!(
            s.push(&[env()]).await,
            Err(SyncError::NotConfigured)
        ));
    }

    /// Read one HTTP/1.1 request (head + body) from the stream.
    fn read_http_request(stream: &mut std::net::TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let content_length = head
            .lines()
            .find(|l| l.to_lowercase().starts_with("content-length:"))
            .and_then(|l| {
                l.split_once(':')
                    .map(|(_, v)| v.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        let mut req_body = buf[head_end + 4..].to_vec();
        while req_body.len() < content_length {
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            req_body.extend_from_slice(&tmp[..n]);
        }
        (head, String::from_utf8_lossy(&req_body).to_string())
    }

    fn write_http_response(stream: &mut std::net::TcpStream, status: u16, body: &str) {
        let reason = if status == 401 {
            "Unauthorized"
        } else if status == 404 {
            "Not Found"
        } else {
            "OK"
        };
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).unwrap();
    }

    struct MockServer {
        addr: SocketAddr,
        captured: Arc<Mutex<Vec<String>>>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockServer {
        fn start(status: u16, response_body: &str) -> Self {
            let response_body = response_body.to_string();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let captured = Arc::new(Mutex::new(Vec::new()));
            let cap = captured.clone();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let (head, req_body) = read_http_request(&mut stream);
                *cap.lock().unwrap() = vec![head, req_body];
                write_http_response(&mut stream, status, &response_body);
            });
            Self {
                addr,
                captured,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Multi-request mock implementing the os-sync worker contract:
    /// routes by request line and records every (head, body) pair.
    /// `/v1/events` and `/v1/runs` echo back counts parsed from the request
    /// body; `/v1/kv/*` and `/health` return fixed 200s.
    struct OsSyncMock {
        addr: SocketAddr,
        captured: Arc<Mutex<Vec<(String, String)>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl OsSyncMock {
        fn start() -> Self {
            use std::sync::atomic::Ordering;
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let captured = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cap = captured.clone();
            let st = stop.clone();
            let handle = std::thread::spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let (head, req_body) = read_http_request(&mut stream);
                            let request_line = head.lines().next().unwrap_or("").to_string();
                            cap.lock().unwrap().push((head.clone(), req_body.clone()));
                            let (status, body) = route_os_sync(&request_line, &req_body);
                            write_http_response(&mut stream, status, &body);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                captured,
                stop,
                handle: Some(handle),
            }
        }

        fn requests(&self) -> Vec<(String, String)> {
            self.captured.lock().unwrap().clone()
        }
    }

    impl Drop for OsSyncMock {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Route one captured request to a canned response, mirroring the
    /// worker contract.
    fn route_os_sync(request_line: &str, req_body: &str) -> (u16, String) {
        let parts: Vec<&str> = request_line.split_whitespace().collect();
        let (method, path) = (
            parts.first().copied().unwrap_or(""),
            parts.get(1).copied().unwrap_or(""),
        );
        match (method, path) {
            ("GET", "/health") => (200, r#"{"ok":true}"#.to_string()),
            ("POST", "/v1/events") => {
                let n = serde_json::from_str::<Value>(req_body)
                    .ok()
                    .and_then(|v| v["events"].as_array().map(|a| a.len()))
                    .unwrap_or(0);
                (
                    200,
                    format!(r#"{{"accepted":{n},"duplicates":0,"rejected":0}}"#),
                )
            }
            ("POST", "/v1/runs") => {
                let n = serde_json::from_str::<Value>(req_body)
                    .ok()
                    .and_then(|v| v["runs"].as_array().map(|a| a.len()))
                    .unwrap_or(0);
                (200, format!(r#"{{"accepted":{n}}}"#))
            }
            ("PUT", p) if p.starts_with("/v1/kv/") => (200, r#"{"ok":true}"#.to_string()),
            _ => (404, r#"{"error":"not found"}"#.to_string()),
        }
    }

    #[tokio::test]
    async fn http_sync_posts_bearer_token_and_reports_accepted() {
        let server = MockServer::start(200, r#"{"accepted":1,"duplicates":0,"rejected":0}"#);
        let mut e = env();
        e.installation_id = Some("install-1".into());
        let sync = HttpSync::new(format!("http://{}", server.addr), "test-token");

        let report = sync.push(&[e]).await.unwrap();
        assert_eq!(report.accepted, 1);

        let captured = server.captured.lock().unwrap();
        assert!(captured[0].contains("POST /api/v1/events"));
        assert!(captured[0]
            .to_lowercase()
            .contains("authorization: bearer test-token"));
        assert!(captured[1].contains("\"event_id\""));
        assert!(captured[1].contains("install-1"));
    }

    #[tokio::test]
    async fn http_sync_rejects_401_without_accepting() {
        let server = MockServer::start(401, r#"{"error":"unauthorized"}"#);
        let sync = HttpSync::new(format!("http://{}", server.addr), "bad-token");

        let err = sync.push(&[env()]).await.unwrap_err();
        assert!(matches!(err, SyncError::Rejected(msg) if msg.contains("401")));
    }

    // ---------- OsSyncClient (Worker + D1 mirror) ----------

    #[tokio::test]
    async fn os_sync_push_events_posts_envelopes_and_reports() {
        let server = OsSyncMock::start();
        let client = OsSyncClient::new(format!("http://{}", server.addr), "tok-1");
        let mut e = env();
        e.installation_id = Some("install-9".into());

        // Two envelopes in one batch.
        let e2 = env();
        let report = client.push_events(&[e, e2]).await.unwrap();
        assert_eq!(report.accepted, 2);
        assert_eq!(report.duplicates, 0);
        assert_eq!(report.rejected, 0);

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let (head, body) = &reqs[0];
        assert!(head.starts_with("POST /v1/events"), "{head}");
        assert!(
            head.to_lowercase().contains("authorization: bearer tok-1"),
            "{head}"
        );
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["events"].as_array().unwrap().len(), 2);
        assert_eq!(v["events"][0]["installation_id"], "install-9");
        assert_eq!(v["events"][0]["event_type"], "t");
    }

    #[tokio::test]
    async fn os_sync_push_events_empty_is_noop() {
        let server = OsSyncMock::start();
        let client = OsSyncClient::new(format!("http://{}", server.addr), "tok");
        let report = client.push_events(&[]).await.unwrap();
        assert_eq!(report.accepted, 0);
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn os_sync_implements_event_sync_trait() {
        let server = OsSyncMock::start();
        let client: Arc<dyn EventSync> =
            Arc::new(OsSyncClient::new(format!("http://{}", server.addr), "tok"));
        assert!(client.is_online());
        let report = client.push(&[env()]).await.unwrap();
        assert_eq!(report.accepted, 1);
    }

    #[tokio::test]
    async fn os_sync_push_runs_sends_contract_shape() {
        let server = OsSyncMock::start();
        let client = OsSyncClient::new(format!("http://{}", server.addr), "tok");
        let runs = vec![serde_json::json!({
            "id": "run-1",
            "agent_id": "buyer-discovery",
            "status": "completed",
            "answer": {"text": "hi"},
            "steps": [],
            "tokens_in": 10,
            "tokens_out": 5,
            "model": "gpt-4o-mini",
            "provider": "openai",
            "created_at": "2026-01-01T00:00:00Z",
            "finished_at": "2026-01-01T00:00:05Z",
        })];
        let accepted = client.push_runs(&runs).await.unwrap();
        assert_eq!(accepted, 1);

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let (head, body) = &reqs[0];
        assert!(head.starts_with("POST /v1/runs"), "{head}");
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["runs"][0]["id"], "run-1");
        assert_eq!(v["runs"][0]["answer"]["text"], "hi");
    }

    #[tokio::test]
    async fn os_sync_put_kv_encodes_key_and_wraps_value() {
        let server = OsSyncMock::start();
        let client = OsSyncClient::new(format!("http://{}", server.addr), "tok");
        client
            .put_kv(
                "treg:spend:2026-01-01:acme",
                &serde_json::json!({"micro_usd": 42}),
            )
            .await
            .unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let (head, body) = &reqs[0];
        // ':' is percent-encoded so the whole key stays one path segment.
        assert!(
            head.starts_with("PUT /v1/kv/treg%3Aspend%3A2026-01-01%3Aacme"),
            "{head}"
        );
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["value"]["micro_usd"], 42);
    }

    #[tokio::test]
    async fn os_sync_health_and_sequential_requests() {
        let server = OsSyncMock::start();
        let base = format!("http://{}", server.addr);
        let client = OsSyncClient::new(&base, "tok");
        assert!(client.health().await);
        client
            .put_kv("treg:calls", &serde_json::json!([]))
            .await
            .unwrap();
        assert_eq!(client.push_runs(&[]).await.unwrap(), 0);
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2, "empty push_runs must not hit the wire");
        assert!(reqs[0].0.starts_with("GET /health"));
        assert!(reqs[1].0.starts_with("PUT /v1/kv/treg%3Acalls"));
    }

    #[tokio::test]
    async fn os_sync_401_is_rejected_not_accepted() {
        let server = MockServer::start(401, r#"{"error":"unauthorized"}"#);
        let client = OsSyncClient::new(format!("http://{}", server.addr), "bad");
        let err = client.push_events(&[env()]).await.unwrap_err();
        assert!(matches!(err, SyncError::Rejected(msg) if msg.contains("401")));

        let err = client.push_runs(&[serde_json::json!({"id":"r"})]).await;
        // MockServer already served its single request; a second call gets a
        // connection error — either way it must be an Err, never Ok.
        assert!(err.is_err());
    }
}
