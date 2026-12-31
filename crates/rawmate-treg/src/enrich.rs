//! Company-enrichment pipeline — Rust port of the TS
//! `lib/treg/enrichment.ts` orchestrator + `lib/treg/providers/tregBlitzProvider.ts`.
//!
//! Flow (per job, ceiling `settings.job_ceiling_usd`, default $0.50):
//!
//! 1. Resolve domain — the request `domain` is a *hint* only, normalised via
//!    [`normalize_domain`]. There is deliberately NO EXA/web fallback: when no
//!    domain resolves we use a deterministic slug ([`domain_key`]) for the
//!    cache key and idempotency scope, but the slug is NEVER sent upstream as
//!    a `domain` field (deviation from the TS provider, which leaked the slug
//!    into `email_find` bodies — the brief forbids it).
//! 2. 48h KV cache (`enrich:cache:{key}`) — `complete` and `partial` results
//!    are cached; `failed` is not.
//! 3. `treg.companies.enrich` (POST `{domain?, name}`) → company profile.
//! 4. `blitzapi.people.employee-finder` (POST, needs `linkedin_url`) → up to
//!    10 decision-makers filtered to sales/ops/procurement job functions.
//! 5. Dedup → `treg.people.email.find` for up to 5 people with a LinkedIn URL
//!    and no email (per-call remaining budget).
//! 6. `treg.people.email.verify` for still-`unverified` emails.
//! 7. Final dedup (US-first sort) → status `complete | partial | failed`.
//!
//! Every stage goes through [`TregClient::call`], so the daily spend cap,
//! usage ledger, `X-Treg-Meta` tagging, and idempotency keys
//! (`rm-enrich-{sha256(customer:scope:step)[:20]}`) all apply uniformly.
//! `require_provider` jobs additionally refuse to run when the readable
//! provider balance is below `settings.min_balance_usd`.

use crate::client::{
    enrich_cache_key, enrich_idempotency_key, TregCallOpts, TregClient, TregError,
    ENRICH_CACHE_TTL_SECS,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

// Stable endpoint IDs — confirmed from the treg catalog; never resolved via
// catalog search at runtime.
pub const ENDPOINT_COMPANY_ENRICH: &str = "treg.companies.enrich";
pub const ENDPOINT_EMPLOYEE_FINDER: &str = "blitzapi.people.employee-finder";
pub const ENDPOINT_EMAIL_FIND: &str = "treg.people.email.find";
pub const ENDPOINT_EMAIL_VERIFY: &str = "treg.people.email.verify";

/// blitzapi job-function filter — Title Case phrases exactly as the provider
/// expects (invalid values 400 the whole call).
const JOB_FUNCTIONS: &[&str] = &[
    "Sales & Business Development",
    "Operations",
    "General Business & Management",
    "Purchasing",
];

// ---------------------------------------------------------------------------
// Types (mirror the TS EnrichmentResult graph)
// ---------------------------------------------------------------------------

/// Normalised company profile returned by `treg.companies.enrich`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompanyProfile {
    pub name: String,
    pub domain: Option<String>,
    pub description: Option<String>,
    pub industry: Option<String>,
    pub employee_count: Option<String>,
    pub location: Option<String>,
    pub phone: Option<String>,
    /// Company LinkedIn URL — required by the employee-finder stage.
    pub linkedin_url: Option<String>,
    pub founded_year: Option<i64>,
    pub technologies: Vec<String>,
    pub signals: Vec<CompanySignal>,
}

/// A company signal (news/funding/hiring observation).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanySignal {
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub observed_at: Option<String>,
}

/// Email deliverability status after `treg.people.email.verify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EmailStatus {
    Verified,
    Unverified,
    Risky,
    Invalid,
    Unknown,
}

/// Contact-confidence bucket, mirroring the TS `HIGH | MEDIUM | LOW`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ContactConfidence {
    High,
    Medium,
    Low,
}

/// One decision-maker / contact row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionMaker {
    pub name: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub title: Option<String>,
    pub linkedin_url: Option<String>,
    pub email: Option<String>,
    pub email_status: EmailStatus,
    pub phone: Option<String>,
    /// Endpoint that produced this row (e.g. `blitzapi.people.employee-finder`).
    pub source: String,
    pub confidence: ContactConfidence,
    /// Heuristic 0–100 decision-maker score ([`dm_score`]).
    pub decision_maker_score: i64,
    /// ISO country code from the person's location — US-first ranking.
    pub country_code: Option<String>,
}

/// Terminal status of an enrichment job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnrichStatus {
    Complete,
    Partial,
    Failed,
}

/// What was asked for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrichInput {
    pub company_name: String,
    /// Resolved domain, or the deterministic slug when none resolved.
    pub domain: String,
}

/// The enrichment result — mirror of the TS `EnrichmentResult`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrichOutcome {
    /// Job id: the caller-supplied `job_id`, or a fresh UUID v4.
    pub job_id: String,
    pub input: EnrichInput,
    pub company_profile: Option<CompanyProfile>,
    pub decision_makers: Vec<DecisionMaker>,
    /// RFC 3339 timestamp.
    pub enriched_at: String,
    /// Total settled cost across all stages, micro-USD.
    pub total_cost_micro: i64,
    pub status: EnrichStatus,
    /// Stage names that contributed data (`domain`, `company`, `people`,
    /// `email_find`, `email_verify`).
    pub stages_completed: Vec<String>,
    /// True when served from the 48h KV cache (no provider spend).
    pub cache_hit: bool,
    /// Whether the provider balance was actually read for this run — only
    /// attempted for `require_provider` jobs. `false` means "unknown",
    /// never "zero".
    #[serde(default)]
    pub balance_checked: bool,
    /// Readable provider balance in USD at job start, when known.
    #[serde(default)]
    pub balance_usd: Option<f64>,
}

/// Progress event emitted through the `on_progress` callback — mirror of the
/// TS `EnrichmentProgress`.
#[derive(Debug, Clone)]
pub struct EnrichStage {
    /// `domain` | `company` | `people` | `email_find` | `email_verify` | `save` | `done`
    pub stage: &'static str,
    pub message: &'static str,
    pub done: bool,
}

/// Input to [`TregClient::enrich_company`].
#[derive(Debug, Clone)]
pub struct EnrichRequest {
    pub company_name: String,
    /// Domain hint — normalised; `None`/invalid means "no reliable domain"
    /// (slug cache key, name-only upstream calls).
    pub domain: Option<String>,
    /// Pre-allocated job id (e.g. a pending paid job). `None` → UUID v4.
    pub job_id: Option<String>,
    /// Paid mode: require a configured provider and a readable balance ≥
    /// `min_balance_usd` before spending.
    pub require_provider: bool,
    /// Optional per-job total budget cap in USD — the effective ceiling
    /// becomes `min(job_ceiling_usd, max_cost_usd)`. `None`/non-finite/
    /// non-positive values fall back to the configured job ceiling.
    pub max_cost_usd: Option<f64>,
}

