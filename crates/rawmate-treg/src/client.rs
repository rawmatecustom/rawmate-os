//! Treg data-provider client.
//!
//! Port of the TypeScript `lib/treg/client.ts` semantics from the
//! procurement-cursor repo:
//!
//! * Every provider call goes through [`TregClient::call`] — one wrapper that
//!   sets `X-Treg-Token`, `X-Treg-Meta` (sanitised customer/feature/workspace
//!   tags), `Idempotency-Key`, and optional `X-Treg-Route-Max-Cost`.
//! * Cost/call metadata comes back in `X-Treg-*` response headers; every call
//!   with a call id is recorded in the local [`Memory`] KV ledger (best-effort,
//!   never fails the call).
//! * A per-customer daily spend cap (default $2.00, 0 disables) short-circuits
//!   calls *before* they reach treg with a synthetic `user_daily_cap` 429 AND
//!   clamps every call's `X-Treg-Route-Max-Cost` to the remaining daily
//!   budget, so a single call can never exceed what is left today.
//! * Error taxonomy: only `tag_blocked`, `tag_spend_cap_reached`,
//!   `route_max_cost`, and `user_daily_cap` are `user_safe`. Team-level
//!   402/429 bodies (which can contain balance/top-up URLs) are NEVER marked
//!   user-safe.
//!
//! Secrets live only in env vars named by [`TregSettings::token_env`] /
//! `admin_token_env` — values are resolved at call time and never logged or
//! serialized, matching the workspace secrets convention.

use chrono::Utc;
use rawmate_config::{resolve_env_nonempty, TregMode};
use rawmate_memory::Memory;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// Default data-provider API base URL.
pub const DEFAULT_BASE_URL: &str = "https://treg.to";
/// Default env var holding the agent/member-scoped provider token.
pub const DEFAULT_TOKEN_ENV: &str = "RAWMATE_DATA_TOKEN";
/// Legacy env var still honoured as a fallback when `DEFAULT_TOKEN_ENV` is
/// unset — keeps pre-rename setups working without config changes.
pub const LEGACY_TOKEN_ENV: &str = "TREG_TOKEN";
/// Default env var holding an org-admin token for balance endpoints.
pub const DEFAULT_ADMIN_TOKEN_ENV: &str = "RAWMATE_DATA_ADMIN_TOKEN";
/// Legacy admin-token env var honoured as a fallback.
pub const LEGACY_ADMIN_TOKEN_ENV: &str = "TREG_ADMIN_TOKEN";
/// Default per-customer daily spend cap (USD). `0.0` disables the cap.
pub const DEFAULT_DAILY_CAP_USD: f64 = 2.0;
/// Default per-enrichment-job provider spending ceiling (USD).
pub const DEFAULT_JOB_CEILING_USD: f64 = 0.50;
/// Default minimum readable provider balance required for paid jobs (USD).
pub const DEFAULT_MIN_BALANCE_USD: f64 = 1.0;
/// Default HTTP timeout for treg calls (seconds).
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

const CALLS_LOG_KEY: &str = "treg:calls";
const CALLS_LOG_CAP: usize = 200;
const SPEND_KEY_PREFIX: &str = "treg:spend:";
const ENRICH_CACHE_PREFIX: &str = "enrich:cache:";
/// Enrichment result cache TTL (48h), matching the TS `CACHE_TTL_MS`.
pub(crate) const ENRICH_CACHE_TTL_SECS: i64 = 48 * 60 * 60;

/// Error codes safe to surface to end users (treg §3). Everything else —
/// especially team-level 402/429 — must be handled internally and never
/// forwarded: those bodies can contain our balance and top-up URLs.
const USER_SAFE_ERROR_CODES: &[&str] = &[
    "tag_blocked",
    "tag_spend_cap_reached",
    "route_max_cost",
    "user_daily_cap",
];

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// Resolved treg connection + policy settings. All fields are concrete values;
/// build via [`TregSettings::default`], struct literal, or
/// [`TregSettings::from_config`].
///
/// Token *values* are never stored here — only the names of the env vars that
/// hold them.
#[derive(Debug, Clone)]
pub struct TregSettings {
    /// How calls reach the provider: `Direct` hits the provider API,
    /// `Rawmate` hits the RawMate server proxy (`{api_base_url}/api/v1/treg/*`)
    /// where spend is billed to the dashboard balance. Default `Direct`.
    pub mode: TregMode,
    /// RawMate server base URL for proxy mode (e.g.
    /// `https://www.rawmatecustom.com`). Resolved by `from_config` from
    /// `[data_provider] api_base_url`, falling back to `[network]
    /// api_base_url`. `None` in proxy mode makes every call fail with a
    /// local refusal. Ignored in direct mode.
    pub api_base_url: Option<String>,
    /// API base URL (no trailing slash required; it is trimmed). Default
    /// is the provider's public endpoint. Only used in [`TregMode::Direct`].
    pub base_url: String,
    /// Env var holding the member/agent-scoped provider token. Default
    /// `RAWMATE_DATA_TOKEN` (legacy `TREG_TOKEN` is tried as a fallback
    /// when the default name is unset).
    pub token_env: String,
    /// Env var holding an org-admin token for balance/budget endpoints. When
    /// unset or empty, falls back to `token_env`.
    pub admin_token_env: Option<String>,
    /// Org id used by `GET /orgs/{org_id}/balance`. `None` disables balance
    /// reads (`balance_usd` returns `None`).
    pub org_id: Option<String>,
    /// Per-customer daily spend cap in USD, enforced against the local ledger
    /// before every call. Default `2.0`; `0.0` disables.
    pub daily_cap_usd: f64,
    /// Per-enrichment-job provider spending ceiling in USD
    /// ([`crate::enrich`]). Default `0.50`.
    pub job_ceiling_usd: f64,
    /// Minimum readable provider balance (USD) required before a
    /// `require_provider` enrichment job runs. Default `1.0`. Only enforced
    /// when the balance can actually be read — an unreadable balance never
    /// blocks a job.
    pub min_balance_usd: f64,
    /// Default HTTP timeout for treg calls (seconds). Per-call
    /// [`TregCallOpts::timeout_ms`] overrides it. Default `30`.
    pub timeout_secs: u64,
}

