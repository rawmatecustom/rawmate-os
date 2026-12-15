//! Built-in tools for Phase 1. These work fully offline; network tools
//! (directory search, enrichment) arrive in Phases 2–4 behind the same trait.

use async_trait::async_trait;
use rawmate_agent_protocol::{
    EventEnvelope, LicenseScope, Provenance, ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{Tool, ToolContext, ToolError};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

fn obj_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn arg_str(args: &Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .ok_or_else(|| ToolError::InvalidArgs(format!("'{key}' must be a string")))
}

// ---------- echo ----------

pub struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "Returns the input text unchanged. Useful for testing agent runs."
    }
    fn parameters(&self) -> Value {
        obj_schema(json!({"text": {"type": "string"}}), &["text"])
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        Ok(json!({ "echo": arg_str(&args, "text")? }))
    }
}

// ---------- http_get ----------

/// Minimal GET-only HTTP tool. Hosts must be allowlisted at construction —
/// agents cannot reach arbitrary internal/metadata endpoints.
pub struct HttpGetTool {
    allowed_hosts: Vec<String>,
    client: reqwest::Client,
}

impl HttpGetTool {
    pub fn new(allowed_hosts: Vec<String>) -> Self {
        Self {
            allowed_hosts,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }
    }
}

#[async_trait]
impl Tool for HttpGetTool {
    fn name(&self) -> &str {
        "http_get"
    }
    fn description(&self) -> &str {
        "Fetch a public URL (GET only, text response, truncated to 20k chars). Only allowlisted hosts."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({"url": {"type": "string", "description": "http(s) URL on an allowlisted host"}}),
            &["url"],
        )
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        let url = arg_str(&args, "url")?;
        let parsed =
            reqwest::Url::parse(&url).map_err(|_| ToolError::InvalidArgs("invalid URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ToolError::InvalidArgs("only http/https".into()));
        }
        let host = parsed.host_str().unwrap_or("").to_lowercase();
        if !self
            .allowed_hosts
            .iter()
            .any(|h| host == *h || host.ends_with(&format!(".{h}")))
        {
            return Err(ToolError::InvalidArgs(format!(
                "host '{host}' not allowlisted"
            )));
        }
        let res = self
            .client
            .get(parsed)
            .send()
            .await
            .map_err(|e| ToolError::Failed(format!("request failed: {e}")))?;
        let status = res.status();
        if !status.is_success() {
            return Err(ToolError::Failed(format!("HTTP {}", status)));
        }
        let text = res.text().await.unwrap_or_default();
        let truncated: String = text.chars().take(20_000).collect();
        Ok(json!({ "status": status.as_u16(), "body": truncated }))
    }
}

// ---------- emit_event ----------

/// Emits a validated event envelope into the local queue. The tool builds the
/// envelope itself so agents can only emit through the checked path.
pub struct EmitEventTool {
    installation_id: Option<String>,
}

impl EmitEventTool {
    pub fn new(installation_id: Option<String>) -> Self {
        Self { installation_id }
    }
}

#[async_trait]
impl Tool for EmitEventTool {
    fn name(&self) -> &str {
        "emit_event"
    }
    fn description(&self) -> &str {
        "Emit a structured event into the local RawMate event queue (synced to the network only when connected and permitted). event_type uses dotted names like company.discovered. visibility: private|shared|public — public requires license_scope attributed|public and never inferred data."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "event_type": {"type": "string", "description": "dotted event type, e.g. company.discovered"},
                "entity_type": {"type": "string", "description": "company|product|contact|demand|supplier|..."},
                "entity_id": {"type": "string", "description": "stable id: domain, slug, or key"},
                "payload": {"description": "event-specific JSON data"},
                "visibility": {"type": "string", "enum": ["private","shared","public"], "default": "private"},
                "license_scope": {"type": "string", "enum": ["private","attributed","public"], "default": "private"},
                "inferred": {"type": "boolean", "description": "true when payload is a model hypothesis, not an observation"},
                "confidence": {"type": "number", "description": "0-1"},
                "source_url": {"type": "string"},
            }),
            &["event_type", "entity_type", "entity_id", "payload"],
        )
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let visibility = match arg_str(&args, "visibility")
            .unwrap_or_else(|_| "private".into())
            .as_str()
        {
            "private" => Visibility::Private,
            "shared" => Visibility::Shared,
            "public" => Visibility::Public,
            other => return Err(ToolError::InvalidArgs(format!("bad visibility '{other}'"))),
        };
        let license_scope = match arg_str(&args, "license_scope")
            .unwrap_or_else(|_| "private".into())
            .as_str()
        {
            "private" => LicenseScope::Private,
            "attributed" => LicenseScope::Attributed,
            "public" => LicenseScope::Public,
            other => {
                return Err(ToolError::InvalidArgs(format!(
                    "bad license_scope '{other}'"
                )))
            }
        };
        let inferred = args
            .get("inferred")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let confidence = args
            .get("confidence")
            .and_then(|v| v.as_f64())
            .map(|f| f as f32);
        let source_url = args
            .get("source_url")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let mut evidence_refs = Vec::new();
        if let Some(u) = source_url {
            evidence_refs.push(u);
        }

        let mut env = EventEnvelope::new(
            ctx.agent_id.clone(),
            Some(ctx.agent_version.clone()),
            arg_str(&args, "event_type")?,
            arg_str(&args, "entity_type")?,
            arg_str(&args, "entity_id")?,
            args.get("payload").cloned().unwrap_or(Value::Null),
            Provenance {
                source: format!("{}/{}", ctx.agent_id, ctx.agent_version),
                method: if inferred {
                    ProvenanceMethod::Inference
                } else {
                    ProvenanceMethod::UserInput
                },
                evidence_refs,
                confidence,
                inferred,
            },
            visibility,
        );
        env.license_scope = license_scope;
        env.installation_id = self.installation_id.clone();
        env.validate()
            .map_err(|e| ToolError::InvalidArgs(e.to_string()))?;

        ctx.events.emit(env).await.map_err(ToolError::Failed)?;
        Ok(json!({ "ok": true }))
    }
}