/// KV cache entry: outcome + write timestamp (unix seconds).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    created_at: i64,
    outcome: EnrichOutcome,
}

// ---------------------------------------------------------------------------
// Pure helpers (ported 1:1 from the TS provider)
// ---------------------------------------------------------------------------

/// Normalise a domain hint: lowercase, strip scheme/`www.`/path/query.
/// Returns `None` when the result cannot be a domain.
pub fn normalize_domain(raw: &str) -> Option<String> {
    let cleaned = raw
        .trim()
        .to_lowercase()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_start_matches("www.")
        .to_string();
    let s = cleaned
        .split('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    if s.is_empty() || !s.contains('.') || s.len() < 4 {
        return None;
    }
    Some(s.to_string())
}

/// Deterministic slug used as cache key / idempotency scope when no real
/// domain resolved. Never sent upstream as a domain.
pub fn domain_key(company_name: &str) -> String {
    let mut out = String::with_capacity(company_name.len());
    let mut last_dash = true; // suppress leading dash
    for c in company_name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Normalise a LinkedIn URL-ish value to a real `http(s)://` URL or `None`.
/// Bare handles / junk strings would burn a paid employee-finder call.
pub fn normalize_linkedin_url(v: &str) -> Option<String> {
    let s = v.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(s.to_string());
    }
    if lower.starts_with("linkedin.com/") || lower.starts_with("www.linkedin.com/") {
        return Some(format!("https://{s}"));
    }
    None
}

/// Split a full name into (first, last). Mirrors the TS `splitName`.
pub fn split_name(full_name: &str) -> (Option<String>, Option<String>) {
    let parts: Vec<&str> = full_name.split_whitespace().collect();
    match parts.len() {
        0 => (None, None),
        1 => (Some(parts[0].to_string()), None),
        _ => (Some(parts[0].to_string()), Some(parts[1..].join(" "))),
    }
}

/// JS `\b`-style word-boundary phrase match on an already-lowercased title.
fn has_phrase(lower_title: &str, phrase: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    lower_title.match_indices(phrase).any(|(i, _)| {
        let before_ok = lower_title[..i]
            .chars()
            .next_back()
            .map(|c| !is_word(c))
            .unwrap_or(true);
        let after = &lower_title[i + phrase.len()..];
        let after_ok = after.chars().next().map(|c| !is_word(c)).unwrap_or(true);
        before_ok && after_ok
    })
}

/// Decision-maker heuristic score (0–100) from a job title.
pub fn dm_score(title: Option<&str>) -> i64 {
    let t = title.unwrap_or("").to_lowercase();
    if ["ceo", "founder", "owner", "managing director", "md"]
        .iter()
        .any(|p| has_phrase(&t, p))
    {
        return 95;
    }
    if ["procurement", "purchasing", "supply chain", "sourcing"]
        .iter()
        .any(|p| has_phrase(&t, p))
    {
        return 90;
    }
    if ["director", "vp", "vice president", "head of", "chief"]
        .iter()
        .any(|p| has_phrase(&t, p))
    {
        return 80;
    }
    if ["manager", "officer"].iter().any(|p| has_phrase(&t, p)) {
        return 65;
    }
    40
}

/// Map a `treg.people.email.verify` response body to an [`EmailStatus`].
/// Unwraps `data.output ?? data` like the TS provider.
pub fn map_email_verify_status(data: &Value) -> EmailStatus {
    let out = match data.get("output") {
        Some(v) if !v.is_null() => v,
        _ => data,
    };
    let s = ["status", "result", "verdict"]
        .iter()
        .filter_map(|k| out.get(*k).and_then(Value::as_str))
        .next()
        .unwrap_or("")
        .to_lowercase();
    match s.as_str() {
        "valid" | "deliverable" | "verified" => EmailStatus::Verified,
        "risky" | "accept_all" | "catch_all" => EmailStatus::Risky,
        "invalid" | "undeliverable" => EmailStatus::Invalid,
        _ => EmailStatus::Unverified,
    }
}

/// Dedup decision-makers by email → linkedin → name, keeping the highest
/// score per key, then US-first sort (US `country_code` above equal-scored
/// foreign contacts, then score desc). Mirrors the TS `dedup`.
pub fn dedup_decision_makers(people: Vec<DecisionMaker>) -> Vec<DecisionMaker> {
    let mut best: std::collections::HashMap<String, DecisionMaker> =
        std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for (i, p) in people.into_iter().enumerate() {
        let key = p
            .email
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(|e| e.to_lowercase())
            .or_else(|| p.linkedin_url.as_deref().map(|l| l.to_lowercase()))
            .or_else(|| match (&p.first_name, &p.last_name) {
                (Some(f), Some(l)) if !f.is_empty() || !l.is_empty() => {
                    Some(format!("{}:{}", f.to_lowercase(), l.to_lowercase()))
                }
                _ => None,
            })
            .unwrap_or_else(|| format!("anon:{i}"));
        match best.get(&key) {
            Some(existing) if existing.decision_maker_score >= p.decision_maker_score => {}
            _ => {
                if !best.contains_key(&key) {
                    order.push(key.clone());
                }
                best.insert(key, p);
            }
        }
    }
    let mut out: Vec<DecisionMaker> = order.into_iter().filter_map(|k| best.remove(&k)).collect();
    out.sort_by(|a, b| {
        let us_a = a.country_code.as_deref() == Some("US");
        let us_b = b.country_code.as_deref() == Some("US");
        us_b.cmp(&us_a)
            .then(b.decision_maker_score.cmp(&a.decision_maker_score))
    });
    out
}

// ---- JSON field helpers ----

fn non_empty_str(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

/// First non-empty string among `keys` on `obj`.
fn first_str<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|k| obj.get(*k).and_then(non_empty_str))
        .next()
}

/// Stringify a JSON scalar the way JS `String(x)` would for our fields.
fn scalar_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn array_field<'a>(obj: &'a Value, keys: &[&str]) -> &'a [Value] {
    keys.iter()
        .filter_map(|k| obj.get(*k).and_then(Value::as_array))
        .next()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn json_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

// ---------------------------------------------------------------------------
// Response parsers (ported from tregBlitzProvider.ts)
// ---------------------------------------------------------------------------

