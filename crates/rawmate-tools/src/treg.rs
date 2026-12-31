//! Agent tools over the `rawmate-treg` data-provider client.
//!
//! Four tools, all backed by a shared [`rawmate_treg::TregClient`]:
//!
//! * [`TregCatalogSearchTool`] (`data_catalog_search`) — free endpoint
//!   discovery; no approval, no spend.
//! * [`TregCallTool`] (`data_call`) — generic paid endpoint call. ALWAYS
//!   goes through the [`ApprovalGate`] first; denied approvals never reach
//!   the network.
//! * [`CompanyEnrichTool`] (`company_enrich`) — the approval-gated
//!   multi-stage enrichment pipeline (company → people → email find/verify)
//!   with per-job cost ceiling and 48h cache; emits one `company.enriched`
//!   private event on completion.
//!
//! Secrets never appear here: the client resolves token env vars at call
//! time and the tools never read or forward them. Provider error bodies are
//! only surfaced when the provider marks them `user_safe`; everything else
//! is collapsed to a generic "provider error".

use crate::{arg_str, obj_schema, optional_str};
use async_trait::async_trait;
use rawmate_agent_protocol::{
    EventEnvelope, LicenseScope, Provenance, ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{Tool, ToolContext, ToolError};
use rawmate_treg::{
    domain_key, normalize_domain, EnrichOutcome, EnrichRequest, EnrichStatus, TregCallOpts,
    TregClient,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

const NOT_CONFIGURED: &str =
    "data provider is not configured: set RAWMATE_DATA_TOKEN (or legacy TREG_TOKEN) or [data_provider] token_env in rawmate.toml";

fn not_configured() -> ToolError {
    ToolError::Failed(NOT_CONFIGURED.to_string())
}

fn map_treg_err(e: rawmate_treg::TregError) -> ToolError {
    ToolError::Failed(e.to_string())
}

// ---------- data_catalog_search ----------

/// Free catalog discovery — lists provider endpoints with estimated costs so
/// the agent can pick an `endpoint_id` for `data_call`/`company_enrich`.
pub struct TregCatalogSearchTool {
    client: Arc<TregClient>,
}

impl TregCatalogSearchTool {
    pub fn new(client: Arc<TregClient>) -> Self {
        Self { client }
    }
}

fn arg_catalog_limit(args: &Value) -> Result<usize, ToolError> {
    match args.get("limit") {
        None | Some(Value::Null) => Ok(10),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|v| v.clamp(1, 25) as usize)
            .ok_or_else(|| ToolError::InvalidArgs("'limit' must be an integer".into())),
        Some(_) => Err(ToolError::InvalidArgs("'limit' must be an integer".into())),
    }
}

#[async_trait]
impl Tool for TregCatalogSearchTool {
    fn name(&self) -> &str {
        "data_catalog_search"
    }
    fn description(&self) -> &str {
        "Search the data-provider catalog for endpoints (free, no approval). Use this to discover endpoint IDs before data_call; check estimated_cost_usd — paid calls need approval."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "query": {"type": "string", "description": "Keywords, e.g. 'email verify' or 'company enrich'", "minLength": 1},
                "limit": {"type": "integer", "description": "Max results (1-25, default 10)", "minimum": 1, "maximum": 25, "default": 10}
            }),
            &["query"],
        )
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        if !self.client.is_configured() {
            return Err(not_configured());
        }
        let query = arg_str(&args, "query")?;
        let limit = arg_catalog_limit(&args)?;
        let endpoints = self
            .client
            .catalog_search(&query, limit)
            .await
            .map_err(map_treg_err)?;
        Ok(json!({
            "count": endpoints.len(),
            "endpoints": endpoints
                .iter()
                .map(|e| json!({
                    "id": e.id,
                    "name": e.name,
                    "description": e.description,
                    "method": e.method,
                    "estimated_cost_usd": e.estimated_cost_usd,
                    "price_unit": e.price_unit,
                }))
                .collect::<Vec<_>>()
        }))
    }
}

// ---------- data_call ----------

/// Generic paid endpoint call. Always gated by the approval channel BEFORE
/// any network traffic — a denied approval returns `{approved:false}` and
/// spends nothing.
pub struct TregCallTool {
    client: Arc<TregClient>,
}

impl TregCallTool {
    pub fn new(client: Arc<TregClient>) -> Self {
        Self { client }
    }
}

/// `params` must be an object with string values only (they become query
/// params); `body` is any JSON value and switches the call to POST.
fn arg_params(args: &Value) -> Result<Option<BTreeMap<String, String>>, ToolError> {
    match args.get("params") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                match v.as_str() {
                    Some(s) => {
                        out.insert(k.clone(), s.to_string());
                    }
                    None => {
                        return Err(ToolError::InvalidArgs(format!(
                            "'params.{k}' must be a string"
                        )))
                    }
                }
            }
            Ok(Some(out))
        }
        Some(_) => Err(ToolError::InvalidArgs("'params' must be an object".into())),
    }
}

fn arg_body(args: &Value) -> Result<Option<Value>, ToolError> {
    match args.get("body") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(v.clone())),
    }
}

