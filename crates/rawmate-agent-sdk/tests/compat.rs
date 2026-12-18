//! SDK compatibility contracts (Phase 11).
//!
//! These are black-box tests against the public SDK surface: tool contexts,
//! tool error propagation, approval helpers, event validation, and manifest
//! validation. They intentionally do not test runtime internals.

use async_trait::async_trait;
use rawmate_agent_protocol::{
    AgentManifest, EventEnvelope, EventError, LicenseScope, ManifestError, Provenance,
    ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{
    request_approval, tool_specs, AlwaysApprove, AlwaysDeny, ApprovalGate, ApprovalRequest,
    BoxedToolFuture, CollectingSink, EventSink, FnTool, RunContext, Tool, ToolContext, ToolError,
};
use rawmate_memory::Memory;
use rawmate_models::mock::Mock;
use serde_json::{json, Value};
use std::sync::Arc;

fn sink() -> Arc<dyn rawmate_agent_sdk::EventSink> {
    Arc::new(CollectingSink::default())
}

fn tool_context() -> ToolContext {
    ToolContext {
        agent_id: "example/greeter".into(),
        agent_version: "0.1.0".into(),
        events: sink(),
        approvals: Arc::new(AlwaysApprove),
        http: reqwest::Client::new(),
    }
}

fn run_context(tools: Vec<Arc<dyn Tool>>) -> RunContext {
    RunContext {
        model: Arc::new(Mock::new("mock", "mock-1")),
        tools,
        memory: Arc::new(Memory::in_memory().unwrap()),
        events: sink(),
        approvals: Arc::new(AlwaysApprove),
        history: vec![],
    }
}

fn echo_tool() -> Arc<dyn Tool> {
    Arc::new(FnTool::new(
        "echo",
        "Echo back the `text` argument.",
        json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        }),
        |args: Value, _ctx: ToolContext| -> BoxedToolFuture {
            Box::pin(async move {
                let text = args["text"]
                    .as_str()
                    .ok_or_else(|| ToolError::InvalidArgs("missing `text`".into()))?
                    .to_string();
                Ok(json!({ "echo": text }))
            })
        },
    ))
}

#[tokio::test]
async fn tool_context_specs_and_errors_are_consistent() {
    let echo = echo_tool();
    let ctx = tool_context();

    let out = echo.execute(json!({ "text": "hi" }), &ctx).await.unwrap();
    assert_eq!(out["echo"], "hi");

    let missing = echo.execute(json!({}), &ctx).await.unwrap_err();
    assert!(matches!(missing, ToolError::InvalidArgs(_)));
    assert!(missing.to_string().contains("missing `text`"));

    let fail = Arc::new(FnTool::new(
        "fail",
        "Always fails.",
        json!({ "type": "object", "properties": {} }),
        |_args: Value, _ctx: ToolContext| -> BoxedToolFuture {
            Box::pin(async move { Err(ToolError::Failed("boom".into())) })
        },
    ));
    let failed = fail.execute(json!({}), &ctx).await.unwrap_err();
    assert!(matches!(failed, ToolError::Failed(_)));

    let gate = Arc::new(FnTool::new(
        "gate",
        "Requires approval.",
        json!({ "type": "object", "properties": {} }),
        |_args: Value, _ctx: ToolContext| -> BoxedToolFuture {
            Box::pin(async move { Err(ToolError::ApprovalRequired) })
        },
    ));
    let denied = gate.execute(json!({}), &ctx).await.unwrap_err();
    assert!(matches!(denied, ToolError::ApprovalRequired));

    let specs = tool_specs(std::slice::from_ref(&echo));
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].name, "echo");
    assert_eq!(specs[0].description.as_str(), echo.description());
    assert_eq!(specs[0].parameters, echo.parameters());

    let mut rc = run_context(vec![echo.clone()]);
    assert!(rc.tool("echo").is_some());
    assert!(rc.tool("missing").is_none());
    rc.tools.clear();
    assert!(rc.tool("echo").is_none());
}