/// Parse a `treg.companies.enrich` body into a [`CompanyProfile`].
/// `data` may be the raw body or already-unwrapped; `output ?? data` is
/// applied here. Returns `None` on a miss (`output.name` absent) — exactly
/// like the TS provider.
fn parse_company_profile(
    data: Option<&Value>,
    fallback_name: &str,
    input_domain: Option<&str>,
) -> Option<CompanyProfile> {
    let data = data?;
    // TS: `data.output ?? data` — a null/absent `output` falls back to `data`.
    let out = match data.get("output") {
        Some(v) if !v.is_null() => v,
        _ => data,
    };
    // TS: `if (!out || !out.name) return miss` — any falsy name misses.
    let name_missing = match out.get("name") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Bool(b)) => !*b,
        Some(Value::Number(n)) => n.as_f64() == Some(0.0),
        _ => false,
    };
    if name_missing {
        return None;
    }

    let technologies: Vec<String> = array_field(out, &["technologies", "tech_stack"])
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();

    let signals: Vec<CompanySignal> = array_field(out, &["signals", "news"])
        .iter()
        .take(5)
        .map(|s| CompanySignal {
            kind: first_str(s, &["type"]).unwrap_or("news").to_string(),
            title: first_str(s, &["title", "headline"])
                .unwrap_or("")
                .to_string(),
            observed_at: first_str(s, &["date", "observed_at", "published_at"]).map(String::from),
        })
        .collect();

    // linkedin_handle is only trusted when it is a bare handle.
    let linkedin_raw = first_str(out, &["linkedin_url", "linkedin"])
        .map(String::from)
        .or_else(|| {
            out.get("linkedin_handle")
                .and_then(Value::as_str)
                .filter(|h| {
                    !h.is_empty()
                        && h.chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                })
                .map(|h| format!("https://www.linkedin.com/company/{h}"))
        });

    let employee_count = ["employee_count", "employees"]
        .iter()
        .filter_map(|k| out.get(*k).and_then(scalar_string))
        .next()
        .or_else(|| first_str(out, &["headcount"]).map(String::from));

    let founded_year = ["founded_year", "founded"]
        .iter()
        .filter_map(|k| out.get(*k))
        .find_map(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)));

    Some(CompanyProfile {
        name: first_str(out, &["name"])
            .map(String::from)
            .unwrap_or_else(|| fallback_name.to_string()),
        domain: first_str(out, &["domain"])
            .map(String::from)
            .or_else(|| input_domain.map(String::from)),
        description: first_str(out, &["description", "overview", "summary"]).map(String::from),
        industry: first_str(out, &["industry", "sector", "category"]).map(String::from),
        employee_count,
        location: first_str(out, &["location", "headquarters", "city"]).map(String::from),
        phone: first_str(out, &["phone", "phone_number"]).map(String::from),
        linkedin_url: linkedin_raw.as_deref().and_then(normalize_linkedin_url),
        founded_year,
        technologies,
        signals,
    })
}