fn arg_max_cost(args: &Value) -> Result<Option<f64>, ToolError> {
    match args.get("max_cost_usd") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match n.as_f64() {
            // Zero/negative/non-finite ceilings are meaningless — reject
            // them loudly instead of silently sending them upstream.
            Some(v) if v.is_finite() && v > 0.0 => Ok(Some(v)),
            _ => Err(ToolError::InvalidArgs(
                "'max_cost_usd' must be a positive finite number".into(),
            )),
        },
        Some(_) => Err(ToolError::InvalidArgs(
            "'max_cost_usd' must be a number".into(),
        )),
    }
}

fn arg_timeout_ms(args: &Value) -> Result<Option<u64>, ToolError> {
    match args.get("timeout_ms") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| ToolError::InvalidArgs("'timeout_ms' must be an integer".into())),
        Some(_) => Err(ToolError::InvalidArgs(
            "'timeout_ms' must be an integer".into(),
        )),
    }
}

/// Serialize a JSON value with object keys sorted recursively — a stable
/// input for hashing regardless of `preserve_order` feature unification.
fn canonical_json(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let inner = keys
                .iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()),
                        canonical_json(&map[*k])
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{inner}}}")
        }
        Value::Array(arr) => format!(
            "[{}]",
            arr.iter().map(canonical_json).collect::<Vec<_>>().join(",")
        ),
        _ => serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Deterministic idempotency key for `data_call`: identical calls (same
/// endpoint, feature, params, body) replay the stored answer instead of
/// double-charging on retry.
/// `rm-os-{sha256(endpoint_id + canon(params) + canon(body) + feature)[:24]}`.
fn default_idempotency_key(
    endpoint_id: &str,
    feature: &str,
    params: &Option<BTreeMap<String, String>>,
    body: &Option<Value>,
) -> String {
    use sha2::Digest;
    let params_json = params
        .as_ref()
        .map(|p| canonical_json(&json!(p)))
        .unwrap_or_else(|| "null".to_string());
    let body_json = body
        .as_ref()
        .map(canonical_json)
        .unwrap_or_else(|| "null".to_string());
    let mut h = sha2::Sha256::new();
    h.update(format!("{endpoint_id}{params_json}{body_json}{feature}"));
    format!("rm-os-{}", &hex::encode(h.finalize())[..24])
}

/// Render a payload for the human approval prompt: the full JSON when it
/// fits in 4000 chars, otherwise its size plus the first 1000 chars and a
/// truncation note.
fn approval_payload(v: &Value) -> String {
    let s = serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string());
    if s.chars().count() <= 4000 {
        s
    } else {
        let head: String = s.chars().take(1000).collect();
        format!("{head}…[truncated, {} bytes total]", s.len())
    }
}

#[async_trait]
impl Tool for TregCallTool {
    fn name(&self) -> &str {
        "data_call"
    }
    fn description(&self) -> &str {
        "Call a paid data-provider endpoint by ID (discovered via data_catalog_search). This spends real money from the RawMate data account — it ALWAYS requests human approval first and returns {approved:false} without calling when denied. Params are query params (GET) or a JSON body (POST). Set max_cost_usd to cap the route cost."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "endpoint_id": {"type": "string", "description": "data provider endpoint id, e.g. companies.enrich (see data_catalog_search)", "minLength": 1},
                "feature": {"type": "string", "description": "Ledger label for this call, e.g. supplier_search", "minLength": 1},
                "params": {"type": "object", "description": "Query params (string values only); ignored when body is set"},
                "body": {"description": "JSON body — its presence switches the call to POST"},
                "max_cost_usd": {"type": "number", "description": "Per-call cost ceiling sent as X-Treg-Route-Max-Cost"},
                "idempotency_key": {"type": "string", "description": "Replays return the stored answer for free; auto-generated when omitted"},
                "timeout_ms": {"type": "integer", "description": "Per-call timeout override in milliseconds"}
            }),
            &["endpoint_id", "feature"],
        )
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let endpoint_id = arg_str(&args, "endpoint_id")?;
        let feature = arg_str(&args, "feature")?;
        let params = arg_params(&args)?;
        let body = arg_body(&args)?;
        let max_cost_usd = arg_max_cost(&args)?;
        let timeout_ms = arg_timeout_ms(&args)?;
        // Deterministic key: identical calls replay the stored answer for
        // free instead of double-charging on retry. An explicit
        // `idempotency_key` arg still wins for deliberate replays.
        let idempotency_key = optional_str(&args, "idempotency_key")?
            .unwrap_or_else(|| default_idempotency_key(&endpoint_id, &feature, &params, &body));

        // Approval BEFORE any spend — denied means zero network traffic.
        let detail = format!(
            "data.call endpoint={endpoint_id} feature={feature} max_cost={} params={} body={}",
            max_cost_usd
                .map(|c| format!("${c:.4}"))
                .unwrap_or_else(|| "no cap".to_string()),
            params
                .as_ref()
                .map(|p| approval_payload(&json!(p)))
                .unwrap_or_else(|| "none".to_string()),
            body.as_ref()
                .map(approval_payload)
                .unwrap_or_else(|| "none".to_string()),
        );
        if !ctx.approvals.request("data.call", &detail).await {
            return Ok(json!({ "approved": false, "error": "approval denied" }));
        }

        let res = self
            .client
            .call(
                &endpoint_id,
                TregCallOpts {
                    feature,
                    workspace: None,
                    idempotency_key: idempotency_key.clone(),
                    max_cost_usd,
                    params,
                    body,
                    timeout_ms,
                },
            )
            .await;

        // Error hygiene: team-level 402/429 bodies can contain our balance
        // and top-up URLs — when the error is not `user_safe`, drop the raw
        // body entirely and collapse the message to a generic string.
        let data = if res.ok || res.user_safe {
            res.data.clone()
        } else {
            None
        };
        let mut out = json!({
            "ok": res.ok,
            "status": res.status,
            "data": data,
            "cost_micro": res.cost_micro,
            "call_id": res.call_id,
            "replayed": res.replayed,
            "user_safe": res.user_safe,
            // Echo the key actually sent — callers can replay deliberately.
            "idempotency_key": idempotency_key,
        });
        if let Some(code) = res.error_code.filter(|_| res.user_safe) {
            out["error_code"] = json!(code);
        }
        if let Some(msg) = res.error_message {
            out["error_message"] = json!(if res.user_safe {
                msg
            } else {
                "provider error".to_string()
            });
        }
        Ok(out)
    }
}

