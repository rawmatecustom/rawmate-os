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
                *cap.lock().unwrap() = vec![head, String::from_utf8_lossy(&req_body).to_string()];
                let reason = if status == 401 { "Unauthorized" } else { "OK" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                );
                stream.write_all(resp.as_bytes()).unwrap();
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
}
