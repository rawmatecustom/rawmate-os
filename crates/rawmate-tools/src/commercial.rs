//! Quote-intake + negotiation tools: local business records backed by
//! `rawmate-memory` KV. These complete the sourcing loop — an RFQ becomes a
//! stored record, supplier replies become normalized quotes, quotes get
//! ranked against the RFQ budget, and counter-offers are checked against a
//! buyer mandate before anything is drafted for approval.
//!
//! Persistence (all local, private):
//! - `rfq:{rfq_id}`            → [`RfqRecord`] JSON
//! - `rfq:{rfq_id}:quotes`     → `Vec<StoredQuote>` JSON
//! - `negotiation:{session_id}` → [`NegotiationSessionState`] JSON
//!
//! These are LOCAL business records, so — like the directory tools — they
//! require no permission scope; they still pass through the manifest
//! `tools` allowlist and `events_emitted` gate. Money is integer minor
//! units everywhere; floats are rejected.
//!
//! Domain reuse: money math goes through `rawmate-domain` helpers
//! (`normalize_currency`, `order_totals`). The full domain
//! `NegotiationSession`/`NegotiationMandate` types were NOT reused: they are
//! state machines over `EntityCore`/`TransitionCmd` with mandatory incoterm
//! allowlists and floor/ceiling semantics that do not map onto the KV-backed,
//! agent-facing mandate shape used here (optional payment-terms/moq bounds,
//! ceiling-only). The mandate checks below mirror `NegotiationMandate`'s
//! semantics (ceiling, currency, lead-time, allowed terms) as pure helpers.

use crate::{arg_str, obj_schema, optional_str};
use async_trait::async_trait;
use rawmate_agent_protocol::{
    EventEnvelope, LicenseScope, Provenance, ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{Tool, ToolContext, ToolError};
use rawmate_domain::{normalize_currency, order_totals};
use rawmate_memory::Memory;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

// ---------------------------------------------------------------- records

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RfqLine {
    pub description: String,
    pub quantity: i64,
    pub unit: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RfqRecord {
    pub rfq_id: String,
    pub title: String,
    pub lines: Vec<RfqLine>,
    #[serde(default)]
    pub budget_total_minor: Option<i64>,
    #[serde(default)]
    pub budget_currency: Option<String>,
    #[serde(default)]
    pub delivery_location: Option<String>,
    #[serde(default)]
    pub needed_by: Option<String>,
    #[serde(default)]
    pub quality_notes: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredQuoteLine {
    pub description: String,
    pub quantity: i64,
    pub unit: String,
    pub unit_price_minor: i64,
    pub extended_minor: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredQuote {
    pub rfq_id: String,
    pub supplier_name: String,
    #[serde(default)]
    pub supplier_domain: Option<String>,
    #[serde(default)]
    pub supplier_contact: Option<String>,
    pub lines: Vec<StoredQuoteLine>,
    /// Single currency for the whole quote (lines + freight).
    pub currency: String,
    /// Sum of line extended amounts, before freight.
    pub subtotal_minor: i64,
    #[serde(default)]
    pub freight_minor: i64,
    /// Landed total: `subtotal_minor + freight_minor`.
    pub total_minor: i64,
    #[serde(default)]
    pub payment_terms: Option<String>,
    #[serde(default)]
    pub lead_time_days: Option<i64>,
    #[serde(default)]
    pub incoterms: Option<String>,
    #[serde(default)]
    pub valid_until: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    /// The supplier's own quote reference, when they gave one.
    #[serde(default)]
    pub quote_ref: Option<String>,
    pub received_at: String,
}

/// Buyer-side negotiation bounds. Ceiling-only by design: there is no floor
/// (a cheaper quote is never a problem) and optional term allowlists only
/// constrain when the supplier actually states a term.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NegotiationMandateRecord {
    pub max_total_minor: i64,
    pub currency: String,
    #[serde(default)]
    pub max_lead_time_days: Option<i64>,
    #[serde(default)]
    pub allowed_payment_terms: Vec<String>,
    #[serde(default)]
    pub allowed_inco_terms: Vec<String>,
    #[serde(default)]
    pub max_moq: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NegotiationProposalRecord {
    pub round: u32,
    pub total_minor: i64,
    pub currency: String,
    #[serde(default)]
    pub payment_terms: Option<String>,
    #[serde(default)]
    pub lead_time_days: Option<i64>,
    #[serde(default)]
    pub incoterms: Option<String>,
    #[serde(default)]
    pub moq: Option<i64>,
    pub within_mandate: bool,
    pub recommendation: String,
    pub violations: Vec<String>,
    pub evaluated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NegotiationSessionState {
    pub session_id: String,
    pub rfq_id: String,
    pub supplier_name: String,
    #[serde(default)]
    pub quote_ref: Option<String>,
    pub mandate: NegotiationMandateRecord,
    /// Anchor price: the stored quote total when `quote_ref` matched, else
    /// the mandate ceiling.
    #[serde(default)]
    pub anchor_total_minor: Option<i64>,
    pub status: String,
    /// Number of proposals evaluated so far.
    pub round: u32,
    #[serde(default)]
    pub proposals: Vec<NegotiationProposalRecord>,
    pub created_at: String,
}

// ---------------------------------------------------------------- store

/// Shared KV-backed store for the commercial tools. Wraps `Arc<Memory>`;
/// tools are `Arc`'d singletons so one store per registry is enough.
pub struct CommercialStore {
    memory: Arc<Memory>,
    installation_id: Option<String>,
}

impl CommercialStore {
    pub fn new(memory: Arc<Memory>, installation_id: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            memory,
            installation_id,
        })
    }

    fn get_typed<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, ToolError> {
        self.memory
            .kv_get_typed(key)
            .map_err(|e| ToolError::Failed(format!("kv read '{key}': {e}")))
    }

    fn set_typed<T: Serialize>(&self, key: &str, value: &T) -> Result<(), ToolError> {
        self.memory
            .kv_set_typed(key, value)
            .map_err(|e| ToolError::Failed(format!("kv write '{key}': {e}")))
    }

    fn rfq_key(rfq_id: &str) -> String {
        format!("rfq:{rfq_id}")
    }

    fn quotes_key(rfq_id: &str) -> String {
        format!("rfq:{rfq_id}:quotes")
    }

    fn negotiation_key(session_id: &str) -> String {
        format!("negotiation:{session_id}")
    }

    fn get_rfq(&self, rfq_id: &str) -> Result<Option<RfqRecord>, ToolError> {
        self.get_typed(&Self::rfq_key(rfq_id))
    }

    fn require_rfq(&self, rfq_id: &str) -> Result<RfqRecord, ToolError> {
        self.get_rfq(rfq_id)?.ok_or_else(|| {
            ToolError::Failed(format!("rfq '{rfq_id}' not found — call rfq_create first"))
        })
    }

    fn get_quotes(&self, rfq_id: &str) -> Result<Vec<StoredQuote>, ToolError> {
        Ok(self
            .get_typed(&Self::quotes_key(rfq_id))?
            .unwrap_or_default())
    }

    fn get_session(&self, session_id: &str) -> Result<Option<NegotiationSessionState>, ToolError> {
        self.get_typed(&Self::negotiation_key(session_id))
    }

    /// Emit one private business event. Sink/validation failures are
    /// telemetry-only (same convention as `send_email`'s event write) — the
    /// tool result is the source of truth.
    async fn emit(
        &self,
        ctx: &ToolContext,
        event_type: &str,
        entity_type: &str,
        entity_id: &str,
        payload: Value,
    ) {
        let mut env = EventEnvelope::new(
            ctx.agent_id.clone(),
            Some(ctx.agent_version.clone()),
            event_type,
            entity_type,
            entity_id,
            payload,
            Provenance {
                source: format!("{}/{}", ctx.agent_id, ctx.agent_version),
                method: ProvenanceMethod::UserInput,
                evidence_refs: Vec::new(),
                confidence: None,
                inferred: false,
            },
            Visibility::Private,
        );
        env.license_scope = LicenseScope::Private;
        env.installation_id = self.installation_id.clone();
        if let Err(e) = env.validate() {
            tracing::warn!("{event_type} envelope invalid: {e}");
            return;
        }
        if let Err(e) = ctx.events.emit(env).await {
            tracing::warn!("{event_type} event emit failed: {e}");
        }
    }
}

// ---------------------------------------------------------------- arg helpers

fn opt_i64(args: &Value, key: &str) -> Result<Option<i64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| ToolError::InvalidArgs(format!("'{key}' must be an integer"))),
    }
}