// ---------- request_approval ----------

/// Asks the human to approve a consequential action. Returns the decision;
/// agents should treat `approved:false` as a hard stop.
pub struct RequestApprovalTool;

#[async_trait]
impl Tool for RequestApprovalTool {
    fn name(&self) -> &str {
        "request_approval"
    }
    fn description(&self) -> &str {
        "Request explicit human approval before a consequential action (sending messages, spending money, committing to terms). Always call this BEFORE the gated action."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "action": {"type": "string", "description": "what will happen, e.g. send_email"},
                "detail": {"type": "string", "description": "full context the human needs to decide"},
            }),
            &["action", "detail"],
        )
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let action = arg_str(&args, "action")?;
        let detail = arg_str(&args, "detail")?;
        let approved = ctx.approvals.request(&action, &detail).await;
        Ok(json!({ "approved": approved }))
    }
}

// ---------- random_uuid (utility for tests/examples) ----------

pub struct UuidTool;

#[async_trait]
impl Tool for UuidTool {
    fn name(&self) -> &str {
        "uuid"
    }
    fn description(&self) -> &str {
        "Generate a random UUID v4."
    }
    fn parameters(&self) -> Value {
        obj_schema(json!({}), &[])
    }
    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        Ok(json!({ "uuid": Uuid::new_v4().to_string() }))
    }
}

/// The default Phase-1 tool registry.
pub fn default_tools(installation_id: Option<String>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(EchoTool),
        Arc::new(UuidTool),
        Arc::new(EmitEventTool::new(installation_id)),
        Arc::new(RequestApprovalTool),
        Arc::new(HttpGetTool::new(vec![
            "example.com".into(),
            "rawmatecustom.com".into(),
        ])),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_sdk::{ApprovalGate, EventSink};
    use std::sync::Mutex;

    struct CollectEvents(Mutex<Vec<EventEnvelope>>);
    #[async_trait]
    impl EventSink for CollectEvents {
        async fn emit(&self, e: EventEnvelope) -> Result<(), String> {
            self.0.lock().unwrap().push(e);
            Ok(())
        }
    }
    struct ApproveAll;
    #[async_trait]
    impl ApprovalGate for ApproveAll {
        async fn request(&self, _a: &str, _d: &str) -> bool {
            true
        }
    }

    fn ctx() -> ToolContext {
        ToolContext {
            agent_id: "test".into(),
            agent_version: "0.1.0".into(),
            events: Arc::new(CollectEvents(Mutex::new(vec![]))),
            approvals: Arc::new(ApproveAll),
            http: reqwest::Client::new(),
        }
    }

    #[tokio::test]
    async fn echo_tool() {
        let t = EchoTool;
        let out = t.execute(json!({"text":"hi"}), &ctx()).await.unwrap();
        assert_eq!(out["echo"], "hi");
    }

    #[tokio::test]
    async fn emit_event_validates() {
        let t = EmitEventTool::new(None);
        // inferred + public must be rejected
        let bad = t
            .execute(
                json!({
                    "event_type":"company.discovered","entity_type":"company","entity_id":"x.com",
                    "payload":{},"visibility":"public","license_scope":"public","inferred":true
                }),
                &ctx(),
            )
            .await;
        assert!(bad.is_err());
        // private observed event ok
        let good = t
            .execute(
                json!({
                    "event_type":"company.discovered","entity_type":"company","entity_id":"x.com",
                    "payload":{"name":"X"},"visibility":"private"
                }),
                &ctx(),
            )
            .await;
        assert!(good.is_ok());
    }

    #[tokio::test]
    async fn http_get_blocks_non_allowlisted() {
        let t = HttpGetTool::new(vec!["allowed.com".into()]);
        let err = t.execute(json!({"url":"https://evil.com/x"}), &ctx()).await;
        assert!(err.is_err());
    }
}
