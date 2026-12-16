//! Sync must stamp the installation id and only mark events delivered.

use async_trait::async_trait;
use rawmate_agent_protocol::{EventEnvelope, Provenance, ProvenanceMethod, Visibility};
use rawmate_events::{EventSync, NullSync, SyncError, SyncReport};
use rawmate_memory::Memory;
use rawmate_runtime::{AgentRuntime, DenyAllApprovals, MemoryEventSink};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn env() -> EventEnvelope {
    let mut e = EventEnvelope::new(
        "agent",
        None,
        "company.discovered",
        "company",
        "example.com",
        json!({"name": "Example"}),
        Provenance {
            source: "test".into(),
            method: ProvenanceMethod::UserInput,
            evidence_refs: vec![],
            confidence: None,
            inferred: false,
        },
        Visibility::Private,
    );
    e.agent_version = Some("1.2.3".into());
    e
}

#[derive(Debug)]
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

fn runtime(memory: Arc<Memory>) -> AgentRuntime {
    AgentRuntime::new(
        memory.clone(),
        rawmate_config::Config::default(),
        vec![],
        Arc::new(MemoryEventSink::new(memory.clone())),
        Arc::new(DenyAllApprovals),
    )
}

#[tokio::test]
async fn sync_stamps_installation_id_and_marks_events_synced() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let e = env();
    let payload = serde_json::to_string(&e.payload).unwrap();
    let provenance = serde_json::to_string(&e.provenance).unwrap();
    assert!(memory.insert_event(&e, &payload, &provenance).unwrap());

    let seen = Arc::new(Mutex::new(Vec::new()));
    let sync: Arc<dyn EventSync> = Arc::new(CaptureSync { seen: seen.clone() });

    let n = runtime(memory.clone())
        .sync_events(&sync, Some("install-1"))
        .await
        .unwrap();

    assert_eq!(n, 1);
    let sent = seen.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].installation_id.as_deref(), Some("install-1"));
    assert_eq!(sent[0].agent_version.as_deref(), Some("1.2.3"));
    assert_eq!(sent[0].event_id, e.event_id);
    assert!(memory.unsynced_events(10).unwrap().is_empty());
}

#[tokio::test]
async fn offline_sync_leaves_events_queued() {
    let memory = Arc::new(Memory::in_memory().unwrap());
    let e = env();
    let payload = serde_json::to_string(&e.payload).unwrap();
    let provenance = serde_json::to_string(&e.provenance).unwrap();
    assert!(memory.insert_event(&e, &payload, &provenance).unwrap());

    let sync: Arc<dyn EventSync> = Arc::new(NullSync);
    let n = runtime(memory.clone())
        .sync_events(&sync, None)
        .await
        .unwrap();

    assert_eq!(n, 0);
    assert_eq!(memory.unsynced_events(10).unwrap().len(), 1);
}