fn arg_bool(args: &Value, key: &str) -> Result<bool, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(ToolError::InvalidArgs(format!("'{key}' must be a boolean"))),
    }
}

/// Slug-safe id: letters/digits plus `-`, `_`, `.`; no leading dash.
fn slug_arg(args: &Value, key: &str) -> Result<String, ToolError> {
    let s = arg_str(args, key)?;
    let ok = !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        return Err(ToolError::InvalidArgs(format!(
            "'{key}' must be a slug (a-z0-9 plus - _ .), got '{s}'"
        )));
    }
    Ok(s)
}

fn req_lines_array<'a>(args: &'a Value, key: &str) -> Result<&'a Vec<Value>, ToolError> {
    args.get(key)
        .and_then(|v| v.as_array())
        .ok_or_else(|| ToolError::InvalidArgs(format!("'{key}' must be an array")))
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn currency_of(v: Option<&str>, context: &str) -> Result<String, ToolError> {
    let raw = v.ok_or_else(|| {
        ToolError::InvalidArgs(format!("{context}: 'currency' is required (ISO 4217)"))
    })?;
    normalize_currency(raw).map_err(|e| ToolError::InvalidArgs(e.to_string()))
}

/// Currency minor-unit exponent for converting a major-unit amount.
/// Covers the common cases; anything else defaults to 2.
fn currency_exponent(currency: &str) -> u32 {
    match currency {
        "BHD" | "JOD" | "KWD" | "OMR" | "TND" => 3,
        "JPY" | "KRW" | "VND" | "CLP" | "ISK" | "PYG" | "RWF" | "UGX" | "XAF" | "XOF" | "XPF" => 0,
        _ => 2,
    }
}

/// Parse a major-unit money amount (`max_total`, `budget_total`) into minor
/// units. Accepts an integer JSON number (major units) or a decimal string
/// like `"1250.50"`. Floats and over-precise strings are rejected — money is
/// integer minor units end to end.
fn major_to_minor(value: &Value, currency: &str, key: &str) -> Result<i64, ToolError> {
    let exp = currency_exponent(currency);
    let scale = 10_i64.pow(exp);
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.checked_mul(scale).ok_or_else(|| {
                    ToolError::InvalidArgs(format!("'{key}' overflows in {currency}"))
                })
            } else if n.is_f64() {
                // Accept only integral floats (e.g. 1250.0); reject 1250.5.
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.fract() == 0.0 && f >= 0.0 && f <= i64::MAX as f64 / scale as f64 {
                    Ok((f as i64) * scale)
                } else {
                    Err(ToolError::InvalidArgs(format!(
                        "'{key}' must be an integer major-unit amount or a decimal string"
                    )))
                }
            } else {
                Err(ToolError::InvalidArgs(format!("'{key}' must be a number")))
            }
        }
        Value::String(s) => {
            let s = s.trim();
            let (int_part, frac_part) = match s.split_once('.') {
                Some((i, f)) => (i, f),
                None => (s, ""),
            };
            if int_part.is_empty()
                || !int_part.chars().all(|c| c.is_ascii_digit())
                || frac_part.chars().any(|c| !c.is_ascii_digit())
                || frac_part.len() > exp as usize
            {
                return Err(ToolError::InvalidArgs(format!(
                    "'{key}' must look like '1250' or '1250.50'"
                )));
            }
            let major: i64 = int_part
                .parse()
                .map_err(|_| ToolError::InvalidArgs(format!("'{key}' is too large")))?;
            let mut minor = major
                .checked_mul(scale)
                .ok_or_else(|| ToolError::InvalidArgs(format!("'{key}' overflows")))?;
            if !frac_part.is_empty() {
                let frac: i64 = frac_part
                    .parse()
                    .map_err(|_| ToolError::InvalidArgs(format!("'{key}' fraction too long")))?;
                let padded = frac * 10_i64.pow(exp - frac_part.len() as u32);
                minor = minor
                    .checked_add(padded)
                    .ok_or_else(|| ToolError::InvalidArgs(format!("'{key}' overflows")))?;
            }
            Ok(minor)
        }
        _ => Err(ToolError::InvalidArgs(format!(
            "'{key}' must be an integer or decimal string"
        ))),
    }
}

/// Resolve a money amount given either `*_minor` (integer minor units,
/// preferred) or a major-unit `*_total`-style key parsed via
/// [`major_to_minor`]. `currency` must already be normalized.
fn money_arg(
    args: &Value,
    minor_key: &str,
    major_key: &str,
    currency: &str,
) -> Result<Option<i64>, ToolError> {
    if let Some(v) = args.get(minor_key) {
        if v.is_null() {
            return Ok(None);
        }
        return v
            .as_i64()
            .map(Some)
            .ok_or_else(|| ToolError::InvalidArgs(format!("'{minor_key}' must be an integer")));
    }
    match args.get(major_key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => major_to_minor(v, currency, major_key).map(Some),
    }
}

fn opt_str_list(args: &Value, key: &str) -> Result<Vec<String>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) if !s.trim().is_empty() => out.push(s.trim().to_string()),
                    _ => {
                        return Err(ToolError::InvalidArgs(format!(
                            "'{key}' entries must be non-empty strings"
                        )))
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(ToolError::InvalidArgs(format!("'{key}' must be an array"))),
    }
}

// ---------------------------------------------------------------- rfq_create

/// Create or update an RFQ record in local KV.
pub struct RfqCreateTool {
    store: Arc<CommercialStore>,
}

