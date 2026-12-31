//! Reference ingest server for the RawMate network (Phase 2b).
//!
//! Local reference implementation, not a production service. It implements the
//! contract the client needs:
//!
//! - scoped bearer tokens, stored only as SHA-256 hashes
//! - tokens are scoped to one installation and a tenant is assigned on issuance
//! - events are validated and deduped on (installation_id, idempotency_key)
//! - invalid/mis-scoped events are counted as rejected, not silently dropped
//!
//! ## Endpoints
//!
//! | Method | Path | Auth | Purpose |
//! |--------|------|------|---------|
//! | GET | `/healthz` | — | liveness |
//! | POST | `/api/v1/installations/{id}/tokens` | admin bearer | issue scoped `rmt_` token |
//! | GET | `/api/v1/installations` | admin bearer | list installations + token metadata |
//! | POST | `/api/v1/tokens/revoke` | admin bearer | revoke a token by plaintext value |
//! | POST | `/api/v1/installations/revoke` | admin bearer | revoke every token for an installation (and optionally delete it) |
//! | GET | `/api/v1/me` | `rmt_` token | token scopes + installation identity |
//! | POST | `/api/v1/installations/heartbeat` | `rmt_` token | heartbeat stub (202) |
//! | POST | `/api/v1/events` | `rmt_` token, `events:write` | ingest event batch |
//!
//! ## Hardening vs. the original stub
//!
//! - **Persistence seam**: dedupe keys and accepted events go through the
//!   [`Store`] trait ([`MemoryStore`] default, [`SqliteStore`] optional via
//!   `RAWMATE_SERVER_DB` or [`state_with_store`]). Installations, tokens, and
//!   rate-limit buckets remain in-memory — restart loses them; re-issue tokens.
//! - **Installation revocation**: `POST /api/v1/installations/revoke` (admin)
//!   kills every token for an installation and can delete the installation
//!   itself; revoked tokens get 401 immediately.
//! - **Batch cap**: `/api/v1/events` rejects batches over [`MAX_BATCH_SIZE`]
//!   (100, per `docs/EVENT_SPECIFICATION.md` §6) with 413.
//! - **Rate limiting**: per-token token bucket ([`RateLimit`]), 429 on excess.
//! - **Structured logging**: `tracing` events for ingest/issue/heartbeat;
//!   token values and the admin token are never logged.
//!
//! ## Known limitations (reference server, by design)
//!
//! - No TLS, no multi-tenant auth, no durable token/installation registry.
//! - Heartbeat is a stub: it records the last-seen version/timestamp in memory
//!   and returns 202; nothing acts on it yet.
//! - Rate limits are per-process, not shared across replicas.

mod store;

pub use store::{MemoryStore, SqliteStore, Store};

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rawmate_agent_protocol::EventEnvelope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use uuid::Uuid;

/// Maximum events per `POST /api/v1/events` batch (spec §6: ≤100).
pub const MAX_BATCH_SIZE: usize = 100;

/// Request body cap. 100 events × ~64 KB payload ceiling ≈ 6.5 MB of JSON.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Scope required on `POST /api/v1/installations/heartbeat`.
///
/// Tokens with an **empty** scope list are grandfathered in and accepted; any
/// token carrying scopes must include `installations:heartbeat`.
pub const HEARTBEAT_SCOPE: &str = "installations:heartbeat";

/// Per-token request rate limit (token bucket).
#[derive(Debug, Clone, Copy)]
pub struct RateLimit {
    /// Maximum burst size (requests allowed back-to-back).
    pub burst: u32,
    /// Sustained refill rate, requests per second.
    pub refill_per_sec: f64,
}