#[tokio::test]
async fn approval_request_records_action_and_detail() {
    #[derive(Default)]
    struct Recording {
        action: std::sync::Mutex<Option<String>>,
        detail: std::sync::Mutex<Option<String>>,
        allow: bool,
    }

    #[async_trait]
    impl ApprovalGate for Recording {
        async fn request(&self, action: &str, detail: &str) -> bool {
            *self.action.lock().unwrap() = Some(action.to_string());
            *self.detail.lock().unwrap() = Some(detail.to_string());
            self.allow
        }
    }

    let gate = Recording {
        allow: true,
        ..Default::default()
    };
    assert!(
        ApprovalRequest::new("send_message")
            .detail("to: buyer@example.com")
            .check(&gate)
            .await
    );
    assert_eq!(gate.action.lock().unwrap().as_deref(), Some("send_message"));
    assert_eq!(
        gate.detail.lock().unwrap().as_deref(),
        Some("to: buyer@example.com")
    );
    assert!(!request_approval(&AlwaysDeny, "x", "y").await);
}

fn event(
    entity_type: &str,
    visibility: Visibility,
    inferred: bool,
    license: LicenseScope,
    consent: Option<&str>,
    payload: Value,
) -> EventEnvelope {
    let mut event = EventEnvelope::new(
        "example/greeter",
        Some("0.1.0".into()),
        "company.discovered",
        entity_type,
        "acme",
        payload,
        Provenance {
            source: "test/0.1.0".into(),
            method: ProvenanceMethod::UserInput,
            evidence_refs: vec![],
            confidence: Some(0.9),
            inferred,
        },
        visibility,
    );
    event.license_scope = license;
    event.consent_reference = consent.map(str::to_string);
    event
}

#[test]
fn event_envelope_contracts_are_enforced() {
    assert!(event(
        "company",
        Visibility::Private,
        false,
        LicenseScope::Private,
        None,
        json!({ "name": "Acme" })
    )
    .validate()
    .is_ok());

    assert!(matches!(
        event(
            "company",
            Visibility::Public,
            false,
            LicenseScope::Private,
            None,
            json!({})
        )
        .validate(),
        Err(EventError::PublicNeedsLicense)
    ));

    assert!(matches!(
        event(
            "company",
            Visibility::Public,
            true,
            LicenseScope::Attributed,
            None,
            json!({})
        )
        .validate(),
        Err(EventError::InferredPublic)
    ));

    assert!(matches!(
        event(
            "contact",
            Visibility::Public,
            false,
            LicenseScope::Attributed,
            None,
            json!({})
        )
        .validate(),
        Err(EventError::ContactVisibilityCap)
    ));

    assert!(event(
        "contact",
        Visibility::Public,
        false,
        LicenseScope::Attributed,
        Some("consent-1"),
        json!({})
    )
    .validate()
    .is_ok());

    assert!(matches!(
        event(
            "company",
            Visibility::Public,
            false,
            LicenseScope::Attributed,
            None,
            json!({ "blob": "x".repeat(70_000) })
        )
        .validate(),
        Err(EventError::PayloadTooLarge)
    ));

    let mut empty_type = event(
        "company",
        Visibility::Private,
        false,
        LicenseScope::Private,
        None,
        json!({}),
    );
    empty_type.event_type.clear();
    assert!(matches!(empty_type.validate(), Err(EventError::EmptyType)));

    let mut empty_entity = event(
        "company",
        Visibility::Private,
        false,
        LicenseScope::Private,
        None,
        json!({}),
    );
    empty_entity.entity.id.clear();
    assert!(matches!(
        empty_entity.validate(),
        Err(EventError::EmptyEntity)
    ));
}

