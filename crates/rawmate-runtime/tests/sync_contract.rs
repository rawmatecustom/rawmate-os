//! Contract tests for the local event queue → network sync path.
//!
//! These pin the wire behavior the CLI depends on:
//! - the full envelope (event times, sharing policy, consent reference) survives
//!   the SQLite queue and is reconstructed verbatim;
//! - a transport failure is an error, not a successful zero-count sync;
//! - queued events stay pending when the network rejects the batch.

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use rawmate_agent_protocol::{EventEnvelope, Provenance, ProvenanceMethod, Visibility};
use rawmate_events::{EventSync, SyncError, SyncReport};
use rawmate_memory::Memory;
use rawmate_runtime::{AgentRuntime, DenyAllApprovals, MemoryEventSink};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn envelope(
    occurred_at: chrono::DateTime<Utc>,
    observed_at: chrono::DateTime<Utc>,
) -> EventEnvelope {
    let mut e = EventEnvelope::new(
        "buyer-agent",
        Some("1.2.3".to_string()),
        "order.created",
        "order",
        "11111111-2222-4333-8444-555555555555",
        json!({"total_cents": 2020000, "mock": true}),
        Provenance {
            source: "rawmate/test@1.0.0".into(),
            method: ProvenanceMethod::UserInput,
            evidence_refs: vec![],
            confidence: None,
            inferred: false,
        },
        Visibility::Private,
    );
    e.occurred_at = Some(occurred_at);
    e.observed_at = observed_at;
    e.sharing_policy = Some("tenant".into());
    e.consent_reference = Some("consent-123".into());
    e
}

struct CaptureSync {
    seen: Arc<Mutex<Vec<EventEnvelope>>>,
}

#[async_trait]
impl EventSync for CaptureSync {
    fn is_online(&self) -> bool {
        true
    }

    async fn push(&self, events: &[EventEnvelope]) -> Result<SyncReport, SyncError> {
        *self.seen.lock().unwrap() = events.to_vec();
        Ok(SyncReport {
            accepted: events.len(),
            duplicates: 0,
            rejected: 0,
        })
    }
}

struct FailingSync;

#[async_trait]
impl EventSync for FailingSync {
    fn is_online(&self) -> bool {
        true
    }

    async fn push(&self, _events: &[EventEnvelope]) -> Result<SyncReport, SyncError> {
        Err(SyncError::Network("connection refused".into()))
    }
}

/// Returns a fixed report without touching the network, so the runtime's
/// handling of server counts can be tested deterministically.
struct CountSync {
    accepted: usize,
    duplicates: usize,
    rejected: usize,
}

#[async_trait]
impl EventSync for CountSync {
    fn is_online(&self) -> bool {
        true
    }

    async fn push(&self, _events: &[EventEnvelope]) -> Result<SyncReport, SyncError> {
        Ok(SyncReport {
            accepted: self.accepted,
            duplicates: self.duplicates,
            rejected: self.rejected,
        })
    }
}

fn runtime(memory: Arc<Memory>) -> AgentRuntime {
    AgentRuntime::new(
        memory.clone(),
        rawmate_config::Config::default(),
        vec![],
        Arc::new(MemoryEventSink::new(memory.clone())),
        Arc::new(DenyAllApprovals),
    )
}

fn enqueue(memory: &Memory, e: &EventEnvelope) {
    let payload = serde_json::to_string(&e.payload).unwrap();
    let provenance = serde_json::to_string(&e.provenance).unwrap();
    assert!(memory.insert_event(e, &payload, &provenance).unwrap());
}