impl Default for RateLimit {
    fn default() -> Self {
        // ~60 requests/minute sustained, burst of 30.
        Self {
            burst: 30,
            refill_per_sec: 1.0,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    admin_token: String,
    installations: Arc<Mutex<HashMap<String, Installation>>>,
    /// Keyed by SHA-256 hex of the bearer token.
    tokens: Arc<Mutex<HashMap<String, Token>>>,
    store: Arc<dyn Store>,
    rate_limit: RateLimit,
    /// Per-token-hash token buckets for rate limiting.
    buckets: Arc<Mutex<HashMap<String, Bucket>>>,
    /// Last heartbeat per installation (stub — in-memory only).
    heartbeats: Arc<Mutex<HashMap<String, HeartbeatRecord>>>,
}

struct Installation {
    tenant_id: String,
}

#[derive(Clone)]
struct Token {
    installation_id: String,
    scopes: Vec<String>,
    expires_at: Option<i64>,
    issued_at: i64,
}

#[derive(Clone, Serialize)]
struct HeartbeatRecord {
    version: Option<String>,
    ts: Option<i64>,
    received_at: i64,
}

#[derive(Clone, Copy)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

/// The default state: in-memory [`MemoryStore`], or a [`SqliteStore`] when the
/// `RAWMATE_SERVER_DB` env var points at a database file. If the env var is set
/// but the database cannot be opened, the server falls back to memory and logs
/// an error (a reference server must still boot).
pub fn state(admin_token: impl Into<String>) -> AppState {
    let store: Arc<dyn Store> = match std::env::var("RAWMATE_SERVER_DB") {
        Ok(path) if !path.trim().is_empty() => match SqliteStore::open(&path) {
            Ok(sqlite) => {
                tracing::info!(path = %path, "ingest store: sqlite (durable)");
                Arc::new(sqlite)
            }
            Err(err) => {
                tracing::error!(path = %path, error = %err, "sqlite store open failed; using in-memory store");
                Arc::new(MemoryStore::new())
            }
        },
        _ => Arc::new(MemoryStore::new()),
    };
    state_with_store(admin_token, store)
}

/// State with an explicit store (default [`RateLimit`]).
pub fn state_with_store(admin_token: impl Into<String>, store: Arc<dyn Store>) -> AppState {
    state_configured(admin_token, store, RateLimit::default())
}

/// Fully configured state — store + rate limit. Used by tests and embedders.
pub fn state_configured(
    admin_token: impl Into<String>,
    store: Arc<dyn Store>,
    rate_limit: RateLimit,
) -> AppState {
    AppState {
        admin_token: admin_token.into(),
        installations: Arc::new(Mutex::new(HashMap::new())),
        tokens: Arc::new(Mutex::new(HashMap::new())),
        store,
        rate_limit,
        buckets: Arc::new(Mutex::new(HashMap::new())),
        heartbeats: Arc::new(Mutex::new(HashMap::new())),
    }
}

/// Accessor for tests/embedders that need to inspect persisted events.
pub fn store(state: &AppState) -> &Arc<dyn Store> {
    &state.store
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/v1/me", get(me))
        .route("/api/v1/events", post(ingest))
        .route("/api/v1/installations", get(list_installations))
        .route(
            "/api/v1/installations/{installation_id}/tokens",
            post(issue_token),
        )
        .route("/api/v1/installations/heartbeat", post(heartbeat))
        .route("/api/v1/tokens/revoke", post(revoke_token))
        .route("/api/v1/installations/revoke", post(revoke_installation))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

async fn healthz() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status": "ok"}))
}

// ---------------------------------------------------------------------------
// Auth helpers
// ---------------------------------------------------------------------------

/// Authenticated caller: the resolved token plus its SHA-256 hash (used as the
/// rate-limit key — the hash is safe to use as an identifier, the plaintext is
/// never stored or logged).
struct Auth {
    token: Token,
    token_hash: String,
}

/// Bearer `rmt_` token → [`Auth`]. Returns 401 on missing/unknown/expired
/// tokens or tokens whose installation no longer exists.
fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<Auth, Response> {
    let raw = bearer(headers).ok_or_else(unauthorized)?;
    let hash = hash_token(&raw);
    let token = state
        .tokens
        .lock()
        .unwrap()
        .get(&hash)
        .filter(|token| {
            token
                .expires_at
                .map(|exp| exp >= now_unix())
                .unwrap_or(true)
        })
        .cloned()
        .ok_or_else(unauthorized)?;
    if !state
        .installations
        .lock()
        .unwrap()
        .contains_key(&token.installation_id)
    {
        return Err(unauthorized());
    }
    Ok(Auth {
        token,
        token_hash: hash,
    })
}

/// Admin bearer check (the raw admin token, compared in constant time).
fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let admin = bearer(headers).ok_or_else(unauthorized)?;
    if !constant_time_eq(&admin, &state.admin_token) {
        return Err(unauthorized());
    }
    Ok(())
}

/// Per-token-hash token bucket. Returns `false` when the caller is over limit.
fn rate_limit_ok(state: &AppState, key: &str) -> bool {
    let limit = state.rate_limit;
    let mut buckets = state.buckets.lock().unwrap();
    let now = Instant::now();
    let bucket = buckets.entry(key.to_string()).or_insert(Bucket {
        tokens: limit.burst as f64,
        last: now,
    });
    let elapsed = now.duration_since(bucket.last).as_secs_f64();
    bucket.last = now;
    bucket.tokens = (bucket.tokens + elapsed * limit.refill_per_sec).min(limit.burst as f64);
    if bucket.tokens >= 1.0 {
        bucket.tokens -= 1.0;
        true
    } else {
        false
    }
}

fn too_many_requests() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(serde_json::json!({"error": "rate limit exceeded"})),
    )
        .into_response()
}