#[test]
fn manifest_validation_contracts_are_explicit() {
    let valid = AgentManifest::parse(
        r#"{
          "schema_version": "0.1.0",
          "id": "example/greeter",
          "name": "Greeter",
          "version": "0.1.0",
          "side": "shared",
          "system_prompt": "You are a test agent.",
          "tools": ["echo"],
          "events_emitted": ["company.discovered"],
          "approvals": ["send_message"]
        }"#,
    )
    .unwrap();
    assert_eq!(valid.id, "example/greeter");
    assert_eq!(valid.side, "shared");

    assert!(matches!(
        AgentManifest::parse(
            r#"{"schema_version":"9.9.9","id":"x","name":"x","version":"1","side":"shared"}"#
        ),
        Err(ManifestError::UnsupportedVersion(_))
    ));
    assert!(matches!(
        AgentManifest::parse(
            r#"{"schema_version":"0.1.0","id":"","name":"x","version":"1","side":"shared"}"#
        ),
        Err(ManifestError::MissingField("id"))
    ));
    assert!(matches!(
        AgentManifest::parse(
            r#"{"schema_version":"0.1.0","id":"x","name":"","version":"1","side":"shared"}"#
        ),
        Err(ManifestError::MissingField("name"))
    ));
    assert!(matches!(
        AgentManifest::parse(
            r#"{"schema_version":"0.1.0","id":"x","name":"x","version":"","side":"shared"}"#
        ),
        Err(ManifestError::MissingField("version"))
    ));
    assert!(matches!(
        AgentManifest::parse(
            r#"{"schema_version":"0.1.0","id":"x","name":"x","version":"1","side":"internal"}"#
        ),
        Err(ManifestError::BadSide(_))
    ));
    assert!(matches!(
        AgentManifest::parse("{ not json"),
        Err(ManifestError::MissingField("valid JSON"))
    ));
}

#[test]
fn registry_example_manifest_is_valid() {
    let manifest =
        AgentManifest::parse(include_str!("../../../agents/registry/example/agent.json")).unwrap();
    assert_eq!(manifest.id, "rawmate/example-registry");
    assert_eq!(manifest.side, "shared");
}

#[test]
fn orders_fulfilment_mock_manifest_is_valid() {
    let manifest = AgentManifest::parse(include_str!(
        "../../../agents/examples/orders-fulfilment/agent.json"
    ))
    .unwrap();
    assert_eq!(manifest.id, "rawmate/orders-fulfilment");
    assert_eq!(manifest.side, "buyer");
    assert!(manifest.tools.contains(&"echo".into()));
    assert!(manifest.approvals.contains(&"spend_money".into()));
}

#[test]
fn commercial_workflow_mock_manifest_is_valid() {
    let manifest = AgentManifest::parse(include_str!(
        "../../../agents/examples/commercial-workflow/agent.json"
    ))
    .unwrap();
    assert_eq!(manifest.id, "rawmate/commercial-workflow");
    assert_eq!(manifest.side, "buyer");
    assert!(manifest.tools.contains(&"emit_event".into()));
    assert!(manifest.approvals.contains(&"award_supplier".into()));
}

#[test]
fn phase10_intelligence_mock_manifest_is_valid() {
    let manifest = AgentManifest::parse(include_str!(
        "../../../agents/examples/phase10-intelligence/agent.json"
    ))
    .unwrap();
    assert_eq!(manifest.id, "rawmate/phase10-intelligence");
    assert_eq!(manifest.side, "buyer");
    assert!(manifest.tools.contains(&"uuid".into()));
    assert!(manifest.events_emitted.is_empty());
}

#[tokio::test]
async fn collecting_sink_preserves_emission_order() {
    let sink = Arc::new(CollectingSink::default());
    for (index, event_type) in ["one", "two", "three"].iter().enumerate() {
        sink.emit(EventEnvelope::new(
            "example/greeter",
            None,
            *event_type,
            "company",
            "acme",
            json!({ "index": index }),
            Provenance {
                source: "test/0.1.0".into(),
                method: ProvenanceMethod::UserInput,
                evidence_refs: vec![],
                confidence: Some(1.0),
                inferred: false,
            },
            Visibility::Private,
        ))
        .await
        .unwrap();
    }

    assert_eq!(sink.len(), 3);
    assert_eq!(sink.events()[0].event_type, "one");
    assert_eq!(sink.events()[2].event_type, "three");
}