#[tokio::test]
async fn sync_preserves_event_times_and_visibility_fields() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let occurred = Utc.with_ymd_and_hms(2026, 12, 21, 9, 2, 30).unwrap();
    let observed = Utc.with_ymd_and_hms(2026, 12, 21, 9, 0, 0).unwrap();
    let e = envelope(occurred, observed);
    enqueue(&memory, &e);

    let seen = Arc::new(Mutex::new(Vec::new()));
    let sync: Arc<dyn EventSync> = Arc::new(CaptureSync { seen: seen.clone() });

    let n = runtime(memory.clone())
        .sync_events(&sync, Some("install-1"))
        .await
        .unwrap();

    assert_eq!(n, 1);
    let sent = &seen.lock().unwrap()[0];
    assert_eq!(sent.event_id, e.event_id);
    assert_eq!(sent.idempotency_key, e.idempotency_key);
    assert_eq!(sent.agent_id, "buyer-agent");
    assert_eq!(sent.agent_version.as_deref(), Some("1.2.3"));
    assert_eq!(sent.installation_id.as_deref(), Some("install-1"));
    // Regression: the queue used to rewrite both timestamps to the enqueue
    // time, so production stored the wrong event/observed time.
    assert_eq!(sent.occurred_at, Some(occurred));
    assert_eq!(sent.observed_at, observed);
    assert_eq!(sent.sharing_policy.as_deref(), Some("tenant"));
    assert_eq!(sent.consent_reference.as_deref(), Some("consent-123"));
    assert!(memory.unsynced_events(10).unwrap().is_empty());
}

#[tokio::test]
async fn sync_failure_is_an_error_and_leaves_events_queued() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let e = envelope(Utc::now(), Utc::now());
    enqueue(&memory, &e);

    let failing: Arc<dyn EventSync> = Arc::new(FailingSync);
    let result = runtime(memory.clone())
        .sync_events(&failing, Some("install-1"))
        .await;

    assert!(result.is_err(), "sync failure must not report success");
    assert_eq!(memory.unsynced_events(10).unwrap().len(), 1);
}

#[tokio::test]
async fn sync_rejected_batch_leaves_every_event_queued() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let first = envelope(Utc::now(), Utc::now());
    let mut second = envelope(Utc::now(), Utc::now());
    second.event_id = uuid::Uuid::new_v4().to_string();
    second.idempotency_key = format!("idem-{}", second.event_id);
    second.entity.id = "second.example".into();
    enqueue(&memory, &first);
    enqueue(&memory, &second);

    // Partial success: the server accepted one and rejected one, but the wire
    // contract does not say which. Nothing may be marked synced — otherwise
    // the rejected event would be silently dropped from the local queue.
    let partial: Arc<dyn EventSync> = Arc::new(CountSync {
        accepted: 1,
        duplicates: 0,
        rejected: 1,
    });
    let result = runtime(memory.clone())
        .sync_events(&partial, Some("install-1"))
        .await;

    assert!(result.is_err(), "a rejected event must fail the sync");
    assert_eq!(
        memory.unsynced_events(10).unwrap().len(),
        2,
        "both envelopes stay queued for an idempotent retry"
    );
}

#[tokio::test]
async fn sync_inconsistent_counts_leave_events_queued() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let e = envelope(Utc::now(), Utc::now());
    enqueue(&memory, &e);

    // Server claimed to accept 5 when only 1 was sent: do not trust the
    // counts to mark the queue clean.
    let dishonest: Arc<dyn EventSync> = Arc::new(CountSync {
        accepted: 5,
        duplicates: 0,
        rejected: 0,
    });
    let result = runtime(memory.clone())
        .sync_events(&dishonest, Some("install-1"))
        .await;

    assert!(
        result.is_err(),
        "inconsistent sync counts must not report success"
    );
    assert_eq!(memory.unsynced_events(10).unwrap().len(), 1);
}

#[tokio::test]
async fn sync_duplicates_count_as_delivered() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let e = envelope(Utc::now(), Utc::now());
    enqueue(&memory, &e);

    // Re-sending an already-accepted batch yields duplicates, not an error.
    let duplicates: Arc<dyn EventSync> = Arc::new(CountSync {
        accepted: 0,
        duplicates: 1,
        rejected: 0,
    });
    let n = runtime(memory.clone())
        .sync_events(&duplicates, Some("install-1"))
        .await
        .unwrap();

    assert_eq!(n, 1);
    assert!(memory.unsynced_events(10).unwrap().is_empty());
}