fn internal_error(err: &anyhow::Error) -> Response {
    tracing::error!(error = %err, "store failure");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

// ---------------------------------------------------------------------------
// Token management (admin)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct IssueTokenRequest {
    scopes: Vec<String>,
    #[serde(default)]
    expires_in_secs: Option<i64>,
}

#[derive(Serialize)]
struct TokenResponse {
    token: String,
    installation_id: String,
    tenant_id: String,
    scopes: Vec<String>,
}

async fn issue_token(
    State(state): State<AppState>,
    Path(installation_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<IssueTokenRequest>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }

    let tenant_id = {
        let mut installations = state.installations.lock().unwrap();
        let installation = installations
            .entry(installation_id.clone())
            .or_insert_with(|| Installation {
                tenant_id: format!("tnt_{}", Uuid::new_v4()),
            });
        installation.tenant_id.clone()
    };

    let token = format!("rmt_{}", Uuid::new_v4());
    let hash = hash_token(&token);
    let expires_at = req.expires_in_secs.map(|secs| now_unix() + secs);
    let issued_at = now_unix();
    state.tokens.lock().unwrap().insert(
        hash,
        Token {
            installation_id: installation_id.clone(),
            scopes: req.scopes.clone(),
            expires_at,
            issued_at,
        },
    );

    tracing::info!(
        installation_id = %installation_id,
        scopes = ?req.scopes,
        expires_at,
        "token issued"
    );

    Json(TokenResponse {
        token,
        installation_id,
        tenant_id,
        scopes: req.scopes,
    })
    .into_response()
}

#[derive(Deserialize)]
struct RevokeTokenRequest {
    /// The plaintext `rmt_…` token to revoke (shown once at issuance).
    token: String,
}

/// Admin: revoke a previously issued token. Idempotent-ish — returns 404 when
/// the token hash is unknown (already revoked, expired-and-purged, or never
/// issued).
async fn revoke_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RevokeTokenRequest>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let hash = hash_token(&req.token);
    let removed = state.tokens.lock().unwrap().remove(&hash).is_some();
    if removed {
        tracing::info!("token revoked");
        Json(serde_json::json!({"revoked": true})).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "unknown token", "revoked": false})),
        )
            .into_response()
    }
}

#[derive(Deserialize)]
struct RevokeInstallationRequest {
    /// Installation whose tokens should be revoked.
    installation_id: Option<String>,
    /// Revoke every token issued for the installation (default true).
    #[serde(default)]
    revoke_tokens: Option<bool>,
    /// Remove the installation itself (default false). When true, any tokens
    /// left over are revoked as well because they can no longer authenticate.
    #[serde(default)]
    delete_installation: Option<bool>,
}

#[derive(Serialize)]
struct RevokeInstallationResponse {
    ok: bool,
    installation_id: String,
    tokens_revoked: usize,
    installation_revoked: bool,
}

/// Admin: revoke every token issued for an installation and, optionally, remove
/// the installation. This is the reference server's installation-level
/// counterpart to `POST /api/v1/tokens/revoke` (which revokes one token by
/// plaintext value). Revoked tokens fail auth immediately (401), and the admin
/// listing shows the installation with no remaining tokens.
///
/// Body: `{installation_id, revoke_tokens?: bool, delete_installation?: bool}`.
/// 400 for a missing/empty id or when both actions are false; 404 for an
/// unknown installation; 200 with the counts otherwise.
async fn revoke_installation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RevokeInstallationRequest>,
) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let installation_id = req
        .installation_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let Some(installation_id) = installation_id else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "installation_id is required"})),
        )
            .into_response();
    };

    let delete_installation = req.delete_installation.unwrap_or(false);
    let revoke_tokens = req.revoke_tokens.unwrap_or(true) || delete_installation;
    if !revoke_tokens && !delete_installation {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "nothing to revoke: set revoke_tokens or delete_installation"
            })),
        )
            .into_response();
    }

    let exists = state
        .installations
        .lock()
        .unwrap()
        .contains_key(installation_id);
    if !exists {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "unknown installation", "revoked": false})),
        )
            .into_response();
    }

    let tokens_revoked = if revoke_tokens {
        let mut tokens = state.tokens.lock().unwrap();
        let before = tokens.len();
        tokens.retain(|_, token| token.installation_id != installation_id);
        before - tokens.len()
    } else {
        0
    };

    let installation_revoked = if delete_installation {
        state
            .installations
            .lock()
            .unwrap()
            .remove(installation_id)
            .is_some()
    } else {
        false
    };

    tracing::info!(
        installation_id = %installation_id,
        tokens_revoked,
        installation_revoked,
        "installation revoked"
    );

    Json(RevokeInstallationResponse {
        ok: true,
        installation_id: installation_id.to_string(),
        tokens_revoked,
        installation_revoked,
    })
    .into_response()
}