impl RfqCreateTool {
    pub fn new(store: Arc<CommercialStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for RfqCreateTool {
    fn name(&self) -> &str {
        "rfq_create"
    }
    fn description(&self) -> &str {
        "Create (or update with update:true) a local RFQ record: lines of {description, quantity, unit}, optional budget_total_minor+budget_currency (or budget_total major units), delivery_location, needed_by date, quality_notes. Stores the record so quote_submit/quote_compare can use it. Emits private event rfq.created — declare it in events_emitted."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "rfq_id": {"type": "string", "description": "Stable slug id for this RFQ, e.g. 'rfq-packaging-2026-02'"},
                "title": {"type": "string", "description": "Short RFQ title"},
                "lines": {
                    "type": "array",
                    "description": "Requested line items",
                    "items": {
                        "type": "object",
                        "properties": {
                            "description": {"type": "string"},
                            "quantity": {"type": "integer", "minimum": 1},
                            "unit": {"type": "string", "description": "unit of measure, e.g. pcs, kg, m"}
                        },
                        "required": ["description", "quantity", "unit"],
                        "additionalProperties": false
                    }
                },
                "budget_total_minor": {"type": "integer", "description": "Budget ceiling in minor units (cents). Preferred over budget_total."},
                "budget_total": {"type": ["integer", "string"], "description": "Budget in major units (e.g. 5000 or \"5000.00\") — alternative to budget_total_minor"},
                "budget_currency": {"type": "string", "description": "ISO 4217 currency for the budget, e.g. USD"},
                "delivery_location": {"type": "string"},
                "needed_by": {"type": "string", "description": "Needed-by date, e.g. 2026-03-01"},
                "quality_notes": {"type": "string"},
                "update": {"type": "boolean", "description": "Replace an existing rfq_id instead of rejecting the duplicate"}
            }),
            &["rfq_id", "title", "lines"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let rfq_id = slug_arg(&args, "rfq_id")?;
        let title = arg_str(&args, "title")?;
        if title.is_empty() {
            return Err(ToolError::InvalidArgs("'title' must not be empty".into()));
        }
        let raw_lines = req_lines_array(&args, "lines")?;
        if raw_lines.is_empty() {
            return Err(ToolError::InvalidArgs("'lines' must not be empty".into()));
        }
        let mut lines = Vec::with_capacity(raw_lines.len());
        for (i, l) in raw_lines.iter().enumerate() {
            let description = l
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError::InvalidArgs(format!("lines[{i}].description required")))?
                .to_string();
            let quantity = l.get("quantity").and_then(|v| v.as_i64()).ok_or_else(|| {
                ToolError::InvalidArgs(format!("lines[{i}].quantity must be an integer"))
            })?;
            if quantity <= 0 {
                return Err(ToolError::InvalidArgs(format!(
                    "lines[{i}].quantity must be positive"
                )));
            }
            let unit = l
                .get("unit")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError::InvalidArgs(format!("lines[{i}].unit required")))?
                .to_string();
            lines.push(RfqLine {
                description,
                quantity,
                unit,
            });
        }

        let budget_currency = match optional_str(&args, "budget_currency")? {
            Some(c) => {
                Some(normalize_currency(&c).map_err(|e| ToolError::InvalidArgs(e.to_string()))?)
            }
            None => None,
        };
        let budget_total_minor = match money_arg(
            &args,
            "budget_total_minor",
            "budget_total",
            budget_currency.as_deref().unwrap_or("USD"),
        )? {
            Some(v) if v < 0 => {
                return Err(ToolError::InvalidArgs("budget must be non-negative".into()))
            }
            other => other,
        };
        if budget_total_minor.is_some() && budget_currency.is_none() {
            return Err(ToolError::InvalidArgs(
                "budget_total requires budget_currency (ISO 4217)".into(),
            ));
        }

        let update = arg_bool(&args, "update")?;
        if self.store.get_rfq(&rfq_id)?.is_some() && !update {
            return Err(ToolError::Failed(format!(
                "rfq '{rfq_id}' already exists — pass update:true to replace it"
            )));
        }

        let record = RfqRecord {
            rfq_id: rfq_id.clone(),
            title,
            lines,
            budget_total_minor,
            budget_currency,
            delivery_location: optional_str(&args, "delivery_location")?,
            needed_by: optional_str(&args, "needed_by")?,
            quality_notes: optional_str(&args, "quality_notes")?,
            created_at: now_rfc3339(),
        };
        self.store
            .set_typed(&CommercialStore::rfq_key(&rfq_id), &record)?;

        self.store
            .emit(
                ctx,
                "rfq.created",
                "demand",
                &rfq_id,
                json!({
                    "rfq_id": record.rfq_id,
                    "title": record.title,
                    "line_count": record.lines.len(),
                    "budget_total_minor": record.budget_total_minor,
                    "budget_currency": record.budget_currency,
                    "delivery_location": record.delivery_location,
                    "needed_by": record.needed_by,
                    "updated": update,
                }),
            )
            .await;

        Ok(serde_json::to_value(&record).map_err(|e| ToolError::Failed(e.to_string()))?)
    }
}

// ---------------------------------------------------------------- quote_submit

/// Normalize a supplier reply into a stored quote on an existing RFQ.
pub struct QuoteSubmitTool {
    store: Arc<CommercialStore>,
}

