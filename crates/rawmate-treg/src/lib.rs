//! `rawmate-treg` — treg data-provider client and company-enrichment pipeline.
//!
//! This crate is a Rust port of the TypeScript `lib/treg/*` modules from the
//! procurement-cursor repo. It gives RawMate agents access to treg's paid
//! data endpoints (company enrichment, people search, email find/verify,
//! catalog, balance) with:
//!
//! * **One call wrapper** — [`TregClient::call`] sets `X-Treg-Token`,
//!   sanitised `X-Treg-Meta` tags, `Idempotency-Key`, and optional
//!   `X-Treg-Route-Max-Cost`, and normalises the `X-Treg-*` response headers
//!   (cost, call id, replay, treg-error flag) into [`TregCallResult`].
//! * **Local spend governance** — a per-customer daily cap (default $2,
//!   ledger-backed in [`rawmate_memory::Memory`]) short-circuits calls before
//!   they reach treg; every call with a call id is recorded best-effort.
//! * **Enrichment pipeline** — [`TregClient::enrich_company`] runs the
//!   company → people → email-find → email-verify stage sequence with a
//!   per-job cost ceiling, 48h KV cache, dedup, and US-first ranking.
//!
//! Secrets live only in env vars *named* by [`TregSettings`] — values are
//! resolved at call time and never logged or serialized (workspace
//! convention). See `crates/rawmate-treg` docs in `AGENTS.md` / `docs/`.

pub mod client;
pub mod enrich;

pub use client::{
    looks_like_email, sanitize_meta_value, CatalogEndpoint, RawmateBalance, TregCallOpts,
    TregCallRecord, TregCallResult, TregClient, TregError, TregSettings, DEFAULT_BASE_URL,
    DEFAULT_DAILY_CAP_USD, DEFAULT_JOB_CEILING_USD, DEFAULT_MIN_BALANCE_USD, DEFAULT_TIMEOUT_SECS,
    DEFAULT_TOKEN_ENV,
};
pub use enrich::{
    dedup_decision_makers, dm_score, domain_key, map_email_verify_status, normalize_domain,
    normalize_linkedin_url, split_name, CompanyProfile, CompanySignal, ContactConfidence,
    DecisionMaker, EmailStatus, EnrichInput, EnrichOutcome, EnrichRequest, EnrichStage,
    EnrichStatus, ENDPOINT_COMPANY_ENRICH, ENDPOINT_EMAIL_FIND, ENDPOINT_EMAIL_VERIFY,
    ENDPOINT_EMPLOYEE_FINDER,
};
pub use rawmate_config::TregMode;