// ---------- company_enrich ----------

/// Approval-gated company enrichment pipeline. Runs the multi-stage
/// data-provider pipeline (profile → decision-makers → email find/verify)
/// under the
/// configured per-job ceiling and emits one private `company.enriched`
/// event summarising the outcome.
pub struct CompanyEnrichTool {
    client: Arc<TregClient>,
    installation_id: Option<String>,
}

impl CompanyEnrichTool {
    pub fn new(client: Arc<TregClient>, installation_id: Option<String>) -> Self {
        Self {
            client,
            installation_id,
        }
    }
}

/// Emit one private `company.enriched` event summarising a finished job.
/// Shared by `company_enrich` and `company_enrich_batch`. Sink failures are
/// telemetry-only — never fail the tool over an event write.
async fn emit_company_enriched(
    ctx: &ToolContext,
    installation_id: &Option<String>,
    outcome: &EnrichOutcome,
    focus: Option<&str>,
) {
    // `outcome.input.domain` is the resolved domain or the deterministic slug;
    // normalise() rejects slugs (no dot), falling back to the same slug key.
    let entity_id = outcome
        .company_profile
        .as_ref()
        .and_then(|p| p.domain.clone())
        .or_else(|| normalize_domain(&outcome.input.domain))
        .unwrap_or_else(|| domain_key(&outcome.input.company_name));
    let mut payload = json!({
        "company_name": outcome.input.company_name,
        "domain": outcome.input.domain,
        "status": outcome.status,
        "stages_completed": outcome.stages_completed,
        "total_cost_micro": outcome.total_cost_micro,
        "decision_makers": outcome.decision_makers.len(),
        "cache_hit": outcome.cache_hit,
    });
    if let Some(f) = focus {
        payload["focus"] = json!(f);
    }
    let mut env = EventEnvelope::new(
        ctx.agent_id.clone(),
        Some(ctx.agent_version.clone()),
        "company.enriched",
        "company",
        entity_id,
        payload,
        Provenance {
            source: format!("{}/{}", ctx.agent_id, ctx.agent_version),
            method: ProvenanceMethod::Other,
            evidence_refs: Vec::new(),
            confidence: None,
            inferred: false,
        },
        Visibility::Private,
    );
    env.license_scope = LicenseScope::Private;
    env.installation_id = installation_id.clone();
    if let Err(e) = env.validate() {
        tracing::warn!("company.enriched envelope invalid: {e}");
    } else if let Err(e) = ctx.events.emit(env).await {
        tracing::warn!("company.enriched event emit failed: {e}");
    }
}

#[async_trait]
impl Tool for CompanyEnrichTool {
    fn name(&self) -> &str {
        "company_enrich"
    }
    fn description(&self) -> &str {
        "Enrich one company via the paid data-provider pipeline: company profile, decision-makers (sales/ops/procurement), and verified business emails. Spends real money (per-job ceiling + daily cap apply) — ALWAYS requests human approval first; denied returns {approved:false} with zero spend. Results are cached 48h."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "company_name": {"type": "string", "description": "Company name to enrich", "minLength": 1},
                "domain": {"type": "string", "description": "Optional website domain hint (e.g. acme.com)"}
            }),
            &["company_name"],
        )
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        if !self.client.is_configured() {
            return Err(not_configured());
        }
        let company_name = arg_str(&args, "company_name")?;
        let domain = optional_str(&args, "domain")?;

        let s = self.client.settings();
        let detail = format!(
            "data.enrich_company company={company_name} domain={} job_ceiling=${:.2} daily_cap=${:.2} (0 disables)",
            domain.as_deref().unwrap_or("none"),
            s.job_ceiling_usd,
            s.daily_cap_usd,
        );
        if !ctx.approvals.request("data.enrich_company", &detail).await {
            return Ok(json!({ "approved": false, "error": "approval denied" }));
        }

        let req = EnrichRequest {
            company_name: company_name.clone(),
            domain: domain.clone(),
            job_id: None,
            // Paid mode: enforce the readable-balance floor before spending.
            require_provider: true,
            max_cost_usd: None,
        };
        let outcome = self
            .client
            .enrich_company(req, &|_stage| {
                // Progress is synchronous and per-stage; the agent only needs
                // the final outcome, so stages are traced, not surfaced.
            })
            .await
            .map_err(map_treg_err)?;

        emit_company_enriched(ctx, &self.installation_id, &outcome, None).await;

        let mut out = serde_json::to_value(&outcome)
            .map_err(|e| ToolError::Failed(format!("cannot serialize outcome: {e}")))?;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("ok".to_string(), json!(true));
        }
        Ok(out)
    }
}