impl QuoteSubmitTool {
    pub fn new(store: Arc<CommercialStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for QuoteSubmitTool {
    fn name(&self) -> &str {
        "quote_submit"
    }
    fn description(&self) -> &str {
        "Record a supplier quote reply against an existing rfq_id. lines: [{description, quantity, unit, unit_price (integer minor units), currency?}]; all line/freight currencies must match — mixed currencies are rejected. freight_cost is minor units in the quote currency. Re-submitting the same supplier_name+quote_ref replaces the earlier quote. Emits private event quote.received — declare it in events_emitted."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "rfq_id": {"type": "string", "description": "RFQ this quote answers (must exist)"},
                "supplier_name": {"type": "string", "description": "Supplier/company name as stated in the reply"},
                "supplier_domain": {"type": "string"},
                "supplier_contact": {"type": "string", "description": "Contact person/email/phone from the reply"},
                "lines": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "description": {"type": "string"},
                            "quantity": {"type": "integer", "minimum": 1},
                            "unit": {"type": "string"},
                            "unit_price": {"type": "integer", "description": "Unit price in minor units (integer; e.g. 1250 = 12.50)"},
                            "currency": {"type": "string", "description": "Optional per-line ISO currency; must match the quote currency"}
                        },
                        "required": ["description", "quantity", "unit", "unit_price"],
                        "additionalProperties": false
                    }
                },
                "currency": {"type": "string", "description": "Quote currency ISO 4217; required when lines omit per-line currency"},
                "freight_cost": {"type": "integer", "description": "Freight in minor units, quote currency (default 0)"},
                "payment_terms": {"type": "string", "description": "e.g. Net 30, 50% advance"},
                "lead_time_days": {"type": "integer", "minimum": 0},
                "incoterms": {"type": "string", "description": "e.g. FOB, CIF, DDP"},
                "valid_until": {"type": "string", "description": "Quote validity date"},
                "notes": {"type": "string"},
                "quote_ref": {"type": "string", "description": "Supplier's own quote reference number"}
            }),
            &["rfq_id", "supplier_name", "lines"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let rfq_id = slug_arg(&args, "rfq_id")?;
        self.store.require_rfq(&rfq_id)?;
        let supplier_name = arg_str(&args, "supplier_name")?;
        if supplier_name.is_empty() {
            return Err(ToolError::InvalidArgs(
                "'supplier_name' must not be empty".into(),
            ));
        }
        let raw_lines = req_lines_array(&args, "lines")?;
        if raw_lines.is_empty() {
            return Err(ToolError::InvalidArgs("'lines' must not be empty".into()));
        }

        // Resolve the single quote currency: top-level `currency` or any
        // per-line currency; every present currency must agree.
        let mut currency: Option<String> = optional_str(&args, "currency")?
            .map(|c| normalize_currency(&c))
            .transpose()
            .map_err(|e: rawmate_domain::DomainError| ToolError::InvalidArgs(e.to_string()))?;

        let mut lines = Vec::with_capacity(raw_lines.len());
        let mut pairs = Vec::with_capacity(raw_lines.len());
        for (i, l) in raw_lines.iter().enumerate() {
            let description = l
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError::InvalidArgs(format!("lines[{i}].description required")))?
                .to_string();
            let quantity = l.get("quantity").and_then(|v| v.as_i64()).ok_or_else(|| {
                ToolError::InvalidArgs(format!("lines[{i}].quantity must be an integer"))
            })?;
            let unit = l
                .get("unit")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolError::InvalidArgs(format!("lines[{i}].unit required")))?
                .to_string();
            let unit_price = l
                .get("unit_price")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| {
                    ToolError::InvalidArgs(format!(
                        "lines[{i}].unit_price must be an integer (minor units)"
                    ))
                })?;
            if let Some(c) = l.get("currency").and_then(|v| v.as_str()) {
                let c = normalize_currency(c).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
                match &currency {
                    Some(existing) if *existing != c => {
                        return Err(ToolError::InvalidArgs(format!(
                            "mixed currencies in quote: '{existing}' vs '{c}'"
                        )))
                    }
                    None => currency = Some(c),
                    _ => {}
                }
            }
            let extended = rawmate_domain::extended_minor(quantity, unit_price)
                .map_err(|e| ToolError::InvalidArgs(format!("lines[{i}]: {e}")))?;
            pairs.push((quantity, unit_price));
            lines.push(StoredQuoteLine {
                description,
                quantity,
                unit,
                unit_price_minor: unit_price,
                extended_minor: extended,
            });
        }
        let currency = currency.ok_or_else(|| {
            ToolError::InvalidArgs(
                "quote currency required: pass 'currency' or per-line 'currency'".into(),
            )
        })?;

        let freight_minor = opt_i64(&args, "freight_cost")?.unwrap_or(0);
        if freight_minor < 0 {
            return Err(ToolError::InvalidArgs(
                "'freight_cost' must be non-negative".into(),
            ));
        }
        // subtotal + freight in one currency, checked arithmetic (domain).
        let money = order_totals(&pairs, freight_minor, 0, 0, &currency)
            .map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let total_minor = money.minor_units;
        // order_totals guarantees total >= freight, so this cannot underflow.
        let subtotal_minor = total_minor - freight_minor;

        let lead_time_days = opt_i64(&args, "lead_time_days")?;
        if let Some(d) = lead_time_days {
            if d < 0 {
                return Err(ToolError::InvalidArgs(
                    "'lead_time_days' must be non-negative".into(),
                ));
            }
        }

        let quote_ref = optional_str(&args, "quote_ref")?;
        let mut quotes = self.store.get_quotes(&rfq_id)?;
        // Replace an earlier quote from the same supplier with the same
        // supplier-side reference (or same supplier when no ref is given).
        quotes.retain(|q| {
            !(q.supplier_name == supplier_name
                && match (&q.quote_ref, &quote_ref) {
                    (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                    (None, None) => true,
                    _ => false,
                })
        });
        let quote = StoredQuote {
            rfq_id: rfq_id.clone(),
            supplier_name: supplier_name.clone(),
            supplier_domain: optional_str(&args, "supplier_domain")?,
            supplier_contact: optional_str(&args, "supplier_contact")?,
            lines,
            currency: currency.clone(),
            subtotal_minor,
            freight_minor,
            total_minor,
            payment_terms: optional_str(&args, "payment_terms")?,
            lead_time_days,
            incoterms: optional_str(&args, "incoterms")?,
            valid_until: optional_str(&args, "valid_until")?,
            notes: optional_str(&args, "notes")?,
            quote_ref,
            received_at: now_rfc3339(),
        };
        quotes.push(quote.clone());
        self.store
            .set_typed(&CommercialStore::quotes_key(&rfq_id), &quotes)?;

        let entity_id = quote
            .supplier_domain
            .clone()
            .unwrap_or_else(|| supplier_name.to_lowercase().replace(' ', "-"));
        self.store
            .emit(
                ctx,
                "quote.received",
                "supplier",
                &entity_id,
                json!({
                    "rfq_id": rfq_id,
                    "supplier_name": quote.supplier_name,
                    "supplier_domain": quote.supplier_domain,
                    "quote_ref": quote.quote_ref,
                    "currency": quote.currency,
                    "subtotal_minor": quote.subtotal_minor,
                    "freight_minor": quote.freight_minor,
                    "total_minor": quote.total_minor,
                    "lead_time_days": quote.lead_time_days,
                    "payment_terms": quote.payment_terms,
                    "incoterms": quote.incoterms,
                }),
            )
            .await;

        Ok(serde_json::to_value(&quote).map_err(|e| ToolError::Failed(e.to_string()))?)
    }
}

// ---------------------------------------------------------------- quote_list

/// List stored quotes for an RFQ (insertion order, oldest first).
pub struct QuoteListTool {
    store: Arc<CommercialStore>,
}

impl QuoteListTool {
    pub fn new(store: Arc<CommercialStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for QuoteListTool {
    fn name(&self) -> &str {
        "quote_list"
    }
    fn description(&self) -> &str {
        "List all stored supplier quotes for an rfq_id (oldest first) with totals, currency, lead time, payment terms, and incoterms. Read-only local KV lookup."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "rfq_id": {"type": "string", "description": "RFQ whose quotes to list"}
            }),
            &["rfq_id"],
        )
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        let rfq_id = slug_arg(&args, "rfq_id")?;
        self.store.require_rfq(&rfq_id)?;
        let quotes = self.store.get_quotes(&rfq_id)?;
        let rows: Vec<Value> = quotes
            .iter()
            .map(|q| {
                json!({
                    "supplier_name": q.supplier_name,
                    "supplier_domain": q.supplier_domain,
                    "quote_ref": q.quote_ref,
                    "currency": q.currency,
                    "subtotal_minor": q.subtotal_minor,
                    "freight_minor": q.freight_minor,
                    "total_minor": q.total_minor,
                    "lead_time_days": q.lead_time_days,
                    "payment_terms": q.payment_terms,
                    "incoterms": q.incoterms,
                    "valid_until": q.valid_until,
                    "received_at": q.received_at,
                })
            })
            .collect();
        Ok(json!({ "rfq_id": rfq_id, "count": rows.len(), "quotes": rows }))
    }
}

// ---------------------------------------------------------------- quote_compare

/// Rank stored quotes for an RFQ against its budget.
pub struct QuoteCompareTool {
    store: Arc<CommercialStore>,
}

impl QuoteCompareTool {
    pub fn new(store: Arc<CommercialStore>) -> Self {
        Self { store }
    }
}

#[derive(Clone)]
struct RankedQuote<'a> {
    quote: &'a StoredQuote,
    landed_minor: i64,
    budget_variance_minor: Option<i64>,
    budget_variance_pct: Option<f64>,
    within_budget: Option<bool>,
}

