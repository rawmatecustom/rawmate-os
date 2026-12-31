//! Agent manifest + event envelope contracts (spec Parts 5.4 & 9).
//!
//! Versioned JSON-compatible types. `schema_version` is on every document so
//! old runtimes can reject what they can't understand.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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
    #[error("invalid JSON for manifest hashing: {0}")]
    InvalidJson(String),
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

// ---------- Manifest registry hash (Phase 11) ----------
//
// The production registry stores a SHA-256 of the manifest's canonical JSON so
// a listing can be verified without trusting the publisher. These helpers mirror
// `canonicalizeJson`/`computeManifestSha256` in
// `procurement-cursor/lib/registry/protocol.ts` so Rust and the registry agree
// on the digest for the same manifest.

/// Deterministic JSON: object keys sorted at every level, arrays preserved in
/// order, no insignificant whitespace.
///
/// Number formatting follows JavaScript's `JSON.stringify`: integral floats
/// serialize without a decimal point (`1.0` -> `1`), and non-integral doubles
/// use the shortest round-trip representation.
pub fn canonicalize_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Bool(flag) => flag.to_string(),
        serde_json::Value::String(text) => json_string(text),
        serde_json::Value::Number(number) => canonical_number(number),
        serde_json::Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonicalize_json).collect();
            format!("[{}]", parts.join(","))
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let entries: Vec<String> = keys
                .iter()
                .map(|key| {
                    let value = map.get(*key).expect("key came from the same map");
                    format!("{}:{}", json_string(key), canonicalize_json(value))
                })
                .collect();
            format!("{{{}}}", entries.join(","))
        }
    }
}

fn json_string(text: &str) -> String {
    serde_json::to_string(text).expect("strings are always JSON serializable")
}

fn canonical_number(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        return value.to_string();
    }
    if let Some(value) = number.as_u64() {
        return value.to_string();
    }
    let value = number
        .as_f64()
        .expect("serde_json numbers are always finite");
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e21 {
        // Match JS: 1.0 serializes as "1", not "1.0".
        return format!("{}", value as i64);
    }
    // ryu produces the shortest round-trip representation, same as JS for
    // non-integral doubles. Exponent formatting differs only for magnitudes
    // outside the realistic manifest range (abs >= 1e21 or < 1e-6).
    value.to_string()
}

fn sha256_hex_canonical(value: &serde_json::Value) -> String {
    let canonical = canonicalize_json(value);
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

/// SHA-256 (lowercase hex) of a manifest's canonical JSON.
///
/// Hash the raw JSON text for registry listings and verification: it includes
/// any fields the typed manifest does not model, so the hash cannot silently
/// drop publisher data. Key order and whitespace do not affect the result.
pub fn compute_manifest_sha256_json(json: &str) -> Result<String, ManifestError> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|err| ManifestError::InvalidJson(err.to_string()))?;
    Ok(sha256_hex_canonical(&value))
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

#[cfg(test)]
mod manifest_hash_tests {
    use super::*;

    // Fixture: agents/registry/example/agent.json, hashed with the production
    // registry's computeManifestSha256
    // (procurement-cursor/lib/registry/protocol.ts). The digest is canonical
    // JSON, so whitespace/key order in this literal does not matter.
    const EXAMPLE_MANIFEST: &str = r#"{
  "schema_version": "0.1.0",
  "id": "rawmate/example-registry",
  "name": "Example Registry Agent",
  "description": "Minimal third-party agent shown in the local registry layout.",
  "version": "0.1.0",
  "side": "shared",
  "system_prompt_file": "system_prompt.md",
  "tools": ["echo"],
  "events_emitted": ["company.discovered"],
  "approvals": ["send_message"]
}"#;

    const EXAMPLE_HASH: &str = "4853d968f854809626dc71967e0c8bf6a440245397ca2fcd8b3659eb3bd9dd2d";

    fn hash(json: &str) -> String {
        compute_manifest_sha256_json(json).expect("manifest JSON should hash")
    }

    #[test]
    fn manifest_hash_matches_production_registry_fixture() {
        let digest = hash(EXAMPLE_MANIFEST);
        assert_eq!(digest, EXAMPLE_HASH);
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "expected lowercase hex, got {digest}"
        );
    }

    #[test]
    fn manifest_hash_ignores_key_order_and_whitespace() {
        let value: serde_json::Value =
            serde_json::from_str(EXAMPLE_MANIFEST).expect("fixture is JSON");

        // serde_json's default map is a BTreeMap, so re-serialization sorts keys
        // and drops whitespace: physically different bytes, same object.
        let reordered = serde_json::to_string(&value).expect("serialize");
        assert_ne!(reordered, EXAMPLE_MANIFEST.trim());
        assert_eq!(hash(&reordered), hash(EXAMPLE_MANIFEST));

        let pretty = format!(
            "  {}\n",
            serde_json::to_string_pretty(&value).expect("pretty")
        );
        assert_ne!(pretty, EXAMPLE_MANIFEST);
        assert_eq!(hash(&pretty), hash(EXAMPLE_MANIFEST));
    }

    #[test]
    fn manifest_hash_changes_with_content() {
        let renamed =
            EXAMPLE_MANIFEST.replace("Example Registry Agent", "Example Registry Agent v2");
        assert_ne!(hash(&renamed), hash(EXAMPLE_MANIFEST));

        let removed_tool = EXAMPLE_MANIFEST.replace("\"tools\": [\"echo\"]", "\"tools\": []");
        assert_ne!(hash(&removed_tool), hash(EXAMPLE_MANIFEST));
    }

    #[test]
    fn canonical_json_sorts_keys_and_normalizes_numbers() {
        let value = serde_json::json!({
            "b": 1.0,
            "a": {"z": [true, null, 2], "a": 1.5},
            "m": "x"
        });
        assert_eq!(
            canonicalize_json(&value),
            r#"{"a":{"a":1.5,"z":[true,null,2]},"b":1,"m":"x"}"#
        );
    }

    #[test]
    fn json_hash_preserves_unknown_fields() {
        let mut value: serde_json::Value =
            serde_json::from_str(EXAMPLE_MANIFEST).expect("fixture is JSON");
        value["unknown_future_field"] = serde_json::json!(42);
        let json = serde_json::to_string(&value).expect("serialize");

        assert_ne!(
            hash(&json),
            hash(EXAMPLE_MANIFEST),
            "unknown publisher data must change the hash"
        );
        // Registry listings must hash the JSON text: the typed manifest has no
        // field for this, so a typed hash could not cover publisher data.
        let manifest = AgentManifest::parse(EXAMPLE_MANIFEST).expect("parse fixture");
        assert_eq!(manifest.id, "rawmate/example-registry");
    }

    #[test]
    fn invalid_json_is_a_manifest_error() {
        assert!(matches!(
            compute_manifest_sha256_json("{not json"),
            Err(ManifestError::InvalidJson(_))
        ));
    }
}
