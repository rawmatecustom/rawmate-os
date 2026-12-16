use rawmate_agent_protocol::{EventEnvelope, Provenance, ProvenanceMethod, Visibility};
use rawmate_network::{router, state};
use serde_json::{json, Value};
use uuid::Uuid;

async fn start() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state("admin-test"));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

fn event(installation: &str, entity_id: &str) -> EventEnvelope {
    let mut event = EventEnvelope::new(
        "agent",
        Some("1.0.0".to_string()),
        "company.discovered",
        "company",
        entity_id,
        json!({"name": entity_id}),
        Provenance {
            source: "test".into(),
            method: ProvenanceMethod::UserInput,
            evidence_refs: vec![],
            confidence: None,
            inferred: false,
        },
        Visibility::Private,
    );
    event.installation_id = Some(installation.to_string());
    event.idempotency_key = format!("{installation}:{entity_id}:{}", Uuid::new_v4());
    event
}

async fn issue(
    client: &reqwest::Client,
    base: &str,
    installation: &str,
    scopes: &[&str],
) -> String {
    let res = client
        .post(format!("{base}/api/v1/installations/{installation}/tokens"))
        .bearer_auth("admin-test")
        .json(&json!({"scopes": scopes}))
        .send()
        .await
        .unwrap();
    assert!(
        res.status().is_success(),
        "issue failed: {}",
        res.text().await.unwrap()
    );
    res.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn post_events(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    events: &[EventEnvelope],
) -> Value {
    client
        .post(format!("{base}/api/v1/events"))
        .bearer_auth(token)
        .json(&json!({"events": events}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn accepts_valid_event_and_dedupes() {
    let (base, _server) = start().await;
    let client = reqwest::Client::new();
    let installation = "install-1";
    let token = issue(&client, &base, installation, &["events:write"]).await;

    let original = event(installation, "example.com");
    let body = post_events(&client, &base, &token, std::slice::from_ref(&original)).await;
    assert_eq!(body["accepted"], 1);
    assert_eq!(body["duplicates"], 0);
    assert_eq!(body["rejected"], 0);
    assert!(body["tenant_id"].as_str().unwrap().starts_with("tnt_"));

    // Identical events inside one batch: first wins, second is a duplicate.
    let fresh = event(installation, "batch.example");
    let body = post_events(&client, &base, &token, &[fresh.clone(), fresh]).await;
    assert_eq!(body["accepted"], 1);
    assert_eq!(body["duplicates"], 1);

    // The original event from the first request is still a duplicate.
    let body = post_events(&client, &base, &token, &[original]).await;
    assert_eq!(body["accepted"], 0);
    assert_eq!(body["duplicates"], 1);
}

#[tokio::test]
async fn rejects_bad_tokens_wrong_scopes_and_invalid_events() {
    let (base, _server) = start().await;
    let client = reqwest::Client::new();
    let installation = "install-2";

    let read_only = issue(&client, &base, installation, &["directory:read"]).await;
    let res = client
        .post(format!("{base}/api/v1/events"))
        .bearer_auth(&read_only)
        .json(&json!({"events": [event(installation, "x.example")]}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);

    let res = client
        .post(format!("{base}/api/v1/events"))
        .bearer_auth("rmt_invalid")
        .json(&json!({"events": [event(installation, "x.example")]}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);

    let token = issue(&client, &base, installation, &["events:write"]).await;

    let mut invalid = event(installation, "bad.example");
    invalid.entity.id = String::new();
    let body = post_events(&client, &base, &token, &[invalid]).await;
    assert_eq!(body["accepted"], 0);
    assert_eq!(body["rejected"], 1);

    let wrong_installation = event("install-other", "other.example");
    let body = post_events(&client, &base, &token, &[wrong_installation]).await;
    assert_eq!(body["accepted"], 0);
    assert_eq!(body["rejected"], 1);
}