#[async_trait]
impl Tool for QuoteCompareTool {
    fn name(&self) -> &str {
        "quote_compare"
    }
    fn description(&self) -> &str {
        "Rank the stored quotes for an rfq_id against the RFQ budget (or budget_total_minor/budget_total + budget_currency args). landed = total incl. freight; sorted by within-budget first, then landed cost, then lead time. Emits private event quote.compared — declare it in events_emitted. Pure local computation, deterministic."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "rfq_id": {"type": "string"},
                "budget_total_minor": {"type": "integer", "description": "Override budget in minor units"},
                "budget_total": {"type": ["integer", "string"], "description": "Override budget in major units"},
                "budget_currency": {"type": "string", "description": "ISO 4217; required with a budget override"}
            }),
            &["rfq_id"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let rfq_id = slug_arg(&args, "rfq_id")?;
        let rfq = self.store.require_rfq(&rfq_id)?;
        let quotes = self.store.get_quotes(&rfq_id)?;
        if quotes.is_empty() {
            return Ok(json!({
                "rfq_id": rfq_id,
                "count": 0,
                "quotes": [],
                "best_value": null,
                "message": "No quotes stored for this RFQ yet — use quote_submit."
            }));
        }

        // Budget: args override the RFQ's stored budget.
        let override_currency = optional_str(&args, "budget_currency")?
            .map(|c| normalize_currency(&c))
            .transpose()
            .map_err(|e: rawmate_domain::DomainError| ToolError::InvalidArgs(e.to_string()))?;
        let (budget_minor, budget_currency) = if args.get("budget_total_minor").is_some()
            || args.get("budget_total").is_some()
        {
            let cur = override_currency.clone().ok_or_else(|| {
                ToolError::InvalidArgs("budget override requires budget_currency (ISO 4217)".into())
            })?;
            let minor = money_arg(&args, "budget_total_minor", "budget_total", &cur)?
                .ok_or_else(|| ToolError::InvalidArgs("budget override amount missing".into()))?;
            if minor < 0 {
                return Err(ToolError::InvalidArgs("budget must be non-negative".into()));
            }
            (Some(minor), Some(cur))
        } else {
            (rfq.budget_total_minor, rfq.budget_currency.clone())
        };

        let mut ranked: Vec<RankedQuote> = quotes
            .iter()
            .map(|q| {
                let landed = q.total_minor; // total_minor already includes freight
                let (variance, pct, within) = match (&budget_minor, &budget_currency) {
                    (Some(b), Some(bc)) if *bc == q.currency => {
                        let v = landed - *b;
                        let p = if *b != 0 {
                            Some(v as f64 / *b as f64 * 100.0)
                        } else {
                            None
                        };
                        (Some(v), p, Some(v <= 0))
                    }
                    _ => (None, None, None),
                };
                RankedQuote {
                    quote: q,
                    landed_minor: landed,
                    budget_variance_minor: variance,
                    budget_variance_pct: pct,
                    within_budget: within,
                }
            })
            .collect();

        // within_budget: true first, then false, then unknown (None) last.
        ranked.sort_by(|a, b| {
            fn rank(w: Option<bool>) -> u8 {
                match w {
                    Some(true) => 0,
                    Some(false) => 1,
                    None => 2,
                }
            }
            rank(a.within_budget)
                .cmp(&rank(b.within_budget))
                .then(a.landed_minor.cmp(&b.landed_minor))
                .then(
                    a.quote
                        .lead_time_days
                        .unwrap_or(i64::MAX)
                        .cmp(&b.quote.lead_time_days.unwrap_or(i64::MAX)),
                )
                .then(a.quote.supplier_name.cmp(&b.quote.supplier_name))
        });

        let best_value = if ranked.is_empty() {
            None
        } else {
            Some(0usize)
        };
        let rows: Vec<Value> = ranked
            .iter()
            .enumerate()
            .map(|(i, r)| {
                json!({
                    "rank": i + 1,
                    "supplier_name": r.quote.supplier_name,
                    "supplier_domain": r.quote.supplier_domain,
                    "quote_ref": r.quote.quote_ref,
                    "currency": r.quote.currency,
                    "total_minor": r.quote.total_minor,
                    "freight_minor": r.quote.freight_minor,
                    "landed_minor": r.landed_minor,
                    "lead_time_days": r.quote.lead_time_days,
                    "payment_terms": r.quote.payment_terms,
                    "incoterms": r.quote.incoterms,
                    "valid_until": r.quote.valid_until,
                    "budget_variance_minor": r.budget_variance_minor,
                    "budget_variance_pct": r.budget_variance_pct,
                    "within_budget": r.within_budget,
                })
            })
            .collect();

        self.store
            .emit(
                ctx,
                "quote.compared",
                "demand",
                &rfq_id,
                json!({
                    "rfq_id": rfq_id,
                    "budget_total_minor": budget_minor,
                    "budget_currency": budget_currency,
                    "count": ranked.len(),
                    "ranked": ranked
                        .iter()
                        .map(|r| json!({
                            "supplier": r.quote.supplier_name,
                            "domain": r.quote.supplier_domain,
                            "landed_minor": r.landed_minor,
                            "currency": r.quote.currency,
                            "within_budget": r.within_budget,
                        }))
                        .collect::<Vec<_>>(),
                    "best_value_rank": best_value.map(|i| i + 1),
                }),
            )
            .await;

        Ok(json!({
            "rfq_id": rfq_id,
            "budget_total_minor": budget_minor,
            "budget_currency": budget_currency,
            "count": rows.len(),
            "quotes": rows,
            "best_value": best_value,
        }))
    }
}

// ---------------------------------------------------------------- negotiation_open

/// Open a negotiation session against a stored quote / mandate.
pub struct NegotiationOpenTool {
    store: Arc<CommercialStore>,
}

