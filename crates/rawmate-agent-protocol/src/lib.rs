//! Agent manifest + event envelope contracts (spec Parts 5.4 & 9).
//!
//! Versioned JSON-compatible types. `schema_version` is on every document so
//! old runtimes can reject what they can't understand.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MANIFEST_SCHEMA_VERSION: &str = "0.1.0";
pub const EVENT_SCHEMA_VERSION: &str = "0.1.0";

// ---------- Agent manifest ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentManifest {
    pub schema_version: String,
    /// Stable agent id, e.g. "rawmate/buyer-discovery".
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub version: String,
    #[serde(default)]
    pub developer: String,
    #[serde(default)]
    pub license: String,
    /// "buyer" | "supplier" | "shared"
    pub side: String,
    /// Markdown/system prompt file (relative to manifest dir) or inline text.
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub system_prompt_file: Option<String>,
    /// Model selection: provider name + optional model override. Falls back to
    /// the user's configured default when absent.
    #[serde(default)]
    pub model: Option<ModelSelection>,
    /// Tools the agent may use (names resolved by the runtime registry).
    #[serde(default)]
    pub tools: Vec<String>,
    /// API scopes the agent needs when connected to RawMate central.
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Events this agent is allowed to emit.
    #[serde(default)]
    pub events_emitted: Vec<String>,
    /// Actions that require explicit human approval before execution.
    #[serde(default)]
    pub approvals: Vec<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub outputs: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSelection {
    pub provider: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    #[error("unsupported schema_version '{0}' (runtime supports {MANIFEST_SCHEMA_VERSION})")]
    UnsupportedVersion(String),
    #[error("invalid side '{0}' (expected buyer|supplier|shared)")]
    BadSide(String),
}

impl AgentManifest {
    pub fn parse(json: &str) -> Result<Self, ManifestError> {
        let m: AgentManifest =
            serde_json::from_str(json).map_err(|_| ManifestError::MissingField("valid JSON"))?;
        m.validate()?;
        Ok(m)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(ManifestError::UnsupportedVersion(
                self.schema_version.clone(),
            ));
        }
        if self.id.trim().is_empty() {
            return Err(ManifestError::MissingField("id"));
        }
        if self.name.trim().is_empty() {
            return Err(ManifestError::MissingField("name"));
        }
        if self.version.trim().is_empty() {
            return Err(ManifestError::MissingField("version"));
        }
        if !matches!(self.side.as_str(), "buyer" | "supplier" | "shared") {
            return Err(ManifestError::BadSide(self.side.clone()));
        }
        Ok(())
    }
}

