//! End-to-end smoke for the OS CLI transport: `HttpSync` (what `rawmate sync`
//! uses) against the reference ingest server (what `rawmate server` exposes),
//! with no credentials and no network egress.
//!
//! Verifies the HTTP contract the CLI depends on: bearer auth, scope check,
//! per-installation idempotency, installation scoping, and the 413/401 paths.

use std::sync::Arc;

use rawmate_agent_protocol::{EventEnvelope, Provenance, ProvenanceMethod, Visibility};
use rawmate_events::{EventSync, HttpSync, SyncError};
use rawmate_network::{state_configured, MemoryStore, RateLimit};
use serde_json::{json, Value};

async fn start_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = state_configured(
        "test-admin-token",
        Arc::new(MemoryStore::new()),
        RateLimit::default(),
    );
    tokio::spawn(async move {
        let _ = rawmate_network::serve(listener, state).await;
    });

    // Wait for the server to accept requests.
    let client = reqwest::Client::new();
    for _ in 0..50 {
        if client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            return base;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("reference server did not become healthy");
}

async fn mint_token(base: &str, installation: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/installations/{installation}/tokens"))
        .bearer_auth("test-admin-token")
        .json(&json!({ "scopes": ["events:write"] }))
        .send()
        .await
        .expect("issue token");
    assert!(
        response.status().is_success(),
        "token issuance failed: {}",
        response.text().await.unwrap()
    );
    let body: Value = response.json().await.expect("parse token response");
    body["token"]
        .as_str()
        .expect("token in response")
        .to_string()
}

fn envelope(
    agent_id: &str,
    event_type: &str,
    entity_id: &str,
    installation_id: &str,
    suffix: &str,
) -> EventEnvelope {
    let mut event = EventEnvelope::new(
        agent_id,
        Some("1.0.0".to_string()),
        event_type,
        "order",
        entity_id,
        json!({ "suffix": suffix, "mock": true }),
        Provenance {
            source: "rawmate/smoke@1.0.0".into(),
            method: ProvenanceMethod::UserInput,
            evidence_refs: vec![],
            confidence: None,
            inferred: false,
        },
        Visibility::Private,
    );
    event.installation_id = Some(installation_id.to_string());
    event.occurred_at = Some(chrono::DateTime::from_timestamp_millis(1_766_000_000_000).unwrap());
    event.observed_at = chrono::DateTime::from_timestamp_millis(1_766_000_000_000).unwrap();
    event
}

fn report_code(report: &rawmate_events::SyncReport) -> (usize, usize, usize) {
    (report.accepted, report.duplicates, report.rejected)
}

#[tokio::test]
async fn http_sync_accepts_then_dedupes_per_installation() {
    let base = start_server().await;
    let installation = "install-aaaa";
    let token = mint_token(&base, installation).await;
    let sync = HttpSync::new(base.clone(), token);

    let first = envelope(
        "buyer-agent",
        "order.created",
        "order-1",
        installation,
        "one",
    );
    let second = envelope(
        "buyer-agent",
        "order.created",
        "order-2",
        installation,
        "two",
    );

    let report = sync.push(std::slice::from_ref(&first)).await.unwrap();
    assert_eq!(report_code(&report), (1, 0, 0));

    // Retry of the same batch is a duplicate, not a rejection or a re-accept.
    let report = sync.push(std::slice::from_ref(&first)).await.unwrap();
    assert_eq!(report_code(&report), (0, 1, 0));

    // A mixed batch: one duplicate, one new.
    let report = sync.push(&[first.clone(), second]).await.unwrap();
    assert_eq!(report_code(&report), (1, 1, 0));
}

#[tokio::test]
async fn http_sync_rejects_an_event_from_another_installation() {
    let base = start_server().await;
    let installation = "install-aaaa";
    let token = mint_token(&base, installation).await;
    let sync = HttpSync::new(base.clone(), token);

    // The token belongs to install-aaaa, but the envelope claims install-bbbb.
    let foreign = envelope(
        "buyer-agent",
        "order.created",
        "order-9",
        "install-bbbb",
        "foreign",
    );
    let report = sync.push(std::slice::from_ref(&foreign)).await.unwrap();
    assert_eq!(report_code(&report), (0, 0, 1));
}

#[tokio::test]
async fn http_sync_surfaces_auth_and_batch_limit_failures() {
    let base = start_server().await;
    let installation = "install-aaaa";
    let token = mint_token(&base, installation).await;

    let bad_token = HttpSync::new(base.clone(), "rmt_not_a_real_token".to_string());
    let event = envelope(
        "buyer-agent",
        "order.created",
        "order-1",
        installation,
        "one",
    );
    let error = bad_token
        .push(std::slice::from_ref(&event))
        .await
        .unwrap_err();
    assert!(
        matches!(error, SyncError::Rejected(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        error.to_string().contains("401"),
        "unexpected error: {error}"
    );

    let sync = HttpSync::new(base.clone(), token);
    let batch: Vec<EventEnvelope> = (0..101)
        .map(|index| {
            envelope(
                "buyer-agent",
                "order.created",
                &format!("order-{index}"),
                installation,
                &index.to_string(),
            )
        })
        .collect();
    let error = sync.push(&batch).await.unwrap_err();
    assert!(
        error.to_string().contains("413"),
        "unexpected error: {error}"
    );
}