// ---------- company_enrich_batch ----------

/// Max companies per batch call — keeps worst-case spend bounded and the
/// approval prompt readable.
const BATCH_MAX_COMPANIES: usize = 10;

/// Approval-gated batch enrichment: runs [`TregClient::enrich_company`]
/// sequentially for up to 10 companies under ONE approval. Per-company
/// failures never abort the batch — each item reports its own outcome.
pub struct CompanyEnrichBatchTool {
    client: Arc<TregClient>,
    installation_id: Option<String>,
}

impl CompanyEnrichBatchTool {
    pub fn new(client: Arc<TregClient>, installation_id: Option<String>) -> Self {
        Self {
            client,
            installation_id,
        }
    }
}

/// Parse `companies`: array of `{name (required), domain?}`, 1..=10 items.
fn arg_companies(args: &Value) -> Result<Vec<(String, Option<String>)>, ToolError> {
    let arr = args
        .get("companies")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ToolError::InvalidArgs("'companies' must be an array".into()))?;
    if arr.is_empty() {
        return Err(ToolError::InvalidArgs(
            "'companies' must contain at least one item".into(),
        ));
    }
    if arr.len() > BATCH_MAX_COMPANIES {
        return Err(ToolError::InvalidArgs(format!(
            "'companies' accepts at most {BATCH_MAX_COMPANIES} items"
        )));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| ToolError::InvalidArgs(format!("'companies[{i}]' must be an object")))?;
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArgs(format!("'companies[{i}].name' must be a non-empty string"))
            })?;
        let domain = match obj.get("domain") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Some(_) => {
                return Err(ToolError::InvalidArgs(format!(
                    "'companies[{i}].domain' must be a string"
                )))
            }
        };
        out.push((name.to_string(), domain));
    }
    Ok(out)
}

#[async_trait]
impl Tool for CompanyEnrichBatchTool {
    fn name(&self) -> &str {
        "company_enrich_batch"
    }
    fn description(&self) -> &str {
        "Enrich up to 10 companies via the paid data-provider pipeline in one approval-gated batch (company profile, decision-makers, verified emails per company). Spends real money — worst case is the per-job ceiling times the company count, plus the daily cap. ALWAYS requests human approval first; denied returns {approved:false} with zero spend. A failure on one company never aborts the rest."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "companies": {
                    "type": "array",
                    "description": "Companies to enrich (max 10)",
                    "minItems": 1,
                    "maxItems": 10,
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "Company name", "minLength": 1},
                            "domain": {"type": "string", "description": "Optional website domain hint (e.g. acme.com)"}
                        },
                        "required": ["name"],
                        "additionalProperties": false
                    }
                },
                "focus": {"type": "string", "description": "Optional context echoed into emitted company.enriched events"}
            }),
            &["companies"],
        )
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        if !self.client.is_configured() {
            return Err(not_configured());
        }
        let companies = arg_companies(&args)?;
        let focus = optional_str(&args, "focus")?;

        // Approval BEFORE any spend — the detail lists every company and the
        // worst-case spend so the human sees the full blast radius.
        let s = self.client.settings();
        let list = companies
            .iter()
            .map(|(n, d)| match d {
                Some(d) => format!("{n} <{d}>"),
                None => n.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let worst_case = s.job_ceiling_usd * companies.len() as f64;
        let detail = format!(
            "data.enrich_batch companies=[{list}] count={} worst_case=${worst_case:.2} (job_ceiling ${:.2} x {}) daily_cap=${:.2} (0 disables)",
            companies.len(),
            s.job_ceiling_usd,
            companies.len(),
            s.daily_cap_usd,
        );
        if !ctx.approvals.request("data.enrich_batch", &detail).await {
            return Ok(json!({ "approved": false, "error": "approval denied" }));
        }

        let approved_worst_case = s.job_ceiling_usd * companies.len() as f64;
        let mut results = Vec::with_capacity(companies.len());
        let mut total_cost_micro: i64 = 0;
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        for (i, (name, domain)) in companies.iter().enumerate() {
            // Cumulative spend guard: before starting each company, check
            // BOTH the remaining approved batch budget (worst case minus
            // what earlier items actually spent) AND the remaining daily
            // cap. Either exhausted → this and all later items are skipped.
            let batch_remaining = approved_worst_case - total_cost_micro as f64 / 1_000_000.0;
            let daily_remaining = if s.daily_cap_usd > 0.0 {
                s.daily_cap_usd - self.client.daily_spend_usd().await
            } else {
                f64::INFINITY
            };
            let item_budget = batch_remaining.min(daily_remaining).min(s.job_ceiling_usd);
            if item_budget <= 0.0 {
                for (skip_name, skip_domain) in &companies[i..] {
                    results.push(json!({
                        "company": { "name": skip_name, "domain": skip_domain },
                        "ok": false,
                        "skipped": "budget_exhausted",
                    }));
                }
                break;
            }
            let company_json = json!({ "name": name, "domain": domain });
            let req = EnrichRequest {
                company_name: name.clone(),
                domain: domain.clone(),
                job_id: None,
                // Paid mode: enforce the readable-balance floor before spending.
                require_provider: true,
                // Per-item budget = min(remaining batch budget, remaining
                // daily cap, job ceiling) — the pipeline clamps every
                // stage's X-Treg-Route-Max-Cost to what is left of it.
                max_cost_usd: Some(item_budget),
            };
            match self
                .client
                .enrich_company(req, &|_stage| {
                    // Stages are traced, not surfaced — the agent needs the
                    // per-company outcome only.
                })
                .await
            {
                Ok(outcome) => {
                    total_cost_micro += outcome.total_cost_micro;
                    // A `failed` status means every stage came back empty —
                    // report it as a per-item failure, not a silent success.
                    let ok = outcome.status != EnrichStatus::Failed;
                    if ok {
                        succeeded += 1;
                        emit_company_enriched(
                            ctx,
                            &self.installation_id,
                            &outcome,
                            focus.as_deref(),
                        )
                        .await;
                    } else {
                        failed += 1;
                    }
                    let mut item = json!({
                        "company": company_json,
                        "ok": ok,
                        "outcome": outcome,
                    });
                    if !ok {
                        item["error"] = json!("enrichment produced no data (status: failed)");
                    }
                    results.push(item);
                }
                Err(e) => {
                    failed += 1;
                    results.push(json!({
                        "company": company_json,
                        "ok": false,
                        "error": e.to_string(),
                    }));
                }
            }
        }

        Ok(json!({
            "approved": true,
            "results": results,
            "total_cost_micro": total_cost_micro,
            "succeeded": succeeded,
            "failed": failed,
        }))
    }
}