impl NegotiationOpenTool {
    pub fn new(store: Arc<CommercialStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for NegotiationOpenTool {
    fn name(&self) -> &str {
        "negotiation_open"
    }
    fn description(&self) -> &str {
        "Open a local negotiation session for one supplier on an RFQ. mandate: {max_total_minor (preferred) or max_total major units, currency (ISO 4217), max_lead_time_days?, allowed_payment_terms?, allowed_inco_terms?, max_moq?}. The anchor is the stored quote total when quote_ref matches a submitted quote, else the mandate ceiling. Emits private event negotiation.opened — declare it in events_emitted."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "session_id": {"type": "string", "description": "Slug id for this negotiation, e.g. 'neg-acme-packaging'"},
                "rfq_id": {"type": "string"},
                "supplier_name": {"type": "string", "description": "Must match the supplier_name used in quote_submit"},
                "quote_ref": {"type": "string", "description": "Optional supplier quote ref to anchor on"},
                "mandate": {
                    "type": "object",
                    "properties": {
                        "max_total_minor": {"type": "integer", "description": "Highest total the buyer will pay, minor units"},
                        "max_total": {"type": ["integer", "string"], "description": "Same ceiling in major units"},
                        "currency": {"type": "string", "description": "ISO 4217"},
                        "max_lead_time_days": {"type": "integer", "minimum": 0},
                        "allowed_payment_terms": {"type": "array", "items": {"type": "string"}},
                        "allowed_inco_terms": {"type": "array", "items": {"type": "string"}},
                        "max_moq": {"type": "integer", "minimum": 0}
                    },
                    "required": ["currency"],
                    "additionalProperties": false
                }
            }),
            &["session_id", "rfq_id", "supplier_name", "mandate"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let session_id = slug_arg(&args, "session_id")?;
        let rfq_id = slug_arg(&args, "rfq_id")?;
        let supplier_name = arg_str(&args, "supplier_name")?;
        if supplier_name.is_empty() {
            return Err(ToolError::InvalidArgs(
                "'supplier_name' must not be empty".into(),
            ));
        }
        let mandate_v = args
            .get("mandate")
            .ok_or_else(|| ToolError::InvalidArgs("'mandate' object required".into()))?;
        let currency = currency_of(
            mandate_v.get("currency").and_then(|v| v.as_str()),
            "mandate",
        )?;
        let max_total_minor = money_arg(mandate_v, "max_total_minor", "max_total", &currency)?
            .ok_or_else(|| {
                ToolError::InvalidArgs("mandate requires max_total_minor or max_total".into())
            })?;
        if max_total_minor <= 0 {
            return Err(ToolError::InvalidArgs(
                "mandate max_total must be positive".into(),
            ));
        }
        let max_lead_time_days = opt_i64(mandate_v, "max_lead_time_days")?;
        if let Some(d) = max_lead_time_days {
            if d < 0 {
                return Err(ToolError::InvalidArgs(
                    "max_lead_time_days must be non-negative".into(),
                ));
            }
        }
        let max_moq = opt_i64(mandate_v, "max_moq")?;
        if let Some(m) = max_moq {
            if m < 0 {
                return Err(ToolError::InvalidArgs(
                    "max_moq must be non-negative".into(),
                ));
            }
        }
        let mandate = NegotiationMandateRecord {
            max_total_minor,
            currency: currency.clone(),
            max_lead_time_days,
            allowed_payment_terms: opt_str_list(mandate_v, "allowed_payment_terms")?,
            allowed_inco_terms: opt_str_list(mandate_v, "allowed_inco_terms")?,
            max_moq,
        };

        if self.store.get_session(&session_id)?.is_some() {
            return Err(ToolError::Failed(format!(
                "negotiation session '{session_id}' already exists"
            )));
        }

        // Anchor: the stored quote total when quote_ref resolves, else the
        // mandate ceiling.
        let quote_ref = optional_str(&args, "quote_ref")?;
        let anchor_total_minor = if let Some(reference) = &quote_ref {
            self.store
                .get_quotes(&rfq_id)?
                .into_iter()
                .find(|q| {
                    q.supplier_name == supplier_name
                        && q.quote_ref
                            .as_deref()
                            .is_some_and(|r| r.eq_ignore_ascii_case(reference))
                })
                .map(|q| q.total_minor)
        } else {
            None
        }
        .or(Some(max_total_minor));

        let state = NegotiationSessionState {
            session_id: session_id.clone(),
            rfq_id: rfq_id.clone(),
            supplier_name: supplier_name.clone(),
            quote_ref,
            mandate: mandate.clone(),
            anchor_total_minor,
            status: "open".to_string(),
            round: 0,
            proposals: Vec::new(),
            created_at: now_rfc3339(),
        };
        self.store
            .set_typed(&CommercialStore::negotiation_key(&session_id), &state)?;

        self.store
            .emit(
                ctx,
                "negotiation.opened",
                "negotiation",
                &session_id,
                json!({
                    "session_id": session_id,
                    "rfq_id": rfq_id,
                    "supplier_name": supplier_name,
                    "quote_ref": state.quote_ref,
                    "anchor_total_minor": state.anchor_total_minor,
                    "mandate": {
                        "max_total_minor": mandate.max_total_minor,
                        "currency": mandate.currency,
                        "max_lead_time_days": mandate.max_lead_time_days,
                        "allowed_payment_terms": mandate.allowed_payment_terms,
                        "allowed_inco_terms": mandate.allowed_inco_terms,
                        "max_moq": mandate.max_moq,
                    },
                }),
            )
            .await;

        Ok(serde_json::to_value(&state).map_err(|e| ToolError::Failed(e.to_string()))?)
    }
}

// ---------------------------------------------------------------- negotiation_evaluate

/// Evaluate a supplier counter-proposal against a stored mandate.
pub struct NegotiationEvaluateTool {
    store: Arc<CommercialStore>,
}

impl NegotiationEvaluateTool {
    pub fn new(store: Arc<CommercialStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for NegotiationEvaluateTool {
    fn name(&self) -> &str {
        "negotiation_evaluate"
    }
    fn description(&self) -> &str {
        "Evaluate a supplier counter-proposal {total_minor (preferred) or total, currency, payment_terms?, lead_time_days?, incoterms?, moq?} against a negotiation_open session's mandate. Returns within_mandate, violations[], acceptable_range, and recommendation accept|counter|reject with a counter_hint. Records the round and emits private event negotiation.round — declare it in events_emitted."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "session_id": {"type": "string"},
                "proposal": {
                    "type": "object",
                    "properties": {
                        "total_minor": {"type": "integer", "description": "Proposed total in minor units"},
                        "total": {"type": ["integer", "string"], "description": "Same amount in major units (alternative to total_minor)"},
                        "currency": {"type": "string", "description": "ISO 4217"},
                        "payment_terms": {"type": "string"},
                        "lead_time_days": {"type": "integer", "minimum": 0},
                        "incoterms": {"type": "string"},
                        "moq": {"type": "integer", "minimum": 0}
                    },
                    "required": ["currency"],
                    "additionalProperties": false
                }
            }),
            &["session_id", "proposal"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let session_id = slug_arg(&args, "session_id")?;
        let proposal_v = args
            .get("proposal")
            .ok_or_else(|| ToolError::InvalidArgs("'proposal' object required".into()))?;
        let currency = currency_of(
            proposal_v.get("currency").and_then(|v| v.as_str()),
            "proposal",
        )?;

        let mut session = self.store.get_session(&session_id)?.ok_or_else(|| {
            ToolError::Failed(format!(
                "negotiation session '{session_id}' not found — call negotiation_open first"
            ))
        })?;

        // Proposal total: total_minor preferred; `total` is major units.
        let total_minor =
            money_arg(proposal_v, "total_minor", "total", &currency)?.ok_or_else(|| {
                ToolError::InvalidArgs("proposal requires total_minor or total".into())
            })?;
        if total_minor < 0 {
            return Err(ToolError::InvalidArgs(
                "proposal total must be non-negative".into(),
            ));
        }

        let payment_terms = optional_str(proposal_v, "payment_terms")?;
        let lead_time_days = opt_i64(proposal_v, "lead_time_days")?;
        let incoterms = optional_str(proposal_v, "incoterms")?;
        let moq = opt_i64(proposal_v, "moq")?;

        let mandate = &session.mandate;
        let mut violations: Vec<String> = Vec::new();

        if currency != mandate.currency {
            violations.push(format!(
                "currency mismatch: proposal {currency} vs mandate {}",
                mandate.currency
            ));
        }
        if total_minor > mandate.max_total_minor {
            violations.push(format!(
                "total {total_minor} exceeds mandate max {}",
                mandate.max_total_minor
            ));
        }
        if let (Some(max), Some(d)) = (mandate.max_lead_time_days, lead_time_days) {
            if d > max {
                violations.push(format!("lead time {d}d exceeds mandate max {max}d"));
            }
        }
        if let Some(terms) = &payment_terms {
            if !mandate.allowed_payment_terms.is_empty()
                && !mandate
                    .allowed_payment_terms
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(terms))
            {
                violations.push(format!(
                    "payment terms '{terms}' not in allowed list {:?}",
                    mandate.allowed_payment_terms
                ));
            }
        }
        if let Some(incoterm) = &incoterms {
            if !mandate.allowed_inco_terms.is_empty()
                && !mandate
                    .allowed_inco_terms
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(incoterm))
            {
                violations.push(format!(
                    "incoterm '{incoterm}' not in allowed list {:?}",
                    mandate.allowed_inco_terms
                ));
            }
        }
        if let (Some(max), Some(m)) = (mandate.max_moq, moq) {
            if m > max {
                violations.push(format!("MOQ {m} exceeds mandate max {max}"));
            }
        }

        let within_mandate = violations.is_empty();
        // Recommendation: accept inside the mandate; counter when the ONLY
        // problem is a total up to 15% over the ceiling (suggest the ceiling
        // itself); anything else is a reject.
        let (recommendation, counter_hint) = if within_mandate {
            ("accept".to_string(), None)
        } else {
            let only_total_over = violations.len() == 1
                && total_minor > mandate.max_total_minor
                && currency == mandate.currency
                && total_minor * 100 <= mandate.max_total_minor.saturating_mul(115);
            if only_total_over {
                (
                    "counter".to_string(),
                    Some(format!(
                        "counter at {} {} or lower",
                        mandate.max_total_minor, mandate.currency
                    )),
                )
            } else {
                ("reject".to_string(), None)
            }
        };