impl Default for TregSettings {
    fn default() -> Self {
        Self {
            mode: TregMode::Direct,
            api_base_url: None,
            base_url: DEFAULT_BASE_URL.to_string(),
            token_env: DEFAULT_TOKEN_ENV.to_string(),
            admin_token_env: None,
            org_id: None,
            daily_cap_usd: DEFAULT_DAILY_CAP_USD,
            job_ceiling_usd: DEFAULT_JOB_CEILING_USD,
            min_balance_usd: DEFAULT_MIN_BALANCE_USD,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

impl TregSettings {
    /// Build settings from a [`rawmate_config::Config` `[data_provider]`
    /// section (the legacy `[treg]` alias lands in the same field).
    /// Optional fields fall back to the documented defaults; `base_url` is
    /// trimmed of trailing slashes.
    pub fn from_config(cfg: &rawmate_config::Config) -> Self {
        let t = &cfg.data_provider;
        let mode = t.mode;
        // Proxy mode needs a RawMate server base: explicit [data_provider]
        // api_base_url wins, then [network] api_base_url (same server, same
        // rmt_ token).
        let api_base_url = if mode == TregMode::Rawmate {
            t.api_base_url
                .clone()
                .or_else(|| cfg.network.api_base_url.clone())
        } else {
            t.api_base_url.clone()
        };
        Self {
            mode,
            api_base_url: api_base_url
                .map(|u| u.trim().trim_end_matches('/').to_string())
                .filter(|u| !u.is_empty()),
            base_url: t
                .base_url
                .clone()
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
                .trim_end_matches('/')
                .to_string(),
            token_env: t
                .token_env
                .clone()
                .unwrap_or_else(|| DEFAULT_TOKEN_ENV.to_string()),
            admin_token_env: t.admin_token_env.clone(),
            org_id: t.org_id.clone(),
            daily_cap_usd: t.daily_cap_usd.unwrap_or(DEFAULT_DAILY_CAP_USD),
            job_ceiling_usd: t.job_ceiling_usd.unwrap_or(DEFAULT_JOB_CEILING_USD),
            min_balance_usd: t.min_balance_usd.unwrap_or(DEFAULT_MIN_BALANCE_USD),
            timeout_secs: t.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS),
        }
    }

    /// Resolve the provider token from the environment at call time. `None`
    /// when no env var resolves to a non-empty value. When `token_env` is the
    /// default `RAWMATE_DATA_TOKEN`, the legacy `TREG_TOKEN` is tried as a
    /// fallback so pre-rename environments keep working. The value is never
    /// logged or stored.
    pub fn resolve_token(&self) -> Option<String> {
        resolve_env_nonempty(&self.token_env).or_else(|| {
            if self.token_env == DEFAULT_TOKEN_ENV {
                resolve_env_nonempty(LEGACY_TOKEN_ENV)
            } else {
                None
            }
        })
    }

    /// True when calls go through the RawMate server proxy
    /// (`/api/v1/treg/*`) instead of treg.to directly.
    pub fn is_rawmate_proxy(&self) -> bool {
        self.mode == TregMode::Rawmate
    }

    /// The base URL requests are built against: the RawMate server in proxy
    /// mode, treg.to in direct mode. `None` in proxy mode when no api base
    /// resolved.
    fn active_base(&self) -> Option<&str> {
        if self.is_rawmate_proxy() {
            self.api_base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        } else {
            Some(self.base_url.trim())
        }
    }

    /// Resolve the admin token for balance endpoints: an explicitly
    /// configured `admin_token_env` wins, then the default admin env names
    /// (`RAWMATE_DATA_ADMIN_TOKEN`, legacy `TREG_ADMIN_TOKEN`), then the
    /// regular token (mirrors the TS `TREG_ADMIN_TOKEN || TREG_TOKEN`
    /// fallback).
    pub fn resolve_admin_token(&self) -> Option<String> {
        if let Some(name) = self
            .admin_token_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(v) = resolve_env_nonempty(name) {
                return Some(v);
            }
        }
        resolve_env_nonempty(DEFAULT_ADMIN_TOKEN_ENV)
            .or_else(|| resolve_env_nonempty(LEGACY_ADMIN_TOKEN_ENV))
            .or_else(|| self.resolve_token())
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Crate-boundary error type. Transport-level failures inside [`TregClient::call`]
/// are reported in-band on [`TregCallResult`] (matching the TS contract);
/// this enum covers configuration and the auxiliary catalog/balance/enrich
/// entry points.
#[derive(Debug, thiserror::Error)]
pub enum TregError {
    /// The configured token env var is unset/empty.
    #[error("data provider token env var is not set: {0}")]
    NotConfigured(String),
    /// Enrichment was requested but no provider token is configured.
    #[error("data provider is unavailable (token env var unset)")]
    ProviderUnavailable,
    /// A `require_provider` job was refused because the readable provider
    /// balance is below `min_balance_usd`.
    #[error("data provider balance too low: {balance_usd:.2} < {min_balance_usd:.2} USD")]
    ProviderBalanceLow {
        balance_usd: f64,
        min_balance_usd: f64,
    },
    /// HTTP client failure on catalog/balance calls.
    #[error("data provider request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// Local ledger/memory failure.
    #[error("local memory error: {0}")]
    Memory(#[from] anyhow::Error),
}

// ---------------------------------------------------------------------------
// Call types
// ---------------------------------------------------------------------------

/// Options for a single [`TregClient::call`].
#[derive(Debug, Clone, Default)]
pub struct TregCallOpts {
    /// Human-readable feature label recorded in the usage ledger
    /// (e.g. `"company_profile"`).
    pub feature: String,
    /// Optional workspace tag (e.g. the enrichment job id) for per-job
    /// grouping in the `X-Treg-Meta` header. Values that look like an email
    /// are dropped (they would leak PII into ledger keys).
    pub workspace: Option<String>,
    /// Idempotency key — the same key replays the stored answer and charges
    /// nothing.
    pub idempotency_key: String,
    /// Per-call cost ceiling in USD, sent as `X-Treg-Route-Max-Cost`. `None`
    /// or non-finite values are omitted.
    pub max_cost_usd: Option<f64>,
    /// Query params for GET endpoints (ignored when `body` is set).
    pub params: Option<BTreeMap<String, String>>,
    /// JSON body — its presence switches the call to POST.
    pub body: Option<Value>,
    /// Opt-in per-call timeout in milliseconds. Overrides the client default;
    /// `None`/`0` uses the client default.
    pub timeout_ms: Option<u64>,
}

/// Result of one treg call — the Rust mirror of the TS `TregCallResult`.
/// Never carries the token; `data` is the raw JSON response body.
#[derive(Debug, Clone)]
pub struct TregCallResult {
    /// HTTP-level success (2xx) AND a parsed response.
    pub ok: bool,
    /// HTTP status; `0` means the request never completed (DNS/TLS/timeout).
    pub status: u16,
    /// Parsed JSON body, or `None` for non-JSON/empty bodies.
    pub data: Option<Value>,
    /// Actual cost in micro-USD from `X-Treg-Cost-Micro`.
    pub cost_micro: i64,
    /// Cost of the original call when this was an idempotent replay.
    pub original_cost_micro: i64,
    /// True when this response was an idempotent replay (charged 0).
    pub replayed: bool,
    /// Stable call id from `X-Treg-Call-Id`.
    pub call_id: Option<String>,
    /// True when `X-Treg-Error: 1` — treg's own error, not a provider error.
    pub treg_error: bool,
    /// Machine-readable error code when the body carries one
    /// (`error` or `code` string field).
    pub error_code: Option<String>,
    /// True only for the whitelisted user-safe codes produced by OUR OWN
    /// `user_daily_cap` short-circuit. Upstream responses with status 402 or
    /// 429 are NEVER user-safe (team-level billing), regardless of body code.
    pub user_safe: bool,
    /// Error message — user-safe provider/treg messages pass through; every
    /// other error collapses to a generic "provider/treg error {status}".
    /// Always safe to log; forward to users only when `user_safe` is true.
    pub error_message: Option<String>,
}

impl TregCallResult {
    fn transport_error(msg: String) -> Self {
        Self {
            ok: false,
            status: 0,
            data: None,
            cost_micro: 0,
            original_cost_micro: 0,
            replayed: false,
            call_id: None,
            treg_error: true,
            error_code: None,
            user_safe: false,
            error_message: Some(msg),
        }
    }

    fn daily_cap_reached() -> Self {
        Self {
            ok: false,
            status: 429,
            data: None,
            cost_micro: 0,
            original_cost_micro: 0,
            replayed: false,
            call_id: None,
            treg_error: true,
            error_code: Some("user_daily_cap".to_string()),
            user_safe: true,
            error_message: Some("Daily enrichment limit reached — try again tomorrow".to_string()),
        }
    }

    fn not_configured() -> Self {
        Self {
            ok: false,
            status: 0,
            data: None,
            cost_micro: 0,
            original_cost_micro: 0,
            replayed: false,
            call_id: None,
            treg_error: true,
            error_code: None,
            user_safe: false,
            error_message: Some("data provider token is not configured".to_string()),
        }
    }

    /// Locally-generated refusal (endpoint validation, insecure base URL,
    /// unavailable spend ledger). The request never reached the network.
    fn local_refusal(code: &str, message: String) -> Self {
        Self {
            ok: false,
            status: 0,
            data: None,
            cost_micro: 0,
            original_cost_micro: 0,
            replayed: false,
            call_id: None,
            treg_error: false,
            error_code: Some(code.to_string()),
            user_safe: false,
            error_message: Some(message),
        }
    }
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

/// A treg catalog endpoint entry (from `catalog_search` / `catalog_get`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEndpoint {
    pub id: String,
    pub name: String,
    pub description: String,
    /// `GET` or `POST`.
    pub method: String,
    /// Estimated cost in USD per call/row/target (catalog-reported).
    pub estimated_cost_usd: f64,
    /// Billing unit: `per_call`, `row`, `target`, `domain`, …
    pub price_unit: String,
    /// Input schema / params, when returned by `catalog_get`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// RawMate dashboard wallet snapshot from `GET /api/v1/treg/balance`
/// (proxy mode only). All fields optional — a partial response still
/// reports what it carried.
#[derive(Debug, Clone, Default)]
pub struct RawmateBalance {
    /// Wallet balance in INR paise (integer minor units, ÷100 = ₹).
    pub wallet_inr_minor: Option<i64>,
    /// Wallet balance in USD cents (integer minor units, ÷100 = $).
    pub wallet_usd_minor: Option<i64>,
    /// Server-enforced daily spend cap USD, when reported.
    pub daily_cap_usd: Option<f64>,
    /// Spend recorded today USD, when reported.
    pub spent_today_usd: Option<f64>,
    /// Whether the account can currently spend, when reported.
    pub can_spend: Option<bool>,
}

// ---------------------------------------------------------------------------
// Usage ledger records
// ---------------------------------------------------------------------------

/// One recorded treg call, appended to the bounded `treg:calls` KV log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TregCallRecord {
    /// RFC 3339 timestamp of the call.
    pub ts: String,
    /// Customer tag (the client-level customer string).
    pub customer: String,
    pub endpoint_id: String,
    pub feature: String,
    pub call_id: String,
    pub cost_micro: i64,
    pub idempotency_key: String,
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// The treg client. One instance per customer/installation; all state
/// (settings, HTTP client, shared [`Memory`] ledger) lives here.
pub struct TregClient {
    settings: TregSettings,
    http: reqwest::Client,
    memory: Arc<Memory>,
    customer: String,
}

impl TregClient {
    /// Create a client. `customer` is the ledger/meta customer tag
    /// (sanitised before it is sent upstream). `memory` is the shared local
    /// store used for the spend ledger, call log, and enrichment cache.
    pub fn new(settings: TregSettings, memory: Arc<Memory>, customer: impl Into<String>) -> Self {
        let timeout = Duration::from_secs(settings.timeout_secs.max(1));
        let http = reqwest::Client::builder()
            .timeout(timeout)
            // Never follow redirects — a 3xx to another host would forward
            // X-Treg-Token / X-Treg-Meta / the request body cross-origin.
            // 3xx responses surface as ordinary error results instead.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            settings,
            http,
            memory,
            customer: customer.into(),
        }
    }

    /// The resolved settings (read-only).
    pub fn settings(&self) -> &TregSettings {
        &self.settings
    }

    /// The customer tag this client records under.
    pub fn customer(&self) -> &str {
        &self.customer
    }

    /// Shared local store backing the spend ledger, call log, and
    /// enrichment cache. `pub(crate)` — the enrich pipeline writes cache
    /// entries through it.
    pub(crate) fn memory(&self) -> &Arc<Memory> {
        &self.memory
    }

    /// True when the token env var resolves to a non-empty value.
    pub fn is_configured(&self) -> bool {
        self.settings.resolve_token().is_some()
    }

    /// Today's (UTC) recorded spend for this customer, in USD. Fail-open:
    /// an unreadable ledger reports 0 (matches the TS `.catch(() => 0)`).
    /// [`TregClient::call`] does NOT use this — it fails closed instead.
    pub async fn daily_spend_usd(&self) -> f64 {
        self.daily_spend_micro().unwrap_or(0) as f64 / 1_000_000.0
    }

    /// Ledger read that distinguishes "no spend recorded" (`Ok(0)`) from a
    /// read failure (`Err`) — the cap path in [`TregClient::call`] fails
    /// closed on `Err`.
    fn daily_spend_micro(&self) -> anyhow::Result<i64> {
        Ok(self
            .memory
            .kv_get_typed::<i64>(&spend_key(&self.customer))?
            .unwrap_or(0))
    }

    /// The bounded call log (`treg:calls`), oldest first.
    pub fn call_log(&self) -> Vec<TregCallRecord> {
        self.memory
            .kv_get_typed::<Vec<TregCallRecord>>(CALLS_LOG_KEY)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Call a treg endpoint — `{base_url}/call/{endpoint_id}`.
    ///
    /// GET when `opts.body` is `None` (query params from `opts.params`),
    /// POST with a JSON body otherwise. Never panics on transport failure;
    /// errors are reported on the returned [`TregCallResult`].
    pub async fn call(&self, endpoint_id: &str, mut opts: TregCallOpts) -> TregCallResult {
        // Endpoint ids are interpolated raw into the URL path — reject
        // anything outside the dotted-name charset so no '/', '?', '#',
        // '%', whitespace, or '..' traversal can escape `/call/`.
        if !valid_endpoint_id(endpoint_id) {
            return TregCallResult::local_refusal(
                "invalid_endpoint_id",
                format!("invalid data provider endpoint id: {endpoint_id:?}"),
            );
        }
        let proxy = self.settings.is_rawmate_proxy();
        let Some(base) = self.settings.active_base() else {
            return TregCallResult::local_refusal(
                "proxy_not_configured",
                "rawmate proxy mode needs [data_provider] api_base_url or [network] api_base_url"
                    .to_string(),
            );
        };
        // X-Treg-Token / Authorization and the request body must never cross
        // to a plaintext or arbitrary host. https is required; http is
        // allowed only for loopback (local mock servers in tests/dev).
        if !base_url_allowed(base) {
            return TregCallResult::local_refusal(
                "insecure_base_url",
                "data provider base_url must be https (http allowed only for loopback)".to_string(),
            );
        }

        // Per-customer daily cap — a hard stop AND a per-call clamp. When
        // the cap is enabled the ledger read fails CLOSED: proceeding with
        // an assumed-zero spend could blow the budget. When it is disabled
        // the ledger is never touched.
        if self.settings.daily_cap_usd > 0.0 {
            let spent_micro = match self.daily_spend_micro() {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("data provider daily spend ledger read failed: {e}");
                    return TregCallResult::local_refusal(
                        "ledger_unavailable",
                        "local spend ledger unavailable".to_string(),
                    );
                }
            };
            let cap_micro = (self.settings.daily_cap_usd * 1_000_000.0) as i64;
            let remaining_micro = cap_micro.saturating_sub(spent_micro);
            if remaining_micro <= 0 {
                return TregCallResult::daily_cap_reached();
            }
            let remaining_usd = remaining_micro as f64 / 1_000_000.0;
            // Clamp the per-call ceiling to what is left of today's budget
            // — a single call can never exceed the remaining daily spend.
            let caller_cap = opts.max_cost_usd.filter(|v| v.is_finite() && *v > 0.0);
            opts.max_cost_usd = Some(caller_cap.unwrap_or(remaining_usd).min(remaining_usd));
        } else {
            // Cap disabled — still drop meaningless ceilings so no
            // X-Treg-Route-Max-Cost header is sent for them.
            opts.max_cost_usd = opts.max_cost_usd.filter(|v| v.is_finite() && *v > 0.0);
        }

        let Some(token) = self.settings.resolve_token() else {
            return TregCallResult::not_configured();
        };

        // Proxy mode always POSTs `{api}/api/v1/treg/call` with a JSON
        // envelope; the server applies the same GET/POST upstream semantics
        // from `params`/`body`. Direct mode keeps the treg.to
        // `/call/{endpoint_id}` contract.
        let url = if proxy {
            format!("{base}/api/v1/treg/call")
        } else {
            format!("{base}/call/{endpoint_id}")
        };
        let is_post = proxy || opts.body.is_some();
        let mut req = if proxy {
            let mut payload = serde_json::json!({
                "endpoint_id": endpoint_id,
                "feature": opts.feature,
                "idempotency_key": opts.idempotency_key,
            });
            if let Some(params) = &opts.params {
                payload["params"] = serde_json::json!(params);
            }
            if let Some(body) = &opts.body {
                payload["body"] = body.clone();
            }
            if let Some(max_cost) = opts.max_cost_usd {
                if max_cost.is_finite() && max_cost > 0.0 {
                    payload["max_cost_usd"] = serde_json::json!(max_cost);
                }
            }
            self.http.post(&url).json(&payload)
        } else if let Some(body) = &opts.body {
            self.http.post(&url).json(body)
        } else {
            self.http.get(&url)
        };
        if !is_post {
            if let Some(params) = &opts.params {
                req = req.query(params);
            }
        }
        req = req
            .header(
                if proxy {
                    "Authorization"
                } else {
                    "X-Treg-Token"
                },
                if proxy {
                    format!("Bearer {token}")
                } else {
                    token
                },
            )
            .header("X-Treg-Meta", self.meta_header(&opts))
            .header("Idempotency-Key", &opts.idempotency_key);
        if let Some(max_cost) = opts.max_cost_usd {
            if max_cost.is_finite() && max_cost > 0.0 {
                req = req.header("X-Treg-Route-Max-Cost", format!("{max_cost}"));
            }
        }
        if let Some(ms) = opts.timeout_ms {
            if ms > 0 {
                req = req.timeout(Duration::from_millis(ms));
            }
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                let msg = if e.is_timeout() {
                    match opts.timeout_ms {
                        Some(ms) if ms > 0 => {
                            format!("data provider call timed out after {ms}ms")
                        }
                        _ => format!(
                            "data provider call timed out after {}s",
                            self.settings.timeout_secs
                        ),
                    }
                } else {
                    e.to_string()
                };
                return TregCallResult::transport_error(msg);
            }
        };

        let status = resp.status().as_u16();
        let mut cost_micro = header_i64(&resp, "x-treg-cost-micro");
        let mut original_cost_micro = header_i64(&resp, "x-treg-original-cost-micro");
        let mut call_id = resp
            .headers()
            .get("x-treg-call-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let mut treg_error = resp
            .headers()
            .get("x-treg-error")
            .and_then(|v| v.to_str().ok())
            == Some("1");

        // The body may be non-JSON (provider errors); treat as None.
        let data: Option<Value> = resp.json().await.ok();

        // The RawMate proxy answers with the provider payload plus cost/call
        // metadata in the JSON body (it cannot always forward treg's
        // X-Treg-* headers). Body fields are a fallback only — explicit
        // headers always win, so direct mode is unchanged.
        if proxy {
            if let Some(d) = &data {
                if cost_micro == 0 {
                    cost_micro = json_cost_micro(d, "cost_micro", "cost_usd");
                }
                if original_cost_micro == 0 {
                    original_cost_micro =
                        json_cost_micro(d, "original_cost_micro", "original_cost_usd");
                }
                if call_id.is_none() {
                    call_id = d.get("call_id").and_then(Value::as_str).map(String::from);
                }
                if !treg_error {
                    treg_error = d.get("treg_error").and_then(Value::as_bool) == Some(true);
                }
            }
        }
        let replayed = (original_cost_micro > 0 && cost_micro == 0)
            || (proxy
                && data
                    .as_ref()
                    .and_then(|d| d.get("replayed"))
                    .and_then(Value::as_bool)
                    == Some(true));

        // Record usage in the local ledger — best-effort, never blocks the
        // (already paid) call, but a failed write must be visible.
        if let Some(cid) = &call_id {
            if let Err(e) = self.record_usage(endpoint_id, &opts, cid, cost_micro) {
                tracing::warn!("data provider usage ledger write failed for call {cid}: {e}");
            }
        }

        if !(200..300).contains(&status) {
            let error_code = data
                .as_ref()
                .and_then(|d| d.get("error").or_else(|| d.get("code")))
                .and_then(|v| v.as_str())
                .map(String::from);
            // Upstream 402/429 are team-level billing errors — NEVER
            // user-safe, even when the body carries a whitelisted-looking
            // code. The whitelist only applies to other statuses.
            let user_safe = status != 402
                && status != 429
                && error_code
                    .as_deref()
                    .map(|c| USER_SAFE_ERROR_CODES.contains(&c))
                    .unwrap_or(false);
            // Error hygiene: non-user-safe bodies can contain our balance
            // and top-up URLs — drop `data` entirely and collapse the
            // message to a generic string. Full detail is kept only for
            // user_safe errors.
            let generic = format!("provider error {status}");
            let (data, error_message) = if user_safe {
                let msg = data
                    .as_ref()
                    .and_then(|d| str_field(d, "message").or_else(|| str_field(d, "error")))
                    .map(String::from)
                    .unwrap_or_else(|| generic.clone());
                (data, Some(msg))
            } else {
                (None, Some(generic))
            };
            return TregCallResult {
                ok: false,
                status,
                data,
                cost_micro,
                original_cost_micro,
                replayed,
                call_id,
                treg_error,
                error_code,
                user_safe,
                error_message,
            };
        }

        TregCallResult {
            ok: true,
            status,
            data,
            cost_micro,
            original_cost_micro,
            replayed,
            call_id,
            treg_error: false,
            error_code: None,
            user_safe: false,
            error_message: None,
        }
    }

    /// Search the treg catalog. Direct mode: `GET {base}/catalog/search`.
    /// Proxy mode: `GET {api}/api/v1/treg/catalog?q=...`.
    /// Returns an empty vec on non-2xx (mirrors the TS `catalogSearch`).
    pub async fn catalog_search(
        &self,
        q: &str,
        limit: usize,
    ) -> Result<Vec<CatalogEndpoint>, TregError> {
        let Some(base) = self.settings.active_base() else {
            return Ok(Vec::new());
        };
        if !base_url_allowed(base) {
            return Ok(Vec::new());
        }
        let token = self
            .settings
            .resolve_token()
            .ok_or_else(|| TregError::NotConfigured(self.settings.token_env.clone()))?;
        let url = if self.settings.is_rawmate_proxy() {
            format!("{base}/api/v1/treg/catalog")
        } else {
            format!("{base}/catalog/search")
        };
        let mut req = self
            .http
            .get(&url)
            .query(&[("q", q.to_string()), ("limit", limit.max(1).to_string())]);
        req = if self.settings.is_rawmate_proxy() {
            req.header("Authorization", format!("Bearer {token}"))
        } else {
            req.header("X-Treg-Token", token)
        };
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let data: Value = resp.json().await?;
        let rows = data
            .get("endpoints")
            .or_else(|| data.get("results"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(rows
            .iter()
            .take(limit.max(1))
            .filter_map(catalog_endpoint_from)
            .collect())
    }

    /// Fetch one catalog endpoint. Direct mode:
    /// `GET {base}/catalog/endpoints/{id}`. Proxy mode:
    /// `GET {api}/api/v1/treg/catalog/{id}`.
    /// `Ok(None)` on non-2xx (mirrors the TS `catalogGet`).
    pub async fn catalog_get(&self, id: &str) -> Result<Option<CatalogEndpoint>, TregError> {
        let Some(base) = self.settings.active_base() else {
            return Ok(None);
        };
        if !base_url_allowed(base) {
            return Ok(None);
        }
        let token = self
            .settings
            .resolve_token()
            .ok_or_else(|| TregError::NotConfigured(self.settings.token_env.clone()))?;
        let url = if self.settings.is_rawmate_proxy() {
            format!("{base}/api/v1/treg/catalog/{id}")
        } else {
            format!("{base}/catalog/endpoints/{id}")
        };
        let mut req = self.http.get(&url);
        req = if self.settings.is_rawmate_proxy() {
            req.header("Authorization", format!("Bearer {token}"))
        } else {
            req.header("X-Treg-Token", token)
        };
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let data: Value = resp.json().await?;
        Ok(catalog_endpoint_from(&data))
    }

    /// Read the org balance in USD via the admin token.
    /// `None` when `org_id` is unset, no token resolves, the request fails,
    /// or the response is non-2xx — callers must treat `None` as "unknown",
    /// never as zero. In proxy mode this reads the RawMate dashboard wallet
    /// (`wallet_usd_minor`) instead of a treg org balance.
    pub async fn balance_usd(&self) -> Option<f64> {
        if self.settings.is_rawmate_proxy() {
            // wallet_usd_minor is integer cents (same convention as the
            // RawMate payments wallet: 500 = $5.00).
            return self
                .rawmate_balance()
                .await
                .and_then(|b| b.wallet_usd_minor)
                .map(|m| m as f64 / 100.0);
        }
        let base = self.settings.active_base()?;
        if !base_url_allowed(base) {
            return None;
        }
        let org_id = self.settings.org_id.as_deref()?;
        let token = self.settings.resolve_admin_token()?;
        let url = format!("{base}/orgs/{org_id}/balance");
        let resp = self
            .http
            .get(&url)
            .header("X-Treg-Token", token)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let data: Value = resp.json().await.ok()?;
        // balance_micro preferred; fall back to balance_usd * 1e6.
        let micro = json_num(&data, "balance_micro")
            .or_else(|| json_num(&data, "balance_usd").map(|v| v * 1e6))?;
        Some(micro / 1_000_000.0)
    }

    /// Read the RawMate dashboard balance in proxy mode:
    /// `GET {api}/api/v1/treg/balance` →
    /// `{wallet_inr_minor, wallet_usd_minor, daily_cap_usd, spent_today_usd,
    /// can_spend}`. Returns `None` in direct mode, when no api base or token
    /// resolves, or on any transport/parse failure — callers must treat
    /// `None` as "unknown", never as zero.
    pub async fn rawmate_balance(&self) -> Option<RawmateBalance> {
        if !self.settings.is_rawmate_proxy() {
            return None;
        }
        let base = self.settings.active_base()?;
        if !base_url_allowed(base) {
            return None;
        }
        let token = self.settings.resolve_token()?;
        let resp = self
            .http
            .get(format!("{base}/api/v1/treg/balance"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let data: Value = resp.json().await.ok()?;
        Some(RawmateBalance {
            wallet_inr_minor: json_num(&data, "wallet_inr_minor").map(|v| v as i64),
            wallet_usd_minor: json_num(&data, "wallet_usd_minor").map(|v| v as i64),
            daily_cap_usd: json_num(&data, "daily_cap_usd"),
            spent_today_usd: json_num(&data, "spent_today_usd"),
            can_spend: data.get("can_spend").and_then(Value::as_bool),
        })
    }

    // ---- internals ----

    /// `customer=<sanitized>, feature=<sanitized>[, workspace=<sanitized>]`.
    fn meta_header(&self, opts: &TregCallOpts) -> String {
        let mut parts = vec![
            format!("customer={}", sanitize_meta_value(&self.customer)),
            format!("feature={}", sanitize_meta_value(&opts.feature)),
        ];
        if let Some(ws) = opts.workspace.as_deref() {
            let ws = ws.trim();
            // PII guard: any '@' or whitespace means the value could be an
            // email/address — drop it before it reaches treg ledger keys.
            // `looks_like_email` stays as a secondary stricter check.
            if !ws.is_empty()
                && !ws.contains('@')
                && !ws.chars().any(char::is_whitespace)
                && !looks_like_email(ws)
            {
                parts.push(format!("workspace={}", sanitize_meta_value(ws)));
            }
        }
        parts.join(", ")
    }

    /// Best-effort usage recording: append to the bounded `treg:calls` log
    /// and add `cost_micro` to today's per-customer spend key. Errors are
    /// swallowed — ledger writes must never fail a paid call.
    fn record_usage(
        &self,
        endpoint_id: &str,
        opts: &TregCallOpts,
        call_id: &str,
        cost_micro: i64,
    ) -> anyhow::Result<()> {
        // Bounded call log: keep the newest CALLS_LOG_CAP entries.
        let mut log = self.call_log();
        log.push(TregCallRecord {
            ts: Utc::now().to_rfc3339(),
            customer: self.customer.clone(),
            endpoint_id: endpoint_id.to_string(),
            feature: opts.feature.clone(),
            call_id: call_id.to_string(),
            cost_micro,
            idempotency_key: opts.idempotency_key.clone(),
        });
        if log.len() > CALLS_LOG_CAP {
            let drop = log.len() - CALLS_LOG_CAP;
            log.drain(..drop);
        }
        self.memory.kv_set_typed(CALLS_LOG_KEY, &log)?;

        // Daily spend accumulator (micro-USD integer).
        let key = spend_key(&self.customer);
        let spent = self
            .memory
            .kv_get_typed::<i64>(&key)?
            .unwrap_or(0)
            .saturating_add(cost_micro.max(0));
        self.memory.kv_set_typed(&key, &spent)?;
        Ok(())
    }
}

// ---- free helpers ----

/// Sanitize a meta-tag value: keep `[a-zA-Z0-9._:-]`, replace everything
/// else with `_`, truncate to 128 chars. These become treg ledger keys.
pub fn sanitize_meta_value(v: &str) -> String {
    v.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':') {
                c
            } else {
                '_'
            }
        })
        .take(128)
        .collect()
}

/// True when the value looks like an email address — such values are never
/// sent as workspace meta tags (PII in ledger keys).
pub fn looks_like_email(v: &str) -> bool {
    let v = v.trim();
    let Some((local, rest)) = v.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !local.contains(char::is_whitespace)
        && rest.contains('.')
        && !rest.contains(char::is_whitespace)
        && rest.split('.').all(|p| !p.is_empty())
        && !rest.contains('@')
}

/// Endpoint ids are dotted names (`treg.companies.enrich`) interpolated raw
/// into the URL path — anything outside `[a-zA-Z0-9._-]`, an empty id, or a
/// `..` traversal attempt is rejected before the request is built.
fn valid_endpoint_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `base_url` must be https; plain http is accepted only for loopback hosts
/// (local mock servers in tests/dev). Anything else would send
/// `X-Treg-Token` and request bodies over plaintext — and redirects are
/// disabled on the client, so a 3xx can never carry them cross-host.
fn base_url_allowed(base_url: &str) -> bool {
    let b = base_url.trim_end_matches('/');
    if b.starts_with("https://") {
        return true;
    }
    ["http://localhost", "http://127.0.0.1", "http://[::1]"]
        .iter()
        .any(|prefix| {
            b.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with(':') || rest.starts_with('/')
            })
        })
}

fn header_i64(resp: &reqwest::Response, name: &str) -> i64 {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.parse::<i64>()
                .ok()
                .or_else(|| s.parse::<f64>().ok().map(|f| f.round() as i64))
        })
        .unwrap_or(0)
}

/// Numeric JSON field as f64 — accepts integer or float encodings.
fn json_num(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| {
        x.as_f64()
            .or_else(|| x.as_str().and_then(|s| s.parse::<f64>().ok()))
    })
}