#[derive(Serialize)]
struct TokenInfo {
    scopes: Vec<String>,
    expires_at: Option<i64>,
    issued_at: i64,
}

#[derive(Serialize)]
struct InstallationInfo {
    installation_id: String,
    tenant_id: String,
    tokens: Vec<TokenInfo>,
    last_heartbeat: Option<HeartbeatRecord>,
}

/// Admin: list installations with tenant ids, token metadata (never token
/// values or hashes), and last heartbeat if any.
async fn list_installations(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(res) = require_admin(&state, &headers) {
        return res;
    }
    let installations = state.installations.lock().unwrap();
    let tokens = state.tokens.lock().unwrap();
    let heartbeats = state.heartbeats.lock().unwrap();

    let mut out: Vec<InstallationInfo> = installations
        .iter()
        .map(|(id, installation)| {
            let token_infos = tokens
                .values()
                .filter(|t| &t.installation_id == id)
                .map(|t| TokenInfo {
                    scopes: t.scopes.clone(),
                    expires_at: t.expires_at,
                    issued_at: t.issued_at,
                })
                .collect();
            InstallationInfo {
                installation_id: id.clone(),
                tenant_id: installation.tenant_id.clone(),
                tokens: token_infos,
                last_heartbeat: heartbeats.get(id).cloned(),
            }
        })
        .collect();
    out.sort_by(|a, b| a.installation_id.cmp(&b.installation_id));

    Json(serde_json::json!({"installations": out})).into_response()
}

// ---------------------------------------------------------------------------
// Caller-facing endpoints
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct MeResponse {
    installation_id: String,
    tenant_id: String,
    scopes: Vec<String>,
    expires_at: Option<i64>,
}

/// `GET /api/v1/me` — introspection for a valid `rmt_` token: installation
/// identity + scopes. Non-sensitive fields only.
async fn me(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let auth = match authenticate(&state, &headers) {
        Ok(auth) => auth,
        Err(res) => return res,
    };
    if !rate_limit_ok(&state, &auth.token_hash) {
        return too_many_requests();
    }
    let tenant_id = state
        .installations
        .lock()
        .unwrap()
        .get(&auth.token.installation_id)
        .map(|i| i.tenant_id.clone())
        .unwrap_or_default();
    Json(MeResponse {
        installation_id: auth.token.installation_id,
        tenant_id,
        scopes: auth.token.scopes,
        expires_at: auth.token.expires_at,
    })
    .into_response()
}

#[derive(Deserialize)]
struct HeartbeatRequest {
    installation_id: String,
    #[serde(default)]
    version: Option<String>,
    /// Client-reported timestamp (unix seconds); informational only.
    #[serde(default)]
    ts: Option<i64>,
}

#[derive(Serialize)]
struct HeartbeatResponse {
    status: &'static str,
    installation_id: String,
    server_ts: i64,
}