        let round = session.round + 1;
        session.round = round;
        session.proposals.push(NegotiationProposalRecord {
            round,
            total_minor,
            currency: currency.clone(),
            payment_terms: payment_terms.clone(),
            lead_time_days,
            incoterms: incoterms.clone(),
            moq,
            within_mandate,
            recommendation: recommendation.clone(),
            violations: violations.clone(),
            evaluated_at: now_rfc3339(),
        });
        self.store
            .set_typed(&CommercialStore::negotiation_key(&session_id), &session)?;

        self.store
            .emit(
                ctx,
                "negotiation.round",
                "negotiation",
                &session_id,
                json!({
                    "session_id": session_id,
                    "rfq_id": session.rfq_id,
                    "supplier_name": session.supplier_name,
                    "round": round,
                    "total_minor": total_minor,
                    "currency": currency,
                    "within_mandate": within_mandate,
                    "recommendation": recommendation,
                    "violations": violations,
                }),
            )
            .await;

        Ok(json!({
            "session_id": session_id,
            "round": round,
            "within_mandate": within_mandate,
            "violations": violations,
            "acceptable_range": {
                "max_total_minor": mandate.max_total_minor,
                "currency": mandate.currency,
            },
            "recommendation": recommendation,
            "counter_hint": counter_hint,
        }))
    }
}

// ---------------------------------------------------------------- registry