// ---------------------------------------------------------------------------
// Tests — mock treg server (axum) + in-memory Memory; no real network.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Bytes,
        extract::{Query, State},
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
        routing::any,
        Json, Router,
    };
    use rawmate_agent_sdk::{AlwaysApprove, AlwaysDeny, ApprovalGate, CollectingSink};
    use rawmate_memory::Memory;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    const TOKEN_ENV: &str = "RAWMATE_TOOLS_TREG_TEST_TOKEN";

    // ---- minimal treg mock (catalog + /call/*) ----

    type MockRoute = (u16, Vec<(String, String)>, Value);

    #[derive(Clone, Default)]
    struct MockState {
        routes: Arc<Mutex<HashMap<String, MockRoute>>>,
        requests: Arc<Mutex<Vec<String>>>,
    }

    async fn handler(
        State(state): State<MockState>,
        uri: Uri,
        Query(_q): Query<HashMap<String, String>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> impl IntoResponse {
        let _ = headers; // tests only count requests
        let body_text = String::from_utf8_lossy(&body);
        let raw = uri.path().trim_start_matches('/');
        let key = raw.strip_prefix("call/").unwrap_or(raw).to_string();
        state.requests.lock().unwrap().push(key.clone());
        // Batch tests need per-company outcomes on a shared endpoint: a
        // company named "Badcorp" gets an empty profile so its enrichment
        // ends in status `failed` while siblings succeed.
        if key == "treg.companies.enrich" && body_text.contains("Badcorp") {
            return (StatusCode::OK, Json(json!({"output": {}}))).into_response();
        }
        let routes = state.routes.lock().unwrap();
        if let Some((status, rhdrs, rbody)) = routes.get(&key) {
            let mut resp =
                (StatusCode::from_u16(*status).unwrap(), Json(rbody.clone())).into_response();
            for (k, v) in rhdrs {
                resp.headers_mut().insert(
                    axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    axum::http::HeaderValue::from_str(v).unwrap(),
                );
            }
            resp
        } else if key == "catalog/search" {
            (
                StatusCode::OK,
                Json(json!({"endpoints": [{
                    "id": "treg.people.email.verify",
                    "name": "Email Verify",
                    "description": "Verify an email",
                    "method": "POST",
                    "cost_usd": 0.001,
                    "price_unit": "per_call"
                }]})),
            )
                .into_response()
        } else {
            (StatusCode::NOT_FOUND, Json(json!({"error": "no_route"}))).into_response()
        }
    }

    async fn mock_server() -> (String, MockState) {
        let state = MockState::default();
        let app = Router::new()
            .route("/call/{*path}", any(handler))
            .route("/catalog/search", any(handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state)
    }

    fn add_route(state: &MockState, key: &str, status: u16, headers: &[(&str, &str)], body: Value) {
        state.routes.lock().unwrap().insert(
            key.to_string(),
            (
                status,
                headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                body,
            ),
        );
    }

    fn settings_for(base_url: &str, token_env: &str) -> rawmate_treg::TregSettings {
        rawmate_treg::TregSettings {
            base_url: base_url.to_string(),
            token_env: token_env.to_string(),
            daily_cap_usd: 0.0, // disable cap so tests never trip it
            ..Default::default()
        }
    }

    fn client(base_url: &str, token_env: &str) -> (Arc<TregClient>, Arc<Memory>) {
        if token_env == TOKEN_ENV {
            std::env::set_var(token_env, "tools-test-token");
        }
        let mem = Arc::new(Memory::in_memory().unwrap());
        (
            Arc::new(TregClient::new(
                settings_for(base_url, token_env),
                mem.clone(),
                "tools-test",
            )),
            mem,
        )
    }

    fn ctx_with(gate: Arc<dyn ApprovalGate>) -> (ToolContext, Arc<CollectingSink>) {
        let sink = Arc::new(CollectingSink::default());
        (
            ToolContext {
                agent_id: "test-agent".into(),
                agent_version: "0.1.0".into(),
                events: sink.clone(),
                approvals: gate,
                http: reqwest::Client::new(),
            },
            sink,
        )
    }

    #[tokio::test]
    async fn catalog_search_requires_query_and_clamps_limit() {
        let (base, _state) = mock_server().await;
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = TregCatalogSearchTool::new(client);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));

        assert!(tool.execute(json!({}), &ctx).await.is_err());
        // limit is clamped, never errors — executes against the mock.
        let out = tool
            .execute(json!({"query": "email", "limit": 999}), &ctx)
            .await
            .unwrap();
        assert_eq!(out["count"], 1);
        assert_eq!(out["endpoints"][0]["id"], "treg.people.email.verify");
    }

    #[tokio::test]
    async fn catalog_search_unconfigured_fails_loudly() {
        let env = "RAWMATE_TOOLS_TREG_DEFINITELY_UNSET";
        std::env::remove_var(env);
        let (client, _) = client("http://127.0.0.1:1", env);
        let tool = TregCatalogSearchTool::new(client);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));
        let err = tool.execute(json!({"query": "x"}), &ctx).await.unwrap_err();
        assert!(err.to_string().contains("not configured"));
    }

    #[tokio::test]
    async fn treg_call_denied_approval_never_hits_network() {
        let (base, state) = mock_server().await;
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = TregCallTool::new(client);
        let (ctx, _) = ctx_with(Arc::new(AlwaysDeny));

        let out = tool
            .execute(
                json!({"endpoint_id": "treg.companies.enrich", "feature": "f"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["approved"], false);
        assert!(state.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn treg_call_approved_executes_and_returns_cost() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "treg.companies.enrich",
            200,
            &[("X-Treg-Cost-Micro", "1200"), ("X-Treg-Call-Id", "call-1")],
            json!({"output": {"name": "Acme"}}),
        );
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = TregCallTool::new(client);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));

        let out = tool
            .execute(
                json!({
                    "endpoint_id": "treg.companies.enrich",
                    "feature": "company_profile",
                    "max_cost_usd": 0.5,
                    "body": {"name": "Acme"}
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["cost_micro"], 1200);
        assert_eq!(out["call_id"], "call-1");
        assert_eq!(out["data"]["output"]["name"], "Acme");
        assert_eq!(state.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn treg_call_hides_non_user_safe_error_bodies() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "team-err",
            402,
            &[("X-Treg-Error", "1")],
            json!({"error": "insufficient_balance", "message": "top up at https://secret"}),
        );
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = TregCallTool::new(client);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));

        let out = tool
            .execute(json!({"endpoint_id": "team-err", "feature": "f"}), &ctx)
            .await
            .unwrap();
        assert_eq!(out["ok"], false);
        assert_eq!(out["user_safe"], false);
        assert_eq!(out["error_message"], "provider error");
        assert!(out.get("error_code").is_none());
        let s = out.to_string();
        assert!(!s.contains("top up"));
    }

    #[tokio::test]
    async fn company_enrich_denied_spends_nothing() {
        let (base, state) = mock_server().await;
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = CompanyEnrichTool::new(client, None);
        let (ctx, sink) = ctx_with(Arc::new(AlwaysDeny));

        let out = tool
            .execute(json!({"company_name": "Acme"}), &ctx)
            .await
            .unwrap();
        assert_eq!(out["approved"], false);
        assert!(state.requests.lock().unwrap().is_empty());
        assert!(sink.is_empty());
    }

    #[tokio::test]
    async fn company_enrich_approved_runs_pipeline_and_emits_event() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "treg.companies.enrich",
            200,
            &[("X-Treg-Cost-Micro", "1200"), ("X-Treg-Call-Id", "c1")],
            json!({"output": {
                "name": "Acme Corp",
                "domain": "acme.com",
                "linkedin_url": "https://www.linkedin.com/company/acme"
            }}),
        );
        add_route(
            &state,
            "blitzapi.people.employee-finder",
            200,
            &[("X-Treg-Cost-Micro", "300"), ("X-Treg-Call-Id", "c2")],
            json!({"data": [{
                "full_name": "Jane Doe",
                "title": "Head of Procurement",
                "linkedin_url": "https://www.linkedin.com/in/jane",
                "location": {"country_code": "US"}
            }]}),
        );
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = CompanyEnrichTool::new(client, Some("inst-1".into()));
        let (ctx, sink) = ctx_with(Arc::new(AlwaysApprove));

        let out = tool
            .execute(
                json!({"company_name": "Acme Corp", "domain": "acme.com"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["status"], "complete");
        assert_eq!(out["company_profile"]["name"], "Acme Corp");
        assert_eq!(out["decision_makers"].as_array().unwrap().len(), 1);

        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "company.enriched");
        assert_eq!(events[0].entity.entity_type, "company");
        assert_eq!(events[0].entity.id, "acme.com");
        assert_eq!(events[0].visibility, Visibility::Private);
        assert_eq!(events[0].installation_id.as_deref(), Some("inst-1"));
    }

    #[tokio::test]
    async fn company_enrich_unconfigured_fails_before_approval() {
        let env = "RAWMATE_TOOLS_TREG_DEFINITELY_UNSET";
        std::env::remove_var(env);
        let (client, _) = client("http://127.0.0.1:1", env);
        let tool = CompanyEnrichTool::new(client, None);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));
        let err = tool
            .execute(json!({"company_name": "Acme"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not configured"));
    }

    // ---- company_enrich_batch ----

    /// Approval gate that records every (action, detail) pair.
    struct RecordingGate {
        approve: bool,
        requests: Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl ApprovalGate for RecordingGate {
        async fn request(&self, action: &str, detail: &str) -> bool {
            self.requests
                .lock()
                .unwrap()
                .push((action.to_string(), detail.to_string()));
            self.approve
        }
    }

    fn recording_ctx(approve: bool) -> (ToolContext, Arc<CollectingSink>, Arc<RecordingGate>) {
        let sink = Arc::new(CollectingSink::default());
        let gate = Arc::new(RecordingGate {
            approve,
            requests: Mutex::new(Vec::new()),
        });
        (
            ToolContext {
                agent_id: "test-agent".into(),
                agent_version: "0.1.0".into(),
                events: sink.clone(),
                approvals: gate.clone(),
                http: reqwest::Client::new(),
            },
            sink,
            gate,
        )
    }

    #[tokio::test]
    async fn batch_validates_companies_arg() {
        let (client, _) = client("http://127.0.0.1:1", TOKEN_ENV);
        let tool = CompanyEnrichBatchTool::new(client, None);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));

        // not an array / empty / >10 / missing name / bad domain type
        for bad in [
            json!({}),
            json!({"companies": []}),
            json!({"companies": "x"}),
            json!({"companies": [{"domain": "a.com"}]}),
            json!({"companies": [{"name": "A", "domain": 42}]}),
            json!({"companies": vec![json!({"name": "A"}); 11]}),
        ] {
            assert!(
                tool.execute(bad, &ctx).await.is_err(),
                "expected InvalidArgs"
            );
        }
    }

    #[tokio::test]
    async fn batch_denied_approval_spends_nothing() {
        let (base, state) = mock_server().await;
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = CompanyEnrichBatchTool::new(client, None);
        let (ctx, sink) = ctx_with(Arc::new(AlwaysDeny));

        let out = tool
            .execute(
                json!({"companies": [{"name": "Acme"}, {"name": "Beta"}]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["approved"], false);
        assert!(state.requests.lock().unwrap().is_empty());
        assert!(sink.is_empty());
    }

    #[tokio::test]
    async fn batch_approval_detail_lists_all_companies_and_worst_case() {
        let (base, _state) = mock_server().await;
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = CompanyEnrichBatchTool::new(client, None);
        let (ctx, _sink, gate) = recording_ctx(true);

        tool.execute(
            json!({"companies": [
                {"name": "Acme", "domain": "acme.com"},
                {"name": "Beta"}
            ]}),
            &ctx,
        )
        .await
        .unwrap();

        let reqs = gate.requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].0, "data.enrich_batch");
        let detail = &reqs[0].1;
        assert!(detail.contains("Acme"), "{detail}");
        assert!(detail.contains("acme.com"), "{detail}");
        assert!(detail.contains("Beta"), "{detail}");
        assert!(detail.contains("worst_case"), "{detail}");
        assert!(detail.contains("daily_cap"), "{detail}");
    }

    #[tokio::test]
    async fn batch_runs_sequentially_and_isolates_failures() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "treg.companies.enrich",
            200,
            &[("X-Treg-Cost-Micro", "1000"), ("X-Treg-Call-Id", "c1")],
            json!({"output": {
                "name": "Acme Corp",
                "domain": "acme.com",
                "linkedin_url": "https://www.linkedin.com/company/acme"
            }}),
        );
        add_route(
            &state,
            "blitzapi.people.employee-finder",
            200,
            &[("X-Treg-Cost-Micro", "300")],
            json!({"data": [{
                "full_name": "Jane Doe",
                "title": "Head of Procurement",
                "linkedin_url": "https://www.linkedin.com/in/jane",
                "location": {"country_code": "US"}
            }]}),
        );
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = CompanyEnrichBatchTool::new(client, Some("inst-b".into()));
        let (ctx, sink) = ctx_with(Arc::new(AlwaysApprove));

        let out = tool
            .execute(
                json!({"companies": [
                    {"name": "Acme Corp", "domain": "acme.com"},
                    {"name": "Badcorp"}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["approved"], true);
        assert_eq!(out["succeeded"], 1);
        assert_eq!(out["failed"], 1);
        // Acme: 1000 (company) + 300 (people); Badcorp's empty profile costs 0.
        assert_eq!(out["total_cost_micro"], 1300);
        let results = out["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["outcome"]["status"], "complete");
        assert_eq!(results[1]["ok"], false);
        assert_eq!(results[1]["outcome"]["status"], "failed");
        assert!(results[1]["error"].is_string());

        // Only the successful company emits an event.
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "company.enriched");
        assert_eq!(events[0].entity.id, "acme.com");
        assert_eq!(events[0].installation_id.as_deref(), Some("inst-b"));

        // Both companies hit the company-enrich endpoint (sequential, not aborted).
        let calls = state.requests.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|k| *k == "treg.companies.enrich")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn batch_unconfigured_fails_before_approval() {
        let env = "RAWMATE_TOOLS_TREG_DEFINITELY_UNSET";
        std::env::remove_var(env);
        let (client, _) = client("http://127.0.0.1:1", env);
        let tool = CompanyEnrichBatchTool::new(client, None);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));
        let err = tool
            .execute(json!({"companies": [{"name": "Acme"}]}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not configured"));
    }

    // ---- review-finding regressions ----

    #[tokio::test]
    async fn max_cost_usd_rejects_zero_negative_and_nonsense() {
        let (base, _state) = mock_server().await;
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = TregCallTool::new(client);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));
        for bad in [json!(0), json!(-1), json!(0.0)] {
            let err = tool
                .execute(
                    json!({"endpoint_id": "ep", "feature": "f", "max_cost_usd": bad}),
                    &ctx,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{bad}");
        }
    }

    #[tokio::test]
    async fn treg_call_idempotency_key_is_deterministic_and_echoed() {
        let (base, state) = mock_server().await;
        add_route(&state, "ep", 200, &[("X-Treg-Cost-Micro", "10")], json!({}));
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = TregCallTool::new(client);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));
        let args = json!({
            "endpoint_id": "ep",
            "feature": "f",
            "body": {"b": 1, "a": 2}
        });
        let out1 = tool.execute(args.clone(), &ctx).await.unwrap();
        let out2 = tool.execute(args, &ctx).await.unwrap();
        // Same logical call → same key (retries replay, not double-charge).
        assert_eq!(out1["idempotency_key"], out2["idempotency_key"]);
        let key = out1["idempotency_key"].as_str().unwrap();
        assert!(key.starts_with("rm-os-"));
        assert_eq!(key.len(), "rm-os-".len() + 24);
        // Different payload → different key.
        let out3 = tool
            .execute(
                json!({"endpoint_id": "ep", "feature": "f", "body": {"a": 2, "b": 9}}),
                &ctx,
            )
            .await
            .unwrap();
        assert_ne!(out1["idempotency_key"], out3["idempotency_key"]);
        // Explicit key still wins.
        let out4 = tool
            .execute(
                json!({"endpoint_id": "ep", "feature": "f", "idempotency_key": "custom-1"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out4["idempotency_key"], "custom-1");
    }

    #[tokio::test]
    async fn approval_detail_shows_full_small_payload_and_truncates_large() {
        let (base, _state) = mock_server().await;
        let (client, _) = client(&base, TOKEN_ENV);
        let tool = TregCallTool::new(client);
        let (ctx, _sink, gate) = recording_ctx(true);

        // Small payload → full JSON visible in the approval detail.
        tool.execute(
            json!({"endpoint_id": "ep", "feature": "f", "body": {"name": "Acme"}}),
            &ctx,
        )
        .await
        .unwrap();
        let detail = gate.requests.lock().unwrap()[0].1.clone();
        assert!(detail.contains("max_cost=no cap"), "{detail}");
        assert!(detail.contains("\"name\":\"Acme\""), "{detail}");

        // Large payload (>4000 chars) → truncated with size note.
        let big = "x".repeat(5000);
        tool.execute(
            json!({"endpoint_id": "ep", "feature": "f", "body": {"blob": big}}),
            &ctx,
        )
        .await
        .unwrap();
        let reqs = gate.requests.lock().unwrap();
        let detail = &reqs[1].1;
        assert!(detail.contains("truncated"), "{detail}");
        assert!(detail.contains("bytes total"), "{detail}");
        assert!(detail.len() < 3000, "detail too long: {}", detail.len());
    }

    #[tokio::test]
    async fn batch_stops_when_daily_cap_budget_exhausted() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "treg.companies.enrich",
            200,
            &[("X-Treg-Cost-Micro", "1000"), ("X-Treg-Call-Id", "c1")],
            json!({"output": {"name": "Acme Corp", "domain": "acme.com"}}),
        );
        // Daily cap $0.001 — the first item's $0.001 company call consumes
        // it; the people call then hits the client-side daily_cap short
        // circuit, and item 2 must be skipped entirely.
        std::env::set_var(TOKEN_ENV, "tools-test-token");
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = Arc::new(TregClient::new(
            rawmate_treg::TregSettings {
                base_url: base,
                token_env: TOKEN_ENV.to_string(),
                daily_cap_usd: 0.001,
                job_ceiling_usd: 0.5,
                timeout_secs: 5,
                ..Default::default()
            },
            mem,
            "tools-test",
        ));
        let tool = CompanyEnrichBatchTool::new(client, None);
        let (ctx, _sink) = ctx_with(Arc::new(AlwaysApprove));

        let out = tool
            .execute(
                json!({"companies": [{"name": "Acme Corp"}, {"name": "Beta Inc"}]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["approved"], true);
        let results = out["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[1]["skipped"], "budget_exhausted");
        assert_eq!(results[1]["ok"], false);
        // Beta never reached the provider.
        let calls = state.requests.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|k| *k == "treg.companies.enrich")
                .count(),
            1
        );
    }
}