/// Parse an employee-finder body (`data.data || data.results ||
/// data.employees`) into up to 10 [`DecisionMaker`]s.
fn parse_decision_makers(
    data: &Value,
    domain: &str,
    company_linkedin_url: &str,
) -> Vec<DecisionMaker> {
    let rows = array_field(data, &["data", "results", "employees"]);
    let domain_cmp = domain.trim_start_matches("www.").to_lowercase();
    rows.iter()
        .take(10)
        .map(|p| {
            // full_name || "first last" || name || ""
            let name = first_str(p, &["full_name"])
                .map(String::from)
                .or_else(|| {
                    let f = p.get("first_name").and_then(non_empty_str);
                    let l = p.get("last_name").and_then(non_empty_str);
                    match (f, l) {
                        (None, None) => None,
                        (a, b) => Some([a, b].into_iter().flatten().collect::<Vec<_>>().join(" ")),
                    }
                })
                .or_else(|| first_str(p, &["name"]).map(String::from))
                .unwrap_or_default();
            let (first_name, last_name) = split_name(&name);

            // Prefer the experience at the target company; fall back to the
            // first experience, then the headline's first segment.
            let exps = array_field(p, &["experiences"]);
            let own_exp = exps
                .iter()
                .find(|e| {
                    let dom_match = e
                        .get("company_domain")
                        .and_then(non_empty_str)
                        .map(|d| !domain_cmp.is_empty() && d.to_lowercase().contains(&domain_cmp))
                        .unwrap_or(false);
                    let li_match = e
                        .get("company_linkedin_url")
                        .and_then(non_empty_str)
                        .map(|u| u == company_linkedin_url)
                        .unwrap_or(false);
                    dom_match || li_match
                })
                .or_else(|| exps.first());
            let headline_title = p.get("headline").and_then(non_empty_str).and_then(|h| {
                h.split('|')
                    .next()
                    .and_then(|seg| seg.split('@').next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            });
            let title = first_str(p, &["title", "job_title", "position"])
                .map(String::from)
                .or_else(|| own_exp.and_then(|e| first_str(e, &["job_title"]).map(String::from)))
                .or(headline_title)
                .or_else(|| first_str(p, &["role"]).map(String::from));

            let has_email = json_truthy(p.get("email"));
            let has_linkedin =
                json_truthy(p.get("linkedin_url")) || json_truthy(p.get("profile_url"));
            let has_title = title.is_some();
            let confidence = if has_email && has_linkedin && has_title {
                ContactConfidence::High
            } else if has_email || has_linkedin {
                ContactConfidence::Medium
            } else {
                ContactConfidence::Low
            };

            let email = p.get("email").and_then(non_empty_str).map(String::from);
            DecisionMaker {
                name,
                first_name,
                last_name,
                title: title.clone(),
                linkedin_url: ["linkedin_url", "profile_url"]
                    .iter()
                    .filter_map(|k| first_str(p, &[*k]))
                    .find_map(normalize_linkedin_url),
                email_status: if email.is_some() {
                    EmailStatus::Unverified
                } else {
                    EmailStatus::Unknown
                },
                email,
                phone: first_str(p, &["phone", "phone_number"]).map(String::from),
                source: ENDPOINT_EMPLOYEE_FINDER.to_string(),
                confidence,
                decision_maker_score: dm_score(title.as_deref()),
                country_code: p
                    .get("location")
                    .and_then(|l| l.get("country_code"))
                    .and_then(non_empty_str)
                    .map(|c| c.to_uppercase()),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Pipeline
// ---------------------------------------------------------------------------

impl TregClient {
    /// Run the enrichment pipeline for one company.
    ///
    /// `on_progress` receives [`EnrichStage`] events synchronously (same
    /// cadence as the TS `onProgress` callback). Cache hits emit a single
    /// `done` event and perform zero provider calls.
    ///
    /// Errors: [`TregError::ProviderUnavailable`] when no token is configured,
    /// [`TregError::ProviderBalanceLow`] for `require_provider` jobs under the
    /// balance floor. Individual stage failures degrade gracefully into
    /// `partial`/`failed` outcomes (they never abort the pipeline), matching
    /// the TS orchestrator.
    pub async fn enrich_company(
        &self,
        req: EnrichRequest,
        on_progress: &(dyn Fn(EnrichStage) + Send + Sync),
    ) -> Result<EnrichOutcome, TregError> {
        let emit = |stage: &'static str, message: &'static str, done: bool| {
            on_progress(EnrichStage {
                stage,
                message,
                done,
            });
        };
        let job_id = req
            .job_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut stages_completed: Vec<String> = Vec::new();
        let mut total_cost_micro: i64 = 0;
        // Effective per-job ceiling: the configured job ceiling, optionally
        // tightened by a caller-supplied per-item budget (batch tool).
        let job_ceiling = self.settings().job_ceiling_usd;
        let ceiling = match req.max_cost_usd.filter(|v| v.is_finite() && *v > 0.0) {
            Some(budget) => job_ceiling.min(budget),
            None => job_ceiling,
        };
        let remaining = |spent_micro: i64| ceiling - spent_micro as f64 / 1_000_000.0;

        // 1. Domain — hint only; no web fallback. The slug is a cache/scope
        //    key and is never sent upstream as `domain`.
        emit("domain", "Finding company information", false);
        let resolved_domain = req.domain.as_deref().and_then(normalize_domain);
        let domain = resolved_domain
            .clone()
            .unwrap_or_else(|| domain_key(&req.company_name));
        stages_completed.push("domain".to_string());

        // 2. Cache — complete and partial results within 48h are reused.
        //    The key carries BOTH the domain/slug AND the normalized
        //    company name so two companies sharing a domain (or colliding
        //    slugs) can never read each other's cached outcome.
        let name_slug = domain_key(&req.company_name);
        let cache_key = enrich_cache_key(&format!("{domain}:{name_slug}"));
        if let Ok(Some(entry)) = self.memory().kv_get_typed::<CacheEntry>(&cache_key) {
            let fresh = Utc::now().timestamp() - entry.created_at <= ENRICH_CACHE_TTL_SECS;
            // Belt-and-braces: the stored company name must match the
            // request's normalized name, else treat as a miss.
            let name_matches = domain_key(&entry.outcome.input.company_name) == name_slug;
            if fresh
                && name_matches
                && matches!(
                    entry.outcome.status,
                    EnrichStatus::Complete | EnrichStatus::Partial
                )
            {
                emit("done", "Loaded saved results", true);
                let mut outcome = entry.outcome;
                outcome.cache_hit = true;
                return Ok(outcome);
            }
        }

        // Provider must be configured for any live run.
        if !self.is_configured() {
            return Err(TregError::ProviderUnavailable);
        }
        // Paid mode: refuse to run below the readable balance floor. An
        // unreadable balance (no org_id / API error) never blocks — empty
        // balance still fails later via provider 402s. The outcome records
        // whether a balance was actually read so callers can see it.
        let mut balance_checked = false;
        let mut balance_usd = None;
        if req.require_provider {
            if let Some(balance) = self.balance_usd().await {
                balance_checked = true;
                balance_usd = Some(balance);
                if balance < self.settings().min_balance_usd {
                    return Err(TregError::ProviderBalanceLow {
                        balance_usd: balance,
                        min_balance_usd: self.settings().min_balance_usd,
                    });
                }
            }
        }

        let mut company_profile: Option<CompanyProfile> = None;
        let mut decision_makers: Vec<DecisionMaker> = Vec::new();

        // 3. Company profile.
        emit("company", "Finding company information", false);
        if remaining(total_cost_micro) > 0.0 {
            // Idempotency scope: real domain when resolved, else company name.
            let scope = resolved_domain
                .clone()
                .unwrap_or_else(|| req.company_name.clone());
            let mut body = json!({ "name": req.company_name });
            if let Some(d) = &resolved_domain {
                body["domain"] = json!(d);
            }
            let res = self
                .call(
                    ENDPOINT_COMPANY_ENRICH,
                    TregCallOpts {
                        feature: "company_profile".to_string(),
                        workspace: Some(job_id.clone()),
                        idempotency_key: enrich_idempotency_key(self.customer(), &scope, "company"),
                        max_cost_usd: Some(remaining(total_cost_micro)),
                        body: Some(body),
                        ..Default::default()
                    },
                )
                .await;
            total_cost_micro += res.cost_micro;
            if res.ok {
                company_profile = parse_company_profile(
                    res.data.as_ref(),
                    &req.company_name,
                    resolved_domain.as_deref(),
                );
            }
            if company_profile.is_some() {
                stages_completed.push("company".to_string());
            }
        }
        emit("company", "Finding company information", true);

        // 4. Decision-makers — only with a company linkedin_url.
        if let Some(profile) = &company_profile {
            if let Some(linkedin) = profile.linkedin_url.clone() {
                emit("people", "Identifying decision-makers", false);
                if remaining(total_cost_micro) > 0.0 {
                    let res = self
                        .call(
                            ENDPOINT_EMPLOYEE_FINDER,
                            TregCallOpts {
                                feature: "decision_makers".to_string(),
                                workspace: Some(job_id.clone()),
                                idempotency_key: enrich_idempotency_key(
                                    self.customer(),
                                    &domain,
                                    "people",
                                ),
                                max_cost_usd: Some(remaining(total_cost_micro)),
                                body: Some(json!({
                                    "company_linkedin_url": linkedin,
                                    "max_results": 10,
                                    "job_function": JOB_FUNCTIONS,
                                })),
                                ..Default::default()
                            },
                        )
                        .await;
                    total_cost_micro += res.cost_micro;
                    if res.ok {
                        if let Some(data) = res.data.as_ref() {
                            decision_makers = parse_decision_makers(data, &domain, &linkedin);
                        }
                    }
                    if !decision_makers.is_empty() {
                        stages_completed.push("people".to_string());
                    }
                }
                emit("people", "Identifying decision-makers", true);
            } else {
                // No linkedin_url → employee-finder cannot run.
                emit("people", "Identifying decision-makers", true);
            }
        }

        // Dedup BEFORE paid email stages — don't pay for duplicate people.
        decision_makers = dedup_decision_makers(decision_makers);

        // 5. Find missing emails — people with linkedin_url and no email,
        //    up to 5, each with its own remaining-budget check.
        if remaining(total_cost_micro) > 0.0 {
            emit("email_find", "Finding business contacts", false);
            let mut stage_cost_micro = 0i64;
            let need: Vec<usize> = decision_makers
                .iter()
                .enumerate()
                .filter(|(_, p)| p.linkedin_url.is_some() && p.email.is_none())
                .take(5)
                .map(|(i, _)| i)
                .collect();
            for idx in need {
                // Single accumulator: `total_cost_micro` already includes
                // every stage's spend — remaining budget is ceiling minus
                // that, never minus a second copy of the stage cost.
                let rem = remaining(total_cost_micro);
                if rem <= 0.0 {
                    break;
                }
                let person_li = match decision_makers[idx].linkedin_url.clone() {
                    Some(l) => l,
                    None => continue,
                };
                let mut body = json!({
                    "linkedin_url": person_li,
                    "full_name": decision_makers[idx].name,
                });
                // Real domain only — never the slug (see module docs).
                if let Some(d) = &resolved_domain {
                    body["domain"] = json!(d);
                }
                if let Some(f) = &decision_makers[idx].first_name {
                    body["first_name"] = json!(f);
                }
                if let Some(l) = &decision_makers[idx].last_name {
                    body["last_name"] = json!(l);
                }
                let res = self
                    .call(
                        ENDPOINT_EMAIL_FIND,
                        TregCallOpts {
                            feature: "email_find".to_string(),
                            workspace: Some(job_id.clone()),
                            idempotency_key: enrich_idempotency_key(
                                self.customer(),
                                &person_li,
                                "email_find",
                            ),
                            max_cost_usd: Some(rem),
                            body: Some(body),
                            ..Default::default()
                        },
                    )
                    .await;
                stage_cost_micro += res.cost_micro;
                total_cost_micro += res.cost_micro;
                if res.ok {
                    if let Some(data) = res.data.as_ref() {
                        // {output: {email}} or flat {email}.
                        let email = data
                            .get("output")
                            .and_then(|o| o.get("email"))
                            .and_then(non_empty_str)
                            .or_else(|| data.get("email").and_then(non_empty_str))
                            .map(String::from);
                        if let Some(email) = email {
                            if let Some(p) = decision_makers
                                .iter_mut()
                                .find(|p| p.linkedin_url.as_deref() == Some(person_li.as_str()))
                            {
                                p.email = Some(email);
                                p.email_status = EmailStatus::Unverified;
                            }
                        }
                    }
                }
            }
            if stage_cost_micro > 0 {
                stages_completed.push("email_find".to_string());
            }
            emit("email_find", "Finding business contacts", true);
        }

        // 6. Verify unverified emails.
        if remaining(total_cost_micro) > 0.0 {
            emit("email_verify", "Checking email quality", false);
            let mut stage_cost_micro = 0i64;
            let to_verify: Vec<String> = decision_makers
                .iter()
                .filter(|p| p.email.is_some() && p.email_status == EmailStatus::Unverified)
                .filter_map(|p| p.email.clone())
                .collect();
            for email in to_verify {
                let rem = remaining(total_cost_micro);
                if rem <= 0.0 {
                    break;
                }
                let res = self
                    .call(
                        ENDPOINT_EMAIL_VERIFY,
                        TregCallOpts {
                            feature: "email_verify".to_string(),
                            workspace: Some(job_id.clone()),
                            idempotency_key: enrich_idempotency_key(
                                self.customer(),
                                &email,
                                "email_verify",
                            ),
                            max_cost_usd: Some(rem),
                            body: Some(json!({ "email": email })),
                            ..Default::default()
                        },
                    )
                    .await;
                stage_cost_micro += res.cost_micro;
                total_cost_micro += res.cost_micro;
                if res.ok {
                    if let Some(data) = res.data.as_ref() {
                        let status = map_email_verify_status(data);
                        if let Some(p) = decision_makers
                            .iter_mut()
                            .find(|p| p.email.as_deref() == Some(email.as_str()))
                        {
                            p.email_status = status;
                        }
                    }
                }
            }
            if stage_cost_micro > 0 {
                stages_completed.push("email_verify".to_string());
            }
            emit("email_verify", "Checking email quality", true);
        }

        // 7. Final dedup.
        decision_makers = dedup_decision_makers(decision_makers);

        // 8. Status + cache.
        emit("save", "Preparing results", false);
        let status = if company_profile.is_some() && !decision_makers.is_empty() {
            EnrichStatus::Complete
        } else if company_profile.is_some() || !decision_makers.is_empty() {
            EnrichStatus::Partial
        } else {
            EnrichStatus::Failed
        };
        let outcome = EnrichOutcome {
            job_id,
            input: EnrichInput {
                company_name: req.company_name.clone(),
                domain: domain.clone(),
            },
            company_profile,
            decision_makers,
            enriched_at: Utc::now().to_rfc3339(),
            total_cost_micro,
            status,
            stages_completed,
            cache_hit: false,
            balance_checked,
            balance_usd,
        };
        // 'partial' is cached too — re-running would re-spend for data the
        // providers are unlikely to return differently within the TTL.
        // 'failed' is never cached.
        if status != EnrichStatus::Failed {
            let entry = CacheEntry {
                created_at: Utc::now().timestamp(),
                outcome: outcome.clone(),
            };
            let _ = self.memory().kv_set_typed(&cache_key, &entry);
        }
        emit("save", "Preparing results", true);
        Ok(outcome)
    }
}

// ---------------------------------------------------------------------------
// Tests — pure helpers + a full pipeline run against a local axum mock.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::TregSettings;
    use axum::{
        body::Bytes,
        extract::{Query, State},
        http::{HeaderMap, Uri},
        response::IntoResponse,
        routing::any,
        Json, Router,
    };
    use rawmate_memory::Memory;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    // ---- pure helper tests ----

    #[test]
    fn normalize_domain_cases() {
        assert_eq!(
            normalize_domain("https://www.Example.com/path?q=1").as_deref(),
            Some("example.com")
        );
        assert_eq!(normalize_domain("example.com"), Some("example.com".into()));
        assert_eq!(normalize_domain("localhost"), None);
        assert_eq!(normalize_domain("ab"), None);
        assert_eq!(normalize_domain("  "), None);
    }

    #[test]
    fn domain_key_slug() {
        assert_eq!(domain_key("Acme Widgets, Inc."), "acme-widgets-inc");
        assert_eq!(domain_key("  Foo--Bar  "), "foo-bar");
    }

    #[test]
    fn linkedin_url_normalization() {
        assert_eq!(
            normalize_linkedin_url("linkedin.com/company/acme").as_deref(),
            Some("https://linkedin.com/company/acme")
        );
        assert_eq!(
            normalize_linkedin_url("www.linkedin.com/in/jane").as_deref(),
            Some("https://www.linkedin.com/in/jane")
        );
        assert_eq!(
            normalize_linkedin_url("HTTPS://linkedin.com/x").as_deref(),
            Some("HTTPS://linkedin.com/x")
        );
        assert_eq!(normalize_linkedin_url("not a url"), None);
        assert_eq!(normalize_linkedin_url(""), None);
    }

    #[test]
    fn split_name_cases() {
        assert_eq!(
            split_name("Jane Doe Smith"),
            (Some("Jane".into()), Some("Doe Smith".into()))
        );
        assert_eq!(split_name("Madonna"), (Some("Madonna".into()), None));
        assert_eq!(split_name("  "), (None, None));
    }

    #[test]
    fn dm_score_bands() {
        assert_eq!(dm_score(Some("CEO")), 95);
        assert_eq!(dm_score(Some("Co-Founder & Owner")), 95);
        assert_eq!(dm_score(Some("Head of Procurement")), 90);
        assert_eq!(dm_score(Some("Supply Chain Manager")), 90);
        assert_eq!(dm_score(Some("VP Sales")), 80);
        assert_eq!(dm_score(Some("Director of Ops")), 80);
        assert_eq!(dm_score(Some("Engineering Manager")), 65);
        assert_eq!(dm_score(Some("Intern")), 40);
        assert_eq!(dm_score(None), 40);
        // word boundaries: "ceo" inside "oceanview"? boundary check
        assert_eq!(dm_score(Some("Oceanview Analyst")), 40);
    }

    #[test]
    fn verify_status_mapping() {
        assert_eq!(
            map_email_verify_status(&json!({"output": {"status": "valid"}})),
            EmailStatus::Verified
        );
        assert_eq!(
            map_email_verify_status(&json!({"status": "catch_all"})),
            EmailStatus::Risky
        );
        assert_eq!(
            map_email_verify_status(&json!({"verdict": "undeliverable"})),
            EmailStatus::Invalid
        );
        assert_eq!(
            map_email_verify_status(&json!({"status": "weird"})),
            EmailStatus::Unverified
        );
    }

    #[test]
    fn dedup_prefers_highest_score_and_us_first() {
        let mk = |name: &str, score: i64, cc: Option<&str>| DecisionMaker {
            name: name.into(),
            first_name: None,
            last_name: None,
            title: None,
            linkedin_url: None,
            email: Some(format!("{name}@x.com").to_lowercase()),
            email_status: EmailStatus::Unverified,
            phone: None,
            source: "t".into(),
            confidence: ContactConfidence::Low,
            decision_maker_score: score,
            country_code: cc.map(String::from),
        };
        let out = dedup_decision_makers(vec![
            mk("a", 50, Some("US")),
            mk("b", 90, Some("DE")),
            mk("c", 95, Some("US")),
        ]);
        // All unique emails → all kept; US first, then score desc.
        assert_eq!(out[0].name, "c");
        assert_eq!(out[1].name, "a");
        assert_eq!(out[2].name, "b");

        // Same email, lower score → keep the 80.
        let mut dup = mk("low", 10, None);
        dup.email = Some("high@x.com".into());
        let out2 = dedup_decision_makers(vec![mk("high", 80, None), dup]);
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].decision_maker_score, 80);
    }

    // ---- pipeline test against axum mock ----

    /// (method, path, parsed_body) per recorded request.
    type RecordedCall = (String, String, Option<Value>);

    #[derive(Clone, Default)]
    struct Mock {
        routes: Arc<Mutex<HashMap<String, Value>>>,
        requests: Arc<Mutex<Vec<RecordedCall>>>,
    }

    async fn handler(
        method: axum::http::Method,
        State(state): State<Mock>,
        uri: Uri,
        Query(_q): Query<HashMap<String, String>>,
        _headers: HeaderMap,
        body: Bytes,
    ) -> impl IntoResponse {
        let parsed = if body.is_empty() {
            None
        } else {
            serde_json::from_slice::<Value>(&body).ok()
        };
        state.requests.lock().unwrap().push((
            method.to_string(),
            uri.path().to_string(),
            parsed.clone(),
        ));
        let raw = uri.path().trim_start_matches('/');
        let key = raw.strip_prefix("call/").unwrap_or(raw).to_string();
        let routes = state.routes.lock().unwrap();
        match routes.get(&key) {
            Some(body) => {
                // email.find returns a per-person email so dedup/verify
                // assertions stay meaningful.
                let body = if key == ENDPOINT_EMAIL_FIND {
                    let li = parsed
                        .as_ref()
                        .and_then(|b| b.get("linkedin_url"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if li.contains("/john") {
                        json!({"output": {"email": "john@acme.com"}})
                    } else {
                        json!({"output": {"email": "jane@acme.com"}})
                    }
                } else {
                    body.clone()
                };
                let mut resp = Json(body).into_response();
                resp.headers_mut()
                    .insert("x-treg-cost-micro", "100".parse().unwrap());
                resp.headers_mut()
                    .insert("x-treg-call-id", "call-x".parse().unwrap());
                resp
            }
            None => (
                axum::http::StatusCode::NOT_FOUND,
                Json(json!({"error": "no_route"})),
            )
                .into_response(),
        }
    }

    async fn mock_server() -> (String, Mock) {
        let state = Mock::default();
        let app = Router::new()
            .route("/call/{*path}", any(handler))
            .route("/orgs/{org}/balance", any(handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state)
    }

    fn test_client(base: &str) -> (TregClient, Arc<Memory>) {
        std::env::set_var("RAWMATE_TREG_ENRICH_TEST_TOKEN", "tok");
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(
            TregSettings {
                base_url: base.to_string(),
                token_env: "RAWMATE_TREG_ENRICH_TEST_TOKEN".into(),
                job_ceiling_usd: 0.5,
                daily_cap_usd: 100.0,
                timeout_secs: 5,
                ..Default::default()
            },
            mem.clone(),
            "enrich-test",
        );
        (client, mem)
    }

    #[tokio::test]
    async fn full_pipeline_and_cache_hit() {
        let (base, mock) = mock_server().await;
        mock.routes.lock().unwrap().extend([
            (
                "treg.companies.enrich".to_string(),
                json!({"output": {
                    "name": "Acme Corp",
                    "domain": "acme.com",
                    "description": "Widgets",
                    "linkedin_url": "linkedin.com/company/acme",
                    "employee_count": 250
                }}),
            ),
            (
                "blitzapi.people.employee-finder".to_string(),
                json!({"data": [
                    {"full_name": "Jane Doe", "title": "Head of Procurement",
                     "linkedin_url": "https://linkedin.com/in/jane",
                     "location": {"country_code": "us"}},
                    {"full_name": "John Smith", "title": "Sales Manager",
                     "linkedin_url": "https://linkedin.com/in/john",
                     "location": {"country_code": "de"}}
                ]}),
            ),
            (
                "treg.people.email.find".to_string(),
                json!({"output": {"email": "jane@acme.com"}}),
            ),
            (
                "treg.people.email.verify".to_string(),
                json!({"output": {"status": "valid"}}),
            ),
        ]);
        let (client, _mem) = test_client(&base);
        let stages = Mutex::new(Vec::new());
        let cb = |s: EnrichStage| stages.lock().unwrap().push((s.stage, s.done));

        let out = client
            .enrich_company(
                EnrichRequest {
                    company_name: "Acme Corp".into(),
                    domain: Some("https://www.acme.com/about".into()),
                    job_id: None,
                    require_provider: false,
                    max_cost_usd: None,
                },
                &cb,
            )
            .await
            .unwrap();

        assert_eq!(out.status, EnrichStatus::Complete);
        assert!(!out.cache_hit);
        assert_eq!(out.input.domain, "acme.com");
        let profile = out.company_profile.as_ref().unwrap();
        assert_eq!(
            profile.linkedin_url.as_deref(),
            Some("https://linkedin.com/company/acme")
        );
        // US-first sort: jane (US) before john (DE).
        assert_eq!(out.decision_makers.len(), 2);
        assert_eq!(out.decision_makers[0].name, "Jane Doe");
        assert_eq!(
            out.decision_makers[0].email.as_deref(),
            Some("jane@acme.com")
        );
        assert_eq!(out.decision_makers[0].email_status, EmailStatus::Verified);
        assert_eq!(out.decision_makers[0].decision_maker_score, 90);
        assert!(out.stages_completed.contains(&"company".to_string()));
        assert!(out.stages_completed.contains(&"people".to_string()));
        assert!(out.stages_completed.contains(&"email_find".to_string()));
        assert!(out.stages_completed.contains(&"email_verify".to_string()));
        assert!(out.total_cost_micro > 0);

        // 4 provider calls: company, people, email_find (jane only — john has
        // no email but does have linkedin → also needs find; verify only
        // unverified emails → jane found+unverified→verify; john stays
        // unknown-status/no-email).
        {
            let reqs = mock.requests.lock().unwrap();
            let paths: Vec<&str> = reqs.iter().map(|(_, p, _)| p.as_str()).collect();
            assert!(paths.iter().any(|p| p.contains("treg.companies.enrich")));
            assert!(paths.iter().any(|p| p.contains("employee-finder")));
            assert!(paths.iter().any(|p| p.contains("email.find")));
            assert!(paths.iter().any(|p| p.contains("email.verify")));
        }

        // Second run → cache hit, zero new HTTP calls.
        let before = mock.requests.lock().unwrap().len();
        let out2 = client
            .enrich_company(
                EnrichRequest {
                    company_name: "Acme Corp".into(),
                    domain: Some("acme.com".into()),
                    job_id: None,
                    require_provider: false,
                    max_cost_usd: None,
                },
                &cb,
            )
            .await
            .unwrap();
        assert!(out2.cache_hit);
        assert_eq!(mock.requests.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn no_domain_uses_slug_and_never_sends_it() {
        let (base, mock) = mock_server().await;
        mock.routes.lock().unwrap().extend([(
            "treg.companies.enrich".to_string(),
            json!({"output": {"name": "NoDomain Inc"}}), // no linkedin → no people stage
        )]);
        let (client, mem) = test_client(&base);
        let out = client
            .enrich_company(
                EnrichRequest {
                    company_name: "NoDomain Inc".into(),
                    domain: None,
                    job_id: None,
                    require_provider: false,
                    max_cost_usd: None,
                },
                &|_| {},
            )
            .await
            .unwrap();
        assert_eq!(out.input.domain, "nodomain-inc");
        assert_eq!(out.status, EnrichStatus::Partial);
        // The company-enrich body must contain name but NO domain slug.
        let reqs = mock.requests.lock().unwrap();
        let company_call = reqs
            .iter()
            .find(|(_, p, _)| p.contains("treg.companies.enrich"))
            .unwrap();
        let body = company_call.2.as_ref().unwrap();
        assert!(
            body.get("domain").is_none(),
            "slug must not be sent: {body}"
        );
        assert_eq!(body["name"], "NoDomain Inc");
        drop(reqs);
        // Cached under the slug+name key (`{domain_or_slug}:{name_slug}`).
        let expected_key =
            enrich_cache_key(&format!("nodomain-inc:{}", domain_key("NoDomain Inc")));
        assert!(mem
            .kv_get_typed::<CacheEntry>(&expected_key)
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn cache_key_includes_company_name() {
        // Two different companies sharing one domain must NOT share a
        // cache entry — the second run has to hit the provider again.
        let (base, mock) = mock_server().await;
        mock.routes.lock().unwrap().insert(
            "treg.companies.enrich".to_string(),
            json!({"output": {"name": "Shared Domain Co"}}),
        );
        let (client, _mem) = test_client(&base);
        let req = |name: &str| EnrichRequest {
            company_name: name.into(),
            domain: Some("shared.com".into()),
            job_id: None,
            require_provider: false,
            max_cost_usd: None,
        };
        let first = client
            .enrich_company(req("Alpha Inc"), &|_| {})
            .await
            .unwrap();
        assert!(!first.cache_hit);
        let calls_after_first = mock.requests.lock().unwrap().len();
        // Same domain, different name → cache miss, new provider calls.
        let second = client
            .enrich_company(req("Beta LLC"), &|_| {})
            .await
            .unwrap();
        assert!(!second.cache_hit);
        assert!(mock.requests.lock().unwrap().len() > calls_after_first);
        // Same name again → cache hit.
        let third = client
            .enrich_company(req("Beta LLC"), &|_| {})
            .await
            .unwrap();
        assert!(third.cache_hit);
    }

    #[tokio::test]
    async fn cached_entry_with_wrong_name_is_a_miss() {
        let (base, mock) = mock_server().await;
        mock.routes.lock().unwrap().insert(
            "treg.companies.enrich".to_string(),
            json!({"output": {"name": "Real Co"}}),
        );
        let (client, mem) = test_client(&base);
        // Plant a fresh cache entry under the right key but for a DIFFERENT
        // company name — the stored-name check must reject it.
        let key = enrich_cache_key(&format!("real.com:{}", domain_key("Real Co")));
        let planted = EnrichOutcome {
            job_id: "planted".into(),
            input: EnrichInput {
                company_name: "Impostor Inc".into(),
                domain: "real.com".into(),
            },
            company_profile: None,
            decision_makers: Vec::new(),
            enriched_at: Utc::now().to_rfc3339(),
            total_cost_micro: 0,
            status: EnrichStatus::Complete,
            stages_completed: vec![],
            cache_hit: false,
            balance_checked: false,
            balance_usd: None,
        };
        mem.kv_set_typed(
            &key,
            &CacheEntry {
                created_at: Utc::now().timestamp(),
                outcome: planted,
            },
        )
        .unwrap();
        let out = client
            .enrich_company(
                EnrichRequest {
                    company_name: "Real Co".into(),
                    domain: Some("real.com".into()),
                    job_id: None,
                    require_provider: false,
                    max_cost_usd: None,
                },
                &|_| {},
            )
            .await
            .unwrap();
        assert!(!out.cache_hit);
        assert!(!mock.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn dedup_empty_email_falls_through_to_name_key() {
        let mk = |name: &str, email: &str| DecisionMaker {
            name: name.into(),
            first_name: None,
            last_name: None,
            title: None,
            linkedin_url: None,
            email: Some(email.into()),
            email_status: EmailStatus::Unverified,
            phone: None,
            source: "t".into(),
            confidence: ContactConfidence::Low,
            decision_maker_score: 50,
            country_code: None,
        };
        // Two DIFFERENT people with empty/whitespace emails must not
        // collapse onto a shared "" dedup key.
        let out = dedup_decision_makers(vec![
            mk("Alice", ""),
            mk("Bob", "   "),
            mk("Carol", "carol@x.com"),
        ]);
        assert_eq!(out.len(), 3);
    }

    #[tokio::test]
    async fn job_ceiling_uses_single_cost_accumulator() {
        // Ceiling 350 micro-USD; every mock call costs 100. Correct
        // accounting allows exactly two email_find calls after company
        // (100) + people (100); the old double-counted stage accumulator
        // would have stopped after one.
        let (base, mock) = mock_server().await;
        mock.routes.lock().unwrap().extend([
            (
                "treg.companies.enrich".to_string(),
                json!({"output": {
                    "name": "Acme Corp",
                    "linkedin_url": "linkedin.com/company/acme"
                }}),
            ),
            (
                "blitzapi.people.employee-finder".to_string(),
                json!({"data": [
                    {"full_name": "Jane Doe", "title": "Head of Procurement",
                     "linkedin_url": "https://linkedin.com/in/jane"},
                    {"full_name": "John Smith", "title": "Sales Manager",
                     "linkedin_url": "https://linkedin.com/in/john"}
                ]}),
            ),
        ]);
        std::env::set_var("RAWMATE_TREG_ENRICH_TEST_TOKEN", "tok");
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(
            TregSettings {
                base_url: base,
                token_env: "RAWMATE_TREG_ENRICH_TEST_TOKEN".into(),
                job_ceiling_usd: 0.00035, // 350 micro
                daily_cap_usd: 100.0,
                timeout_secs: 5,
                ..Default::default()
            },
            mem,
            "enrich-test",
        );
        client
            .enrich_company(
                EnrichRequest {
                    company_name: "Acme Corp".into(),
                    domain: Some("acme.com".into()),
                    job_id: None,
                    require_provider: false,
                    max_cost_usd: None,
                },
                &|_| {},
            )
            .await
            .unwrap();
        let finds = mock
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p, _)| p.contains("email.find"))
            .count();
        assert_eq!(finds, 2, "both affordable email_find calls must run");
    }

    #[tokio::test]
    async fn request_max_cost_usd_tightens_job_ceiling() {
        // A 50-micro per-item budget: the company call (100 micro charged
        // by the mock regardless) exhausts it, so no later stage runs.
        let (base, mock) = mock_server().await;
        mock.routes.lock().unwrap().insert(
            "treg.companies.enrich".to_string(),
            json!({"output": {"name": "Tiny Budget Co",
                              "linkedin_url": "linkedin.com/company/tiny"}}),
        );
        let (client, _mem) = test_client(&base);
        client
            .enrich_company(
                EnrichRequest {
                    company_name: "Tiny Budget Co".into(),
                    domain: Some("tiny.com".into()),
                    job_id: None,
                    require_provider: false,
                    max_cost_usd: Some(0.00005), // 50 micro < one call's cost
                },
                &|_| {},
            )
            .await
            .unwrap();
        let paths: Vec<String> = mock
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p, _)| p.clone())
            .collect();
        assert!(paths.iter().any(|p| p.contains("treg.companies.enrich")));
        assert!(
            !paths.iter().any(|p| p.contains("employee-finder")),
            "people stage must be skipped once the item budget is spent: {paths:?}"
        );
    }

    #[tokio::test]
    async fn require_provider_records_balance_fields() {
        let (base, mock) = mock_server().await;
        mock.routes.lock().unwrap().insert(
            "orgs/org-y/balance".to_string(),
            json!({"balance_micro": 5_000_000}), // $5.00
        );
        mock.routes.lock().unwrap().insert(
            "treg.companies.enrich".to_string(),
            json!({"output": {"name": "Funded Co"}}),
        );
        std::env::set_var("RAWMATE_TREG_ENRICH_TEST_TOKEN", "tok");
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(
            TregSettings {
                base_url: base,
                token_env: "RAWMATE_TREG_ENRICH_TEST_TOKEN".into(),
                org_id: Some("org-y".into()),
                min_balance_usd: 1.0,
                daily_cap_usd: 100.0,
                timeout_secs: 5,
                ..Default::default()
            },
            mem,
            "c",
        );
        let out = client
            .enrich_company(
                EnrichRequest {
                    company_name: "Funded Co".into(),
                    domain: None,
                    job_id: None,
                    require_provider: true,
                    max_cost_usd: None,
                },
                &|_| {},
            )
            .await
            .unwrap();
        assert!(out.balance_checked);
        assert_eq!(out.balance_usd, Some(5.0));
    }

    #[tokio::test]
    async fn require_provider_low_balance_refuses() {
        let (base, mock) = mock_server().await;
        mock.routes.lock().unwrap().insert(
            "orgs/org-x/balance".to_string(),
            json!({"balance_micro": 100_000}), // $0.10 < $1.00 default min
        );
        std::env::set_var("RAWMATE_TREG_ENRICH_TEST_TOKEN", "tok");
        let mem = Arc::new(Memory::in_memory().unwrap());
        let client = TregClient::new(
            TregSettings {
                base_url: base,
                token_env: "RAWMATE_TREG_ENRICH_TEST_TOKEN".into(),
                org_id: Some("org-x".into()),
                min_balance_usd: 1.0,
                timeout_secs: 5,
                ..Default::default()
            },
            mem,
            "c",
        );
        let err = client
            .enrich_company(
                EnrichRequest {
                    company_name: "X".into(),
                    domain: None,
                    job_id: None,
                    require_provider: true,
                    max_cost_usd: None,
                },
                &|_| {},
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TregError::ProviderBalanceLow { .. }));
        // No /call/ traffic happened.
        assert!(mock
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(_, p, _)| !p.contains("/call/")));
    }
}