/// `POST /api/v1/installations/heartbeat` — **stub**. Accepts
/// `{installation_id, version?, ts?}` from a valid token and records the
/// heartbeat in memory (visible via the admin installations listing). Always
/// returns 202; nothing acts on heartbeats yet.
///
/// Scope rule: tokens with an empty scope list are accepted; scoped tokens must
/// carry `installations:heartbeat`. The body's `installation_id` must match the
/// token's installation.
async fn heartbeat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<HeartbeatRequest>,
) -> Response {
    let auth = match authenticate(&state, &headers) {
        Ok(auth) => auth,
        Err(res) => return res,
    };
    if !rate_limit_ok(&state, &auth.token_hash) {
        return too_many_requests();
    }
    if !auth.token.scopes.is_empty() && !auth.token.scopes.iter().any(|s| s == HEARTBEAT_SCOPE) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if req.installation_id != auth.token.installation_id {
        return StatusCode::FORBIDDEN.into_response();
    }

    let record = HeartbeatRecord {
        version: req.version.clone(),
        ts: req.ts,
        received_at: now_unix(),
    };
    state
        .heartbeats
        .lock()
        .unwrap()
        .insert(req.installation_id.clone(), record.clone());

    tracing::debug!(
        installation_id = %req.installation_id,
        version = ?req.version,
        "heartbeat"
    );

    (
        StatusCode::ACCEPTED,
        Json(HeartbeatResponse {
            status: "accepted",
            installation_id: req.installation_id,
            server_ts: record.received_at,
        }),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Event ingest
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct IngestRequest {
    events: Vec<EventEnvelope>,
}

#[derive(Serialize)]
struct IngestResponse {
    accepted: usize,
    duplicates: usize,
    rejected: usize,
    tenant_id: String,
    errors: Vec<String>,
}

async fn ingest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<IngestRequest>,
) -> Response {
    let auth = match authenticate(&state, &headers) {
        Ok(auth) => auth,
        Err(res) => return res,
    };
    if !rate_limit_ok(&state, &auth.token_hash) {
        return too_many_requests();
    }
    let token = auth.token;
    if !token.scopes.iter().any(|scope| scope == "events:write") {
        return StatusCode::FORBIDDEN.into_response();
    }
    if req.events.len() > MAX_BATCH_SIZE {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({
                "error": format!("batch exceeds maximum of {MAX_BATCH_SIZE} events"),
                "max": MAX_BATCH_SIZE,
            })),
        )
            .into_response();
    }

    let mut accepted = 0;
    let mut duplicates = 0;
    let mut rejected = 0;
    let mut errors = Vec::new();
    for event in req.events {
        let idem_key = event.idempotency_key.clone();
        let seen = match state.store.is_seen(&token.installation_id, &idem_key) {
            Ok(seen) => seen,
            Err(err) => return internal_error(&err),
        };
        if seen {
            duplicates += 1;
            continue;
        }
        if event.installation_id.as_deref() != Some(token.installation_id.as_str()) {
            rejected += 1;
            errors.push(format!("{}: installation_id mismatch", event.event_id));
            continue;
        }
        if let Err(err) = event.validate() {
            rejected += 1;
            errors.push(format!("{}: {err}", event.event_id));
            continue;
        }
        // Persist first, then mark seen: if the process dies between the two,
        // a retry re-inserts (INSERT OR REPLACE on event_id) and still counts
        // as accepted — no silent loss. The reverse order could lose an event.
        if let Err(err) = state.store.insert_event(&event) {
            return internal_error(&err);
        }
        match state.store.record_seen(&token.installation_id, &idem_key) {
            Ok(true) => accepted += 1,
            Ok(false) => duplicates += 1,
            Err(err) => return internal_error(&err),
        }
    }

    let tenant_id = state
        .installations
        .lock()
        .unwrap()
        .get(&token.installation_id)
        .map(|installation| installation.tenant_id.clone())
        .unwrap_or_default();

    tracing::info!(
        installation_id = %token.installation_id,
        accepted,
        duplicates,
        rejected,
        "ingest batch"
    );

    Json(IngestResponse {
        accepted,
        duplicates,
        rejected,
        tenant_id,
        errors,
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::to_string)
}

fn unauthorized() -> Response {
    StatusCode::UNAUTHORIZED.into_response()
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub async fn serve(listener: tokio::net::TcpListener, state: AppState) -> anyhow::Result<()> {
    axum::serve(listener, router(state))
        .await
        .map_err(|err| anyhow::anyhow!("server error: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: `InstallationInfo` embeds `HeartbeatRecord` and is returned
    /// by the admin `GET /api/v1/installations` endpoint. Dropping the
    /// `Serialize` derive on `HeartbeatRecord` made that handler fail to compile.
    #[test]
    fn heartbeat_record_serializes_in_installation_listing() {
        let record = HeartbeatRecord {
            version: Some("1.2.3".into()),
            ts: Some(1_700_000_000),
            received_at: 1_700_000_001,
        };
        let info = InstallationInfo {
            installation_id: "install-1".into(),
            tenant_id: "tenant-1".into(),
            tokens: vec![TokenInfo {
                scopes: vec!["events:write".into()],
                expires_at: Some(1_700_000_100),
                issued_at: 1_700_000_000,
            }],
            last_heartbeat: Some(record),
        };

        let json = serde_json::to_value(&info).expect("InstallationInfo must serialize");

        let hb = &json["last_heartbeat"];
        assert_eq!(hb["version"], "1.2.3");
        assert_eq!(hb["ts"], 1_700_000_000);
        assert_eq!(hb["received_at"], 1_700_000_001);

        // Token metadata still never carries the token value/hash.
        assert_eq!(json["tokens"][0]["scopes"][0], "events:write");
        assert!(json["tokens"][0].get("token").is_none());
        assert!(json["tokens"][0].get("hash").is_none());
    }
}