/// All commercial (quote-intake + negotiation) tools sharing one store.
pub fn commercial_tools(store: Arc<CommercialStore>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(RfqCreateTool::new(store.clone())),
        Arc::new(QuoteSubmitTool::new(store.clone())),
        Arc::new(QuoteListTool::new(store.clone())),
        Arc::new(QuoteCompareTool::new(store.clone())),
        Arc::new(NegotiationOpenTool::new(store.clone())),
        Arc::new(NegotiationEvaluateTool::new(store)),
    ]
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_sdk::{AlwaysApprove, CollectingSink};

    struct Ctx {
        ctx: ToolContext,
        sink: Arc<CollectingSink>,
    }

    impl Ctx {
        fn new() -> Self {
            let sink = Arc::new(CollectingSink::default());
            Self {
                ctx: ToolContext {
                    agent_id: "test/commercial".into(),
                    agent_version: "0.1.0".into(),
                    events: sink.clone(),
                    approvals: Arc::new(AlwaysApprove),
                    http: reqwest::Client::new(),
                },
                sink,
            }
        }
    }

    fn harness() -> (Arc<CommercialStore>, Ctx) {
        let memory = Arc::new(Memory::in_memory().unwrap());
        let store = CommercialStore::new(memory, Some("test-install".into()));
        (store, Ctx::new())
    }

    fn rfq_args() -> Value {
        json!({
            "rfq_id": "rfq-test-1",
            "title": "Steel brackets",
            "lines": [
                {"description": "bracket A", "quantity": 100, "unit": "pcs"},
                {"description": "bracket B", "quantity": 50, "unit": "pcs"}
            ],
            "budget_total_minor": 500000,
            "budget_currency": "USD",
            "delivery_location": "Detroit, MI"
        })
    }

    fn quote_args(rfq: &str, supplier: &str, total_line_price: i64) -> Value {
        json!({
            "rfq_id": rfq,
            "supplier_name": supplier,
            "lines": [
                {"description": "bracket A", "quantity": 100, "unit": "pcs", "unit_price": total_line_price, "currency": "USD"},
                {"description": "bracket B", "quantity": 50, "unit": "pcs", "unit_price": total_line_price, "currency": "USD"}
            ],
            "currency": "USD",
            "freight_cost": 5000,
            "lead_time_days": 21,
            "payment_terms": "Net 30",
            "incoterms": "FOB"
        })
    }

    #[tokio::test]
    async fn rfq_create_stores_and_rejects_duplicate() {
        let (store, h) = harness();
        let tool = RfqCreateTool::new(store);
        let out = tool.execute(rfq_args(), &h.ctx).await.unwrap();
        assert_eq!(out["rfq_id"], "rfq-test-1");
        assert_eq!(out["budget_total_minor"], 500000);
        assert!(tool.execute(rfq_args(), &h.ctx).await.is_err());
        // update:true replaces
        let mut upd = rfq_args();
        upd["update"] = json!(true);
        upd["title"] = json!("Steel brackets v2");
        let out = tool.execute(upd, &h.ctx).await.unwrap();
        assert_eq!(out["title"], "Steel brackets v2");
        assert_eq!(h.sink.events().len(), 2); // rfq.created x2
        assert_eq!(h.sink.events()[0].event_type, "rfq.created");
        assert_eq!(h.sink.events()[0].entity.entity_type, "demand");
        assert_eq!(
            h.sink.events()[0].visibility,
            rawmate_agent_protocol::Visibility::Private
        );
    }

    #[tokio::test]
    async fn quote_submit_math_and_currency_rules() {
        let (store, h) = harness();
        RfqCreateTool::new(store.clone())
            .execute(rfq_args(), &h.ctx)
            .await
            .unwrap();
        let tool = QuoteSubmitTool::new(store.clone());

        // missing rfq
        assert!(tool
            .execute(quote_args("rfq-nope", "Acme", 1000), &h.ctx)
            .await
            .is_err());

        // mixed currencies rejected
        let mut mixed = quote_args("rfq-test-1", "Acme", 1000);
        mixed["lines"][0]["currency"] = json!("EUR");
        assert!(tool.execute(mixed, &h.ctx).await.is_err());

        // float unit price rejected
        let mut fl = quote_args("rfq-test-1", "Acme", 1000);
        fl["lines"][0]["unit_price"] = json!(10.5);
        assert!(tool.execute(fl, &h.ctx).await.is_err());

        // happy path: 100*1000 + 50*1000 = 150000 subtotal + 5000 freight
        let out = tool
            .execute(quote_args("rfq-test-1", "Acme", 1000), &h.ctx)
            .await
            .unwrap();
        assert_eq!(out["subtotal_minor"], 150000);
        assert_eq!(out["freight_minor"], 5000);
        assert_eq!(out["total_minor"], 155000);
        assert_eq!(out["currency"], "USD");

        // same supplier + same quote_ref replaces; different ref appends
        let mut q2 = quote_args("rfq-test-1", "Acme", 900);
        q2["quote_ref"] = json!("Q-1");
        tool.execute(q2.clone(), &h.ctx).await.unwrap();
        let mut q3 = quote_args("rfq-test-1", "Acme", 800);
        q3["quote_ref"] = json!("Q-1");
        tool.execute(q3, &h.ctx).await.unwrap();
        let mut q4 = quote_args("rfq-test-1", "Acme", 700);
        q4["quote_ref"] = json!("Q-2");
        tool.execute(q4, &h.ctx).await.unwrap();
        let list = QuoteListTool::new(store.clone())
            .execute(json!({"rfq_id": "rfq-test-1"}), &h.ctx)
            .await
            .unwrap();
        // first submit (no ref) + Q-1 (replaced once) + Q-2 = 3 quotes
        assert_eq!(list["count"], 3);
    }

    #[tokio::test]
    async fn quote_compare_ranks_within_budget_first() {
        let (store, h) = harness();
        RfqCreateTool::new(store.clone())
            .execute(rfq_args(), &h.ctx)
            .await
            .unwrap();
        let submit = QuoteSubmitTool::new(store.clone());
        // Acme: cheap but slow; Beta: pricier within budget; Gamma: over budget
        let mut a = quote_args("rfq-test-1", "Acme", 500); // 75000+5000=80000... wait qty
        a["lead_time_days"] = json!(60);
        submit.execute(a, &h.ctx).await.unwrap();
        let mut b = quote_args("rfq-test-1", "Beta", 900);
        b["lead_time_days"] = json!(10);
        submit.execute(b, &h.ctx).await.unwrap();
        let mut c = quote_args("rfq-test-1", "Gamma", 3000);
        c["lead_time_days"] = json!(5);
        submit.execute(c, &h.ctx).await.unwrap();

        let out = QuoteCompareTool::new(store)
            .execute(json!({"rfq_id": "rfq-test-1"}), &h.ctx)
            .await
            .unwrap();
        // totals: Acme 100*500+50*500=75000+5000=80000; Beta 135000+5000=140000;
        // Gamma 450000+5000=455000. Budget 500000 → all within; sort by landed.
        assert_eq!(out["count"], 3);
        assert_eq!(out["quotes"][0]["supplier_name"], "Acme");
        assert_eq!(out["quotes"][0]["landed_minor"], 80000);
        assert_eq!(out["quotes"][0]["within_budget"], true);
        assert_eq!(out["best_value"], 0);
        assert!(h
            .sink
            .events()
            .iter()
            .any(|e| e.event_type == "quote.compared"));
    }

    #[tokio::test]
    async fn quote_compare_flags_over_budget_and_sorts_it_last() {
        let (store, h) = harness();
        let mut rfq = rfq_args();
        rfq["budget_total_minor"] = json!(100000); // $1000
        RfqCreateTool::new(store.clone())
            .execute(rfq, &h.ctx)
            .await
            .unwrap();
        let submit = QuoteSubmitTool::new(store.clone());
        submit
            .execute(quote_args("rfq-test-1", "Cheap", 500), &h.ctx) // 80000 <= 100000
            .await
            .unwrap();
        submit
            .execute(quote_args("rfq-test-1", "Pricey", 3000), &h.ctx) // 455000 > 100000
            .await
            .unwrap();
        let out = QuoteCompareTool::new(store)
            .execute(json!({"rfq_id": "rfq-test-1"}), &h.ctx)
            .await
            .unwrap();
        assert_eq!(out["quotes"][0]["supplier_name"], "Cheap");
        assert_eq!(out["quotes"][1]["supplier_name"], "Pricey");
        assert_eq!(out["quotes"][1]["within_budget"], false);
        assert!(out["quotes"][1]["budget_variance_minor"].as_i64().unwrap() > 0);
    }

    fn mandate() -> Value {
        json!({
            "max_total_minor": 150000,
            "currency": "USD",
            "max_lead_time_days": 30,
            "allowed_payment_terms": ["Net 30", "Net 15"],
            "allowed_inco_terms": ["FOB", "CIF"],
            "max_moq": 100
        })
    }

    async fn open_session(store: &Arc<CommercialStore>, ctx: &ToolContext) {
        NegotiationOpenTool::new(store.clone())
            .execute(
                json!({
                    "session_id": "neg-1",
                    "rfq_id": "rfq-test-1",
                    "supplier_name": "Acme",
                    "mandate": mandate()
                }),
                ctx,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn negotiation_open_and_evaluate_accept() {
        let (store, h) = harness();
        open_session(&store, &h.ctx).await;
        let tool = NegotiationEvaluateTool::new(store);
        let out = tool
            .execute(
                json!({
                    "session_id": "neg-1",
                    "proposal": {
                        "total_minor": 140000,
                        "currency": "USD",
                        "payment_terms": "net 30",
                        "lead_time_days": 25,
                        "incoterms": "FOB",
                        "moq": 50
                    }
                }),
                &h.ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["within_mandate"], true);
        assert_eq!(out["recommendation"], "accept");
        assert_eq!(out["round"], 1);
        assert!(h
            .sink
            .events()
            .iter()
            .any(|e| e.event_type == "negotiation.round"));
    }

    #[tokio::test]
    async fn negotiation_evaluate_counter_and_reject() {
        let (store, h) = harness();
        open_session(&store, &h.ctx).await;
        let tool = NegotiationEvaluateTool::new(store);
        // 160000 <= 150000*1.15=172500, only violation is total → counter
        let out = tool
            .execute(
                json!({
                    "session_id": "neg-1",
                    "proposal": {"total_minor": 160000, "currency": "USD"}
                }),
                &h.ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["recommendation"], "counter");
        assert!(out["counter_hint"].as_str().unwrap().contains("150000"));

        // way over → reject
        let out = tool
            .execute(
                json!({
                    "session_id": "neg-1",
                    "proposal": {"total_minor": 200000, "currency": "USD"}
                }),
                &h.ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["recommendation"], "reject");

        // within total but bad terms → reject (not counter)
        let out = tool
            .execute(
                json!({
                    "session_id": "neg-1",
                    "proposal": {
                        "total_minor": 100000,
                        "currency": "USD",
                        "payment_terms": "COD",
                        "lead_time_days": 60
                    }
                }),
                &h.ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["recommendation"], "reject");
        assert!(out["violations"].as_array().unwrap().len() >= 2);
        assert_eq!(out["round"], 3);
    }

    #[tokio::test]
    async fn negotiation_evaluate_missing_session_and_currency() {
        let (store, h) = harness();
        let tool = NegotiationEvaluateTool::new(store.clone());
        let err = tool
            .execute(
                json!({
                    "session_id": "neg-nope",
                    "proposal": {"total_minor": 1, "currency": "USD"}
                }),
                &h.ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");

        open_session(&store, &h.ctx).await;
        let out = tool
            .execute(
                json!({
                    "session_id": "neg-1",
                    "proposal": {"total_minor": 100000, "currency": "EUR"}
                }),
                &h.ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["within_mandate"], false);
        assert_eq!(out["recommendation"], "reject");
    }

    #[tokio::test]
    async fn kv_persistence_roundtrip() {
        let memory = Arc::new(Memory::in_memory().unwrap());
        let store = CommercialStore::new(memory.clone(), None);
        let sink: Arc<dyn rawmate_agent_sdk::EventSink> = Arc::new(CollectingSink::default());
        let ctx = ToolContext {
            agent_id: "t".into(),
            agent_version: "0".into(),
            events: sink,
            approvals: Arc::new(AlwaysApprove),
            http: reqwest::Client::new(),
        };
        RfqCreateTool::new(store.clone())
            .execute(rfq_args(), &ctx)
            .await
            .unwrap();
        QuoteSubmitTool::new(store.clone())
            .execute(quote_args("rfq-test-1", "Acme", 1000), &ctx)
            .await
            .unwrap();
        open_session(&store, &ctx).await;

        // Read straight from KV — proves the records are real JSON in Memory.
        let rfq: Option<RfqRecord> = memory.kv_get_typed("rfq:rfq-test-1").unwrap();
        assert!(rfq.is_some());
        let quotes: Option<Vec<StoredQuote>> =
            memory.kv_get_typed("rfq:rfq-test-1:quotes").unwrap();
        assert_eq!(quotes.unwrap().len(), 1);
        let sess: Option<NegotiationSessionState> =
            memory.kv_get_typed("negotiation:neg-1").unwrap();
        let sess = sess.unwrap();
        assert_eq!(sess.status, "open");
        assert_eq!(sess.mandate.max_total_minor, 150000);
        assert_eq!(sess.anchor_total_minor, Some(150000)); // mandate max (no quote_ref)

        // A second store over the same Memory sees the same data.
        let store2 = CommercialStore::new(memory, None);
        let list = QuoteListTool::new(store2)
            .execute(json!({"rfq_id": "rfq-test-1"}), &ctx)
            .await
            .unwrap();
        assert_eq!(list["count"], 1);
    }
}