// ---------- Event envelope (spec Part 9) ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Private,
    Shared,
    Public,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LicenseScope {
    #[default]
    Private,
    Attributed,
    Public,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provenance {
    /// e.g. "rawmate/hello-buyer@0.1.0" or external agent id.
    pub source: String,
    /// How the fact was obtained.
    #[serde(rename = "type")]
    pub method: ProvenanceMethod,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default)]
    pub confidence: Option<f32>,
    /// MUST be true when the payload is a model-generated hypothesis rather
    /// than an observed fact. Inferred events can never be `public`.
    #[serde(default)]
    pub inferred: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceMethod {
    DirectorySearch,
    WebObservation,
    UserInput,
    Inference,
    ApiCall,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEntity {
    #[serde(rename = "type")]
    pub entity_type: String,
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub schema_version: String,
    pub event_id: String,
    /// Unique per installation+agent; retries reuse it for dedupe.
    pub idempotency_key: String,
    /// Assigned by central auth on sync; local runs may leave empty.
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub installation_id: Option<String>,
    pub agent_id: String,
    #[serde(default)]
    pub agent_version: Option<String>,
    pub event_type: String,
    pub entity: EventEntity,
    #[serde(default)]
    pub occurred_at: Option<DateTime<Utc>>,
    pub observed_at: DateTime<Utc>,
    pub payload: serde_json::Value,
    pub provenance: Provenance,
    pub visibility: Visibility,
    #[serde(default)]
    pub sharing_policy: Option<String>,
    #[serde(default)]
    pub consent_reference: Option<String>,
    #[serde(default)]
    pub license_scope: LicenseScope,
}

#[derive(Debug, thiserror::Error)]
pub enum EventError {
    #[error("empty event_type")]
    EmptyType,
    #[error("empty entity id")]
    EmptyEntity,
    #[error("payload exceeds 64KB limit")]
    PayloadTooLarge,
    #[error("inferred events cannot be public")]
    InferredPublic,
    #[error("public events require license_scope attributed|public")]
    PublicNeedsLicense,
    #[error("contact/personal entity events cap at 'shared' visibility")]
    ContactVisibilityCap,
}

const PAYLOAD_LIMIT: usize = 64 * 1024;
const CONTACT_ENTITY_TYPES: &[&str] = &["contact", "person", "contact_point"];

impl EventEnvelope {
    /// Build a new envelope with generated ids/timestamps.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        agent_id: impl Into<String>,
        agent_version: Option<String>,
        event_type: impl Into<String>,
        entity_type: impl Into<String>,
        entity_id: impl Into<String>,
        payload: serde_json::Value,
        provenance: Provenance,
        visibility: Visibility,
    ) -> Self {
        let now = Utc::now();
        let agent_id = agent_id.into();
        Self {
            schema_version: EVENT_SCHEMA_VERSION.into(),
            event_id: uuid::Uuid::new_v4().to_string(),
            idempotency_key: format!("{}:{}", agent_id, uuid::Uuid::new_v4()),
            tenant_id: None,
            installation_id: None,
            agent_id,
            agent_version,
            event_type: event_type.into(),
            entity: EventEntity {
                entity_type: entity_type.into(),
                id: entity_id.into(),
            },
            occurred_at: Some(now),
            observed_at: now,
            payload,
            provenance,
            visibility,
            sharing_policy: None,
            consent_reference: None,
            license_scope: LicenseScope::Private,
        }
    }

    pub fn validate(&self) -> Result<(), EventError> {
        if self.event_type.trim().is_empty() {
            return Err(EventError::EmptyType);
        }
        if self.entity.id.trim().is_empty() || self.entity.entity_type.trim().is_empty() {
            return Err(EventError::EmptyEntity);
        }
        let size = serde_json::to_string(&self.payload)
            .map(|s| s.len())
            .unwrap_or(usize::MAX);
        if size > PAYLOAD_LIMIT {
            return Err(EventError::PayloadTooLarge);
        }
        if self.provenance.inferred && self.visibility == Visibility::Public {
            return Err(EventError::InferredPublic);
        }
        if self.visibility == Visibility::Public
            && matches!(self.license_scope, LicenseScope::Private)
        {
            return Err(EventError::PublicNeedsLicense);
        }
        if CONTACT_ENTITY_TYPES.contains(&self.entity.entity_type.as_str())
            && self.visibility == Visibility::Public
            && self.consent_reference.is_none()
        {
            return Err(EventError::ContactVisibilityCap);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prov(inferred: bool) -> Provenance {
        Provenance {
            source: "test/0.1.0".into(),
            method: ProvenanceMethod::UserInput,
            evidence_refs: vec![],
            confidence: Some(0.9),
            inferred,
        }
    }

    fn env(vis: Visibility) -> EventEnvelope {
        EventEnvelope::new(
            "test-agent",
            Some("0.1.0".into()),
            "company.discovered",
            "company",
            "acme.com",
            serde_json::json!({"name": "Acme"}),
            prov(false),
            vis,
        )
    }

    #[test]
    fn manifest_roundtrip() {
        let m = AgentManifest {
            schema_version: MANIFEST_SCHEMA_VERSION.into(),
            id: "rawmate/test".into(),
            name: "Test".into(),
            description: String::new(),
            version: "0.1.0".into(),
            developer: String::new(),
            license: String::new(),
            side: "buyer".into(),
            system_prompt: Some("You are a test.".into()),
            system_prompt_file: None,
            model: None,
            tools: vec!["echo".into()],
            permissions: vec![],
            events_emitted: vec!["company.discovered".into()],
            approvals: vec![],
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
        };
        let json = serde_json::to_string(&m).unwrap();
        let parsed = AgentManifest::parse(&json).unwrap();
        assert_eq!(parsed.id, "rawmate/test");
    }

    #[test]
    fn manifest_rejects_bad_version() {
        let json = r#"{"schema_version":"9.9.9","id":"x","name":"x","version":"1","side":"buyer"}"#;
        assert!(matches!(
            AgentManifest::parse(json),
            Err(ManifestError::UnsupportedVersion(_))
        ));
    }

    #[test]
    fn event_private_ok() {
        assert!(env(Visibility::Private).validate().is_ok());
    }

    #[test]
    fn event_public_needs_license() {
        assert!(matches!(
            env(Visibility::Public).validate(),
            Err(EventError::PublicNeedsLicense)
        ));
    }

    #[test]
    fn inferred_cannot_be_public() {
        let mut e = env(Visibility::Private);
        e.provenance.inferred = true;
        e.visibility = Visibility::Public;
        e.license_scope = LicenseScope::Attributed;
        assert!(matches!(e.validate(), Err(EventError::InferredPublic)));
    }

    #[test]
    fn contact_public_needs_consent() {
        let mut e = env(Visibility::Public);
        e.entity.entity_type = "contact".into();
        e.license_scope = LicenseScope::Attributed;
        assert!(matches!(
            e.validate(),
            Err(EventError::ContactVisibilityCap)
        ));
        e.consent_reference = Some("consent-1".into());
        assert!(e.validate().is_ok());
    }
}