/// Cost metadata embedded in a proxy JSON body: prefers the integer
/// micro-USD field, falls back to a USD float field × 1e6. Returns 0 when
/// neither is present (same "no cost reported" semantics as a missing
/// `X-Treg-Cost-Micro` header).
fn json_cost_micro(data: &Value, micro_key: &str, usd_key: &str) -> i64 {
    json_num(data, micro_key)
        .or_else(|| json_num(data, usd_key).map(|v| v * 1e6))
        .map(|v| v.round() as i64)
        .unwrap_or(0)
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

fn catalog_endpoint_from(e: &Value) -> Option<CatalogEndpoint> {
    let id = e.get("id").and_then(|v| v.as_str())?.to_string();
    let name = e
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(&id)
        .to_string();
    let cost = e
        .get("cost_usd")
        .or_else(|| e.get("~$/call"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Some(CatalogEndpoint {
        id,
        name,
        description: e
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        method: e
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET")
            .to_string(),
        estimated_cost_usd: cost,
        price_unit: e
            .get("price_unit")
            .or_else(|| e.get("unit"))
            .and_then(|v| v.as_str())
            .unwrap_or("per_call")
            .to_string(),
        params: e.get("params").or_else(|| e.get("input_schema")).cloned(),
    })
}

/// Ledger key for today's (UTC) per-customer spend in micro-USD.
/// `treg:spend:{YYYY-MM-DD}:{customer}` — the customer is part of the key so
/// multiple customers sharing one `Memory` cannot inflate each other's cap.
fn spend_key(customer: &str) -> String {
    format!(
        "{}{}:{}",
        SPEND_KEY_PREFIX,
        Utc::now().format("%Y-%m-%d"),
        sanitize_meta_value(customer)
    )
}

/// Ledger key for a cached enrichment result.
pub(crate) fn enrich_cache_key(scope: &str) -> String {
    format!("{}{}", ENRICH_CACHE_PREFIX, scope)
}

/// Deterministic idempotency key: `rm-enrich-{sha256("{customer}:{scope}:{step}")[:20 hex]}`.
pub(crate) fn enrich_idempotency_key(customer: &str, scope: &str, step: &str) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(format!("{customer}:{scope}:{step}"));
    let hexed = hex::encode(h.finalize());
    format!("rm-enrich-{}", &hexed[..20])
}

// ---------------------------------------------------------------------------
// Tests — all HTTP goes to a local axum mock; no real treg traffic.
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
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Mutex;

    const TEST_TOKEN_ENV: &str = "RAWMATE_TREG_TEST_TOKEN";

    /// (status, response_headers, body) per mocked endpoint.
    type MockRoute = (u16, Vec<(String, String)>, Value);

    #[derive(Clone, Default)]
    struct MockState {
        /// endpoint_id/path -> canned response.
        routes: Arc<Mutex<HashMap<String, MockRoute>>>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
    }

    #[derive(Debug)]
    struct RecordedRequest {
        method: String,
        query: Option<String>,
        headers: Vec<(String, String)>,
        body: Option<Value>,
    }

    async fn handler(
        method: axum::http::Method,
        State(state): State<MockState>,
        uri: Uri,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> impl IntoResponse {
        let hdrs: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();
        let parsed_body = if body.is_empty() {
            None
        } else {
            serde_json::from_slice::<Value>(&body).ok()
        };
        let query_string = if q.is_empty() {
            None
        } else {
            Some(
                q.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("&"),
            )
        };
        state.requests.lock().unwrap().push(RecordedRequest {
            method: method.to_string(),
            query: query_string,
            headers: hdrs,
            body: parsed_body,
        });

        // Route on the full request path minus the /call/ prefix.
        let raw = uri.path().trim_start_matches('/');
        let key = raw.strip_prefix("call/").unwrap_or(raw).to_string();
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
        } else {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "no_route", "message": "unmocked"})),
            )
                .into_response()
        }
    }

    /// Spin up the mock on an ephemeral port. Returns (base_url, state).
    async fn mock_server() -> (String, MockState) {
        let state = MockState::default();
        let app = Router::new()
            .route("/call/{*path}", any(handler))
            .route("/catalog/search", any(handler))
            .route("/catalog/endpoints/{id}", any(handler))
            .route("/orgs/{org}/balance", any(handler))
            .route("/api/v1/treg/call", any(handler))
            .route("/api/v1/treg/catalog", any(handler))
            .route("/api/v1/treg/catalog/{id}", any(handler))
            .route("/api/v1/treg/balance", any(handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state)
    }

    fn test_settings(base_url: &str) -> TregSettings {
        TregSettings {
            base_url: base_url.to_string(),
            token_env: TEST_TOKEN_ENV.to_string(),
            daily_cap_usd: 2.0,
            job_ceiling_usd: 0.5,
            min_balance_usd: 1.0,
            timeout_secs: 5,
            ..Default::default()
        }
    }

    fn client_for(base_url: &str) -> (TregClient, Arc<Memory>) {
        std::env::set_var(TEST_TOKEN_ENV, "test-treg-token");
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(test_settings(base_url), mem.clone(), "test-customer");
        (client, mem)
    }

    fn header<'a>(req: &'a RecordedRequest, name: &str) -> Option<&'a str> {
        req.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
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

    #[tokio::test]
    async fn call_get_sends_headers_and_parses_cost() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "treg.companies.enrich",
            200,
            &[("X-Treg-Cost-Micro", "1200"), ("X-Treg-Call-Id", "call-1")],
            json!({"output": {"name": "Acme"}}),
        );
        let (client, mem) = client_for(&base);

        let res = client
            .call(
                "treg.companies.enrich",
                TregCallOpts {
                    feature: "company_profile".into(),
                    workspace: Some("job-123".into()),
                    idempotency_key: "ik-1".into(),
                    max_cost_usd: Some(0.4),
                    params: Some(BTreeMap::from([("q".into(), "acme".into())])),
                    ..Default::default()
                },
            )
            .await;

        assert!(res.ok);
        assert_eq!(res.status, 200);
        assert_eq!(res.cost_micro, 1200);
        assert_eq!(res.call_id.as_deref(), Some("call-1"));
        assert!(!res.replayed);
        assert_eq!(res.data.as_ref().unwrap()["output"]["name"], "Acme");

        {
            let reqs = state.requests.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            let r = &reqs[0];
            assert_eq!(r.method, "GET");
            assert_eq!(header(r, "x-treg-token"), Some("test-treg-token"));
            assert_eq!(
                header(r, "x-treg-meta"),
                Some("customer=test-customer, feature=company_profile, workspace=job-123")
            );
            assert_eq!(header(r, "idempotency-key"), Some("ik-1"));
            assert_eq!(header(r, "x-treg-route-max-cost"), Some("0.4"));
            assert!(r.query.as_deref().unwrap().contains("q=acme"));
        }

        // Ledger: spend + call log recorded.
        assert_eq!(client.daily_spend_usd().await, 0.0012);
        let log = client.call_log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].call_id, "call-1");
        assert_eq!(log[0].cost_micro, 1200);
        let _ = mem;
    }

    #[tokio::test]
    async fn call_post_sends_json_body() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "treg.people.email.verify",
            200,
            &[("X-Treg-Cost-Micro", "50")],
            json!({"ok": true}),
        );
        let (client, _) = client_for(&base);

        let res = client
            .call(
                "treg.people.email.verify",
                TregCallOpts {
                    feature: "email_verify".into(),
                    idempotency_key: "ik-2".into(),
                    body: Some(json!({"email": "a@b.com"})),
                    ..Default::default()
                },
            )
            .await;
        assert!(res.ok);
        let reqs = state.requests.lock().unwrap();
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].body.as_ref().unwrap()["email"], "a@b.com");
    }

    #[tokio::test]
    async fn replayed_flag_from_headers() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "ep",
            200,
            &[
                ("X-Treg-Cost-Micro", "0"),
                ("X-Treg-Original-Cost-Micro", "800"),
                ("X-Treg-Call-Id", "call-r"),
            ],
            json!({}),
        );
        let (client, _) = client_for(&base);
        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(res.ok);
        assert!(res.replayed);
        assert_eq!(res.original_cost_micro, 800);
        // Replays record usage with cost 0 — spend unchanged.
        assert_eq!(client.daily_spend_usd().await, 0.0);
        assert_eq!(client.call_log().len(), 1);
    }

    #[tokio::test]
    async fn error_taxonomy_user_safe_vs_team() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            // Whitelisted code on a non-402/429 status stays user-safe.
            "safe-err",
            400,
            &[("X-Treg-Error", "1")],
            json!({"error": "tag_spend_cap_reached", "message": "cap"}),
        );
        add_route(
            &state,
            "team-err",
            402,
            &[("X-Treg-Error", "1")],
            json!({"error": "insufficient_balance", "message": "top up at ..."}),
        );
        // A whitelisted-looking code on 429 is STILL team-level — never
        // user-safe, and the body must not leak.
        add_route(
            &state,
            "team-429",
            429,
            &[("X-Treg-Error", "1")],
            json!({"error": "tag_spend_cap_reached", "message": "secret balance url"}),
        );
        let (client, _) = client_for(&base);
        for (ep, want_safe) in [("safe-err", true), ("team-err", false), ("team-429", false)] {
            let res = client
                .call(
                    ep,
                    TregCallOpts {
                        feature: "f".into(),
                        idempotency_key: format!("k-{ep}"),
                        ..Default::default()
                    },
                )
                .await;
            assert!(!res.ok);
            assert_eq!(res.user_safe, want_safe, "{ep}");
            assert!(res.treg_error);
            if want_safe {
                // user_safe errors keep the provider body + message.
                assert!(res.data.is_some(), "{ep}");
                assert_eq!(res.error_message.as_deref(), Some("cap"), "{ep}");
            } else {
                // Non-user-safe errors never leak provider bodies.
                assert!(res.data.is_none(), "{ep}");
                let msg = res.error_message.as_deref().unwrap_or("");
                assert!(msg.starts_with("provider error "), "{ep}: {msg}");
                assert!(!msg.contains("secret"), "{ep}: {msg}");
            }
        }
    }

    #[tokio::test]
    async fn daily_cap_clamps_max_cost_to_remaining_budget() {
        let (base, state) = mock_server().await;
        add_route(&state, "ep", 200, &[("X-Treg-Cost-Micro", "1")], json!({}));
        let (client, mem) = client_for(&base); // daily_cap_usd = 2.0
                                               // Pre-seed $1.50 of today's spend → $0.50 remains.
        mem.kv_set_typed(&spend_key("test-customer"), &1_500_000i64)
            .unwrap();

        // Caller asks for $10 — clamped to the $0.50 remaining.
        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k1".into(),
                    max_cost_usd: Some(10.0),
                    ..Default::default()
                },
            )
            .await;
        assert!(res.ok);
        {
            let reqs = state.requests.lock().unwrap();
            assert_eq!(header(&reqs[0], "x-treg-route-max-cost"), Some("0.5"));
        }

        // No caller cap → remaining budget is sent as the ceiling.
        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k2".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(res.ok);
        {
            let reqs = state.requests.lock().unwrap();
            // Spend grew by 1 micro — still ~0.5 remaining (0.499999).
            let h = header(&reqs[1], "x-treg-route-max-cost").unwrap();
            assert!(h.starts_with("0.4999") || h.starts_with("0.5"), "{h}");
        }
    }

    #[tokio::test]
    async fn daily_cap_ledger_read_failure_fails_closed() {
        let (base, state) = mock_server().await;
        add_route(&state, "ep", 200, &[], json!({}));
        std::env::set_var(TEST_TOKEN_ENV, "test-treg-token");
        // File-backed DB so a second connection can break the kv table —
        // kv_get_typed swallows bad values, so a real SQLite error is the
        // only way to exercise the fail-closed path.
        let dir = std::env::temp_dir().join(format!("rawmate-treg-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mem.db");
        let mem = Arc::new(Memory::open(&db_path).unwrap());
        let client = TregClient::new(test_settings(&base), mem, "test-customer");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.busy_timeout(Duration::from_secs(5)).unwrap();
            conn.execute("DROP TABLE kv", []).unwrap();
        }

        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(!res.ok);
        assert_eq!(res.status, 0);
        assert_eq!(res.error_code.as_deref(), Some("ledger_unavailable"));
        assert!(!res.user_safe);
        // Nothing reached the mock server.
        assert!(state.requests.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn non_positive_max_cost_sends_no_header_when_cap_disabled() {
        let (base, state) = mock_server().await;
        add_route(&state, "ep", 200, &[], json!({}));
        std::env::set_var(TEST_TOKEN_ENV, "test-treg-token");
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(
            TregSettings {
                base_url: base,
                token_env: TEST_TOKEN_ENV.to_string(),
                daily_cap_usd: 0.0, // cap disabled → no forced clamp
                timeout_secs: 5,
                ..Default::default()
            },
            mem,
            "c",
        );
        for (i, mc) in [Some(0.0), Some(-1.5), Some(f64::NAN), None]
            .into_iter()
            .enumerate()
        {
            let res = client
                .call(
                    "ep",
                    TregCallOpts {
                        feature: "f".into(),
                        idempotency_key: format!("k{i}"),
                        max_cost_usd: mc,
                        ..Default::default()
                    },
                )
                .await;
            assert!(res.ok);
        }
        let reqs = state.requests.lock().unwrap();
        assert_eq!(reqs.len(), 4);
        for r in reqs.iter() {
            assert!(header(r, "x-treg-route-max-cost").is_none());
        }
    }

    #[tokio::test]
    async fn redirect_is_not_followed() {
        let (base, state) = mock_server().await;
        // 302 to another (unreachable) host — must surface as an error,
        // never be followed with our auth headers.
        add_route(
            &state,
            "redir",
            302,
            &[("Location", "http://169.254.169.254/latest")],
            json!({}),
        );
        let (client, _) = client_for(&base);
        let res = client
            .call(
                "redir",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(!res.ok);
        assert_eq!(res.status, 302);
        assert!(!res.user_safe);
    }

    #[tokio::test]
    async fn insecure_base_url_and_bad_endpoint_id_refused() {
        let (base, state) = mock_server().await;
        std::env::set_var(TEST_TOKEN_ENV, "test-treg-token");
        let mem = Arc::new(Memory::in_memory().unwrap());
        // http to a non-loopback host is rejected before any request.
        let client = TregClient::new(
            TregSettings {
                base_url: "http://treg.example.com".into(),
                token_env: TEST_TOKEN_ENV.to_string(),
                timeout_secs: 5,
                ..Default::default()
            },
            mem,
            "c",
        );
        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(!res.ok);
        assert_eq!(res.error_code.as_deref(), Some("insecure_base_url"));

        // Path-escape attempts in the endpoint id are rejected too.
        let (client2, _) = client_for(&base);
        for bad in ["a/b", "..", "a b", "a?b", "a#b", "a%b", ""] {
            let res = client2
                .call(
                    bad,
                    TregCallOpts {
                        feature: "f".into(),
                        idempotency_key: "k".into(),
                        ..Default::default()
                    },
                )
                .await;
            assert!(!res.ok, "{bad:?} must be refused");
            assert_eq!(
                res.error_code.as_deref(),
                Some("invalid_endpoint_id"),
                "{bad:?}"
            );
        }
        assert!(state.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn workspace_with_at_or_whitespace_never_reaches_meta() {
        let (base, state) = mock_server().await;
        add_route(&state, "ep", 200, &[], json!({}));
        let (client, _) = client_for(&base);
        for ws in ["user@localhost", "a@b", "has space", "trailing@"] {
            client
                .call(
                    "ep",
                    TregCallOpts {
                        feature: "f".into(),
                        workspace: Some(ws.into()),
                        idempotency_key: format!("k-{ws}"),
                        ..Default::default()
                    },
                )
                .await;
        }
        // A clean workspace still passes through.
        client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    workspace: Some("job-42".into()),
                    idempotency_key: "k-ok".into(),
                    ..Default::default()
                },
            )
            .await;
        let reqs = state.requests.lock().unwrap();
        assert_eq!(reqs.len(), 5);
        for r in &reqs[..4] {
            let meta = header(r, "x-treg-meta").unwrap();
            assert!(!meta.contains("workspace"), "{meta}");
            assert!(!meta.contains('@'), "{meta}");
        }
        assert!(header(&reqs[4], "x-treg-meta")
            .unwrap()
            .contains("workspace=job-42"));
    }

    #[tokio::test]
    async fn daily_cap_short_circuits_before_http() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "ep",
            200,
            &[
                ("X-Treg-Cost-Micro", "3000000"), // $3 > $2 cap
                ("X-Treg-Call-Id", "call-cap"),
            ],
            json!({}),
        );
        let (client, _) = client_for(&base);

        let first = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k1".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(first.ok);
        assert_eq!(client.daily_spend_usd().await, 3.0);

        let second = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k2".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(!second.ok);
        assert_eq!(second.status, 429);
        assert_eq!(second.error_code.as_deref(), Some("user_daily_cap"));
        assert!(second.user_safe);

        // Only the first call hit the mock server.
        assert_eq!(state.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn meta_sanitization_and_email_workspace_skip() {
        let (base, state) = mock_server().await;
        add_route(&state, "ep", 200, &[], json!({}));
        let (client, _) = client_for(&base);
        client
            .call(
                "ep",
                TregCallOpts {
                    feature: "weird feature!".into(),
                    workspace: Some("person@example.com".into()),
                    idempotency_key: "k".into(),
                    ..Default::default()
                },
            )
            .await;
        let reqs = state.requests.lock().unwrap();
        let meta = header(&reqs[0], "x-treg-meta").unwrap();
        assert!(meta.starts_with("customer=test-customer"));
        assert!(meta.contains("feature=weird_feature_"));
        assert!(
            !meta.contains("workspace"),
            "email workspace must be skipped"
        );
        assert!(!meta.contains('@'));
    }

    #[tokio::test]
    async fn transport_error_returns_status_zero() {
        // Point at a closed port.
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(
            TregSettings {
                base_url: "http://127.0.0.1:1".into(),
                token_env: TEST_TOKEN_ENV.to_string(),
                timeout_secs: 2,
                ..Default::default()
            },
            mem,
            "c",
        );
        std::env::set_var(TEST_TOKEN_ENV, "tok");
        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(!res.ok);
        assert_eq!(res.status, 0);
        assert!(res.treg_error);
        assert!(!res.user_safe);
    }

    #[tokio::test]
    async fn catalog_search_and_get() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "catalog/search",
            200,
            &[],
            json!({"endpoints": [
                {"id": "ep1", "name": "Enrich", "method": "POST",
                 "cost_usd": 0.02, "price_unit": "per_call"},
                {"id": "ep2"}
            ]}),
        );
        add_route(
            &state,
            "catalog/endpoints/ep1",
            200,
            &[],
            json!({"id": "ep1", "name": "Enrich", "params": {"domain": "string"}}),
        );
        let (client, _) = client_for(&base);

        let hits = client.catalog_search("enrich", 10).await.unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id, "ep1");
        assert_eq!(hits[0].method, "POST");
        assert_eq!(hits[0].estimated_cost_usd, 0.02);
        assert_eq!(hits[1].name, "ep2"); // name falls back to id
        assert_eq!(hits[1].method, "GET");

        let one = client.catalog_get("ep1").await.unwrap().unwrap();
        assert_eq!(one.params.as_ref().unwrap()["domain"], "string");
        let missing = client.catalog_get("nope").await.unwrap();
        assert!(missing.is_none());
    }

    #[tokio::test]
    async fn balance_usd_uses_admin_token_and_org() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "orgs/org-1/balance",
            200,
            &[],
            json!({"balance_micro": 2_500_000}),
        );
        // Unique env var names — tests run in parallel and env is
        // process-global, so never share token_env across tests.
        std::env::set_var("RAWMATE_TREG_TEST_TOKEN_BAL", "member-tok");
        std::env::set_var("RAWMATE_TREG_TEST_ADMIN", "admin-tok");
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(
            TregSettings {
                base_url: base.clone(),
                token_env: "RAWMATE_TREG_TEST_TOKEN_BAL".to_string(),
                admin_token_env: Some("RAWMATE_TREG_TEST_ADMIN".into()),
                org_id: Some("org-1".into()),
                timeout_secs: 5,
                ..Default::default()
            },
            mem,
            "c",
        );
        assert_eq!(client.balance_usd().await, Some(2.5));
        let reqs = state.requests.lock().unwrap();
        assert_eq!(header(&reqs[0], "x-treg-token"), Some("admin-tok"));
        std::env::remove_var("RAWMATE_TREG_TEST_TOKEN_BAL");
        std::env::remove_var("RAWMATE_TREG_TEST_ADMIN");
    }

    #[tokio::test]
    async fn unconfigured_client_never_calls() {
        // Env var name that is never set anywhere — do NOT remove a shared
        // var (tests run in parallel; removal would race other tests).
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(
            TregSettings {
                base_url: "http://127.0.0.1:1".into(),
                token_env: "RAWMATE_TREG_DEFINITELY_UNSET_VAR".to_string(),
                ..Default::default()
            },
            mem,
            "c",
        );
        assert!(!client.is_configured());
        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(!res.ok);
        assert_eq!(res.status, 0);
    }

    // ---- RawMate proxy mode ----

    const PROXY_TOKEN_ENV: &str = "RAWMATE_TREG_TEST_PROXY_TOKEN";

    fn proxy_settings(base_url: &str) -> TregSettings {
        TregSettings {
            mode: TregMode::Rawmate,
            api_base_url: Some(base_url.to_string()),
            token_env: PROXY_TOKEN_ENV.to_string(),
            daily_cap_usd: 2.0,
            timeout_secs: 5,
            ..Default::default()
        }
    }

    fn proxy_client(base_url: &str) -> TregClient {
        std::env::set_var(PROXY_TOKEN_ENV, "test-rmt-token");
        let mem = Arc::new(Memory::in_memory().unwrap());
        TregClient::new(proxy_settings(base_url), mem, "proxy-customer")
    }

    #[tokio::test]
    async fn proxy_call_posts_envelope_with_bearer_auth() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "api/v1/treg/call",
            200,
            &[("X-Treg-Cost-Micro", "900"), ("X-Treg-Call-Id", "pc-1")],
            json!({"output": {"name": "Acme"}}),
        );
        let client = proxy_client(&base);

        let res = client
            .call(
                "treg.companies.enrich",
                TregCallOpts {
                    feature: "company_profile".into(),
                    workspace: Some("job-9".into()),
                    idempotency_key: "pk-1".into(),
                    max_cost_usd: Some(0.4),
                    params: Some(BTreeMap::from([("q".into(), "acme".into())])),
                    ..Default::default()
                },
            )
            .await;
        assert!(res.ok);
        assert_eq!(res.cost_micro, 900);
        assert_eq!(res.call_id.as_deref(), Some("pc-1"));

        {
            let reqs = state.requests.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            let r = &reqs[0];
            assert_eq!(r.method, "POST");
            // Bearer auth, never the treg token header.
            assert_eq!(header(r, "authorization"), Some("Bearer test-rmt-token"));
            assert!(header(r, "x-treg-token").is_none());
            // Meta + idempotency headers still sent for ledger tagging.
            assert_eq!(header(r, "idempotency-key"), Some("pk-1"));
            assert!(header(r, "x-treg-meta")
                .unwrap()
                .contains("workspace=job-9"));
            // JSON envelope carries everything the proxy needs.
            let body = r.body.as_ref().unwrap();
            assert_eq!(body["endpoint_id"], "treg.companies.enrich");
            assert_eq!(body["feature"], "company_profile");
            assert_eq!(body["idempotency_key"], "pk-1");
            assert_eq!(body["params"]["q"], "acme");
            assert_eq!(body["max_cost_usd"], json!(0.4));
        }
        assert!(client.daily_spend_usd().await > 0.0);
    }

    #[tokio::test]
    async fn proxy_call_reads_cost_metadata_from_body() {
        let (base, state) = mock_server().await;
        // No X-Treg-* headers — the proxy embeds cost/call metadata in JSON.
        add_route(
            &state,
            "api/v1/treg/call",
            200,
            &[],
            json!({
                "output": {"ok": true},
                "cost_micro": 1234,
                "call_id": "body-call-1",
                "replayed": false
            }),
        );
        let client = proxy_client(&base);
        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "bk".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(res.ok);
        assert_eq!(res.cost_micro, 1234);
        assert_eq!(res.call_id.as_deref(), Some("body-call-1"));
        assert!(!res.replayed);
        assert_eq!(client.daily_spend_usd().await, 0.001234);

        // A replayed body flag is honoured too.
        add_route(
            &state,
            "api/v1/treg/call",
            200,
            &[],
            json!({"output": {}, "original_cost_micro": 500, "cost_micro": 0, "call_id": "r1", "replayed": true}),
        );
        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "bk2".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(res.ok);
        assert!(res.replayed);
        assert_eq!(res.original_cost_micro, 500);
    }

    #[tokio::test]
    async fn proxy_catalog_and_balance_endpoints() {
        let (base, state) = mock_server().await;
        add_route(
            &state,
            "api/v1/treg/catalog",
            200,
            &[],
            json!({"endpoints": [{"id": "ep1", "name": "Enrich", "method": "POST", "cost_usd": 0.02}]}),
        );
        add_route(
            &state,
            "api/v1/treg/catalog/ep1",
            200,
            &[],
            json!({"id": "ep1", "name": "Enrich", "params": {"domain": "string"}}),
        );
        add_route(
            &state,
            "api/v1/treg/balance",
            200,
            &[],
            json!({
                "wallet_inr_minor": 19900,
                "wallet_usd_minor": 250,
                "daily_cap_usd": 2.0,
                "spent_today_usd": 0.12,
                "can_spend": true
            }),
        );
        let client = proxy_client(&base);

        let hits = client.catalog_search("enrich", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "ep1");
        let one = client.catalog_get("ep1").await.unwrap().unwrap();
        assert_eq!(one.params.as_ref().unwrap()["domain"], "string");

        let bal = client.rawmate_balance().await.unwrap();
        assert_eq!(bal.wallet_inr_minor, Some(19900));
        assert_eq!(bal.wallet_usd_minor, Some(250));
        assert_eq!(bal.daily_cap_usd, Some(2.0));
        assert_eq!(bal.spent_today_usd, Some(0.12));
        assert_eq!(bal.can_spend, Some(true));
        // balance_usd() reads the USD wallet in proxy mode (250 cents = $2.50).
        assert_eq!(client.balance_usd().await, Some(2.5));

        let reqs = state.requests.lock().unwrap();
        for r in reqs.iter() {
            assert_eq!(r.method, "GET");
            assert_eq!(header(r, "authorization"), Some("Bearer test-rmt-token"));
            assert!(header(r, "x-treg-token").is_none());
        }
    }

    #[tokio::test]
    async fn proxy_without_api_base_fails_locally() {
        std::env::set_var(PROXY_TOKEN_ENV, "test-rmt-token");
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(
            TregSettings {
                mode: TregMode::Rawmate,
                api_base_url: None,
                token_env: PROXY_TOKEN_ENV.to_string(),
                timeout_secs: 5,
                ..Default::default()
            },
            mem,
            "c",
        );
        let res = client
            .call(
                "ep",
                TregCallOpts {
                    feature: "f".into(),
                    idempotency_key: "k".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(!res.ok);
        assert_eq!(res.error_code.as_deref(), Some("proxy_not_configured"));
        assert!(client.rawmate_balance().await.is_none());
    }

    #[tokio::test]
    async fn proxy_mode_falls_back_to_network_api_base() {
        let cfg = rawmate_config::Config {
            data_provider: rawmate_config::TregConfig {
                mode: rawmate_config::TregMode::Rawmate,
                ..Default::default()
            },
            network: rawmate_config::NetworkConfig {
                api_base_url: Some("https://www.rawmatecustom.com/".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let s = TregSettings::from_config(&cfg);
        assert_eq!(s.mode, TregMode::Rawmate);
        assert_eq!(
            s.api_base_url.as_deref(),
            Some("https://www.rawmatecustom.com")
        );

        // Explicit [data_provider] api_base_url wins over [network].
        let cfg2 = rawmate_config::Config {
            data_provider: rawmate_config::TregConfig {
                mode: rawmate_config::TregMode::Rawmate,
                api_base_url: Some("https://treg-proxy.example.com".into()),
                ..Default::default()
            },
            network: rawmate_config::NetworkConfig {
                api_base_url: Some("https://www.rawmatecustom.com".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let s2 = TregSettings::from_config(&cfg2);
        assert_eq!(
            s2.api_base_url.as_deref(),
            Some("https://treg-proxy.example.com")
        );

        // Direct mode ignores the fallback.
        let s3 = TregSettings::from_config(&rawmate_config::Config::default());
        assert_eq!(s3.mode, TregMode::Direct);
        assert!(s3.api_base_url.is_none());
    }

    // ---- unit tests for pure helpers ----

    #[test]
    fn sanitize_meta_value_rules() {
        assert_eq!(sanitize_meta_value("a b@c.com"), "a_b_c.com");
        assert_eq!(sanitize_meta_value("ok.Name-1:x_y"), "ok.Name-1:x_y");
        let long = "x".repeat(200);
        assert_eq!(sanitize_meta_value(&long).len(), 128);
    }

    #[test]
    fn looks_like_email_cases() {
        assert!(looks_like_email("a@b.com"));
        assert!(!looks_like_email("job-123"));
        assert!(!looks_like_email("a@b"));
        assert!(!looks_like_email("not an email @ x"));
    }

    #[test]
    fn settings_from_config_defaults_and_overrides() {
        let cfg = rawmate_config::Config {
            data_provider: rawmate_config::TregConfig {
                base_url: Some("https://treg.example.com/".into()),
                org_id: Some("org-9".into()),
                daily_cap_usd: Some(0.0),
                ..Default::default()
            },
            ..Default::default()
        };
        let s = TregSettings::from_config(&cfg);
        assert_eq!(s.base_url, "https://treg.example.com"); // trailing slash trimmed
        assert_eq!(s.token_env, DEFAULT_TOKEN_ENV);
        assert_eq!(s.org_id.as_deref(), Some("org-9"));
        assert_eq!(s.daily_cap_usd, 0.0);
        assert_eq!(s.job_ceiling_usd, DEFAULT_JOB_CEILING_USD);
        assert_eq!(s.min_balance_usd, DEFAULT_MIN_BALANCE_USD);
        assert_eq!(s.timeout_secs, DEFAULT_TIMEOUT_SECS);

        let d = TregSettings::from_config(&rawmate_config::Config::default());
        assert_eq!(d.base_url, DEFAULT_BASE_URL);
        assert_eq!(d.daily_cap_usd, DEFAULT_DAILY_CAP_USD);
    }

    #[test]
    fn idempotency_key_format() {
        let k = enrich_idempotency_key("cust", "scope", "step");
        assert!(k.starts_with("rm-enrich-"));
        assert_eq!(k.len(), "rm-enrich-".len() + 20);
        // Deterministic.
        assert_eq!(k, enrich_idempotency_key("cust", "scope", "step"));
        assert_ne!(k, enrich_idempotency_key("cust", "scope", "other"));
    }

    #[test]
    fn token_env_default_falls_back_to_legacy_treg_token() {
        // Save/restore real env so the test is hermetic.
        let old_data = std::env::var(DEFAULT_TOKEN_ENV).ok();
        let old_legacy = std::env::var(LEGACY_TOKEN_ENV).ok();
        let old_admin = std::env::var(DEFAULT_ADMIN_TOKEN_ENV).ok();
        let old_admin_legacy = std::env::var(LEGACY_ADMIN_TOKEN_ENV).ok();

        let s = TregSettings::default();
        assert_eq!(s.token_env, DEFAULT_TOKEN_ENV);

        // Neither set -> unresolved.
        std::env::remove_var(DEFAULT_TOKEN_ENV);
        std::env::remove_var(LEGACY_TOKEN_ENV);
        assert!(s.resolve_token().is_none());

        // Legacy TREG_TOKEN alone still resolves (pre-rename setups).
        std::env::set_var(LEGACY_TOKEN_ENV, "legacy-token");
        assert_eq!(s.resolve_token().as_deref(), Some("legacy-token"));

        // New name wins when both are set.
        std::env::set_var(DEFAULT_TOKEN_ENV, "new-token");
        assert_eq!(s.resolve_token().as_deref(), Some("new-token"));

        // Admin token: defaults resolve new-then-legacy, then the token.
        std::env::remove_var(DEFAULT_ADMIN_TOKEN_ENV);
        std::env::remove_var(LEGACY_ADMIN_TOKEN_ENV);
        assert_eq!(
            s.resolve_admin_token().as_deref(),
            Some("new-token"),
            "falls back to the regular token"
        );
        std::env::set_var(LEGACY_ADMIN_TOKEN_ENV, "legacy-admin");
        assert_eq!(s.resolve_admin_token().as_deref(), Some("legacy-admin"));
        std::env::set_var(DEFAULT_ADMIN_TOKEN_ENV, "new-admin");
        assert_eq!(s.resolve_admin_token().as_deref(), Some("new-admin"));

        // Restore.
        for (k, v) in [
            (DEFAULT_TOKEN_ENV, old_data),
            (LEGACY_TOKEN_ENV, old_legacy),
            (DEFAULT_ADMIN_TOKEN_ENV, old_admin),
            (LEGACY_ADMIN_TOKEN_ENV, old_admin_legacy),
        ] {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}
