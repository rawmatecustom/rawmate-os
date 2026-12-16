//! Reference ingest server for the RawMate network (Phase 2b).
//!
//! Local reference implementation, not a production service: state is
//! in-memory and there is no persistence or rate limiting. It implements the
//! contract the client needs:
//!
//! - scoped bearer tokens, stored only as SHA-256 hashes
//! - tokens are scoped to one installation and a tenant is assigned on issuance
//! - events are validated and deduped on (installation_id, idempotency_key)
//! - invalid/mis-scoped events are counted as rejected, not silently dropped

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rawmate_agent_protocol::EventEnvelope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Clone)]
pub struct AppState {
    admin_token: String,
    installations: Arc<Mutex<HashMap<String, Installation>>>,
    /// Keyed by SHA-256 hex of the bearer token.
    tokens: Arc<Mutex<HashMap<String, Token>>>,
    seen: Arc<Mutex<HashSet<(String, String)>>>,
}

struct Installation {
    tenant_id: String,
}

#[derive(Clone)]
struct Token {
    installation_id: String,
    scopes: Vec<String>,
    expires_at: Option<i64>,
}

pub fn state(admin_token: impl Into<String>) -> AppState {
    AppState {
        admin_token: admin_token.into(),
        installations: Arc::new(Mutex::new(HashMap::new())),
        tokens: Arc::new(Mutex::new(HashMap::new())),
        seen: Arc::new(Mutex::new(HashSet::new())),
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route(
            "/api/v1/installations/{installation_id}/tokens",
            post(issue_token),
        )
        .route("/api/v1/events", post(ingest))
        .with_state(state)
}

async fn healthz() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status": "ok"}))
}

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
    let Some(admin) = bearer(&headers) else {
        return unauthorized();
    };
    if !constant_time_eq(&admin, &state.admin_token) {
        return unauthorized();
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
    state.tokens.lock().unwrap().insert(
        hash,
        Token {
            installation_id: installation_id.clone(),
            scopes: req.scopes.clone(),
            expires_at,
        },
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
    let Some(token) = bearer(&headers) else {
        return unauthorized();
    };
    let hash = hash_token(&token);
    let token = match state.tokens.lock().unwrap().get(&hash) {
        Some(token)
            if token
                .expires_at
                .map(|exp| exp >= now_unix())
                .unwrap_or(true) =>
        {
            token.clone()
        }
        _ => return unauthorized(),
    };
    if !state
        .installations
        .lock()
        .unwrap()
        .contains_key(&token.installation_id)
    {
        return unauthorized();
    }
    if !token.scopes.iter().any(|scope| scope == "events:write") {
        return StatusCode::FORBIDDEN.into_response();
    }

    let mut accepted = 0;
    let mut duplicates = 0;
    let mut rejected = 0;
    let mut errors = Vec::new();
    let mut seen = state.seen.lock().unwrap();
    for event in req.events {
        let key = (token.installation_id.clone(), event.idempotency_key.clone());
        if seen.contains(&key) {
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
        seen.insert(key);
        accepted += 1;
    }

    let tenant_id = state
        .installations
        .lock()
        .unwrap()
        .get(&token.installation_id)
        .map(|installation| installation.tenant_id.clone())
        .unwrap_or_default();

    Json(IngestResponse {
        accepted,
        duplicates,
        rejected,
        tenant_id,
        errors,
    })
    .into_response()
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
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
