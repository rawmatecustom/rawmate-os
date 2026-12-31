//! `rawmate ui` — a thin local web UI over the existing agent runtime.
//!
//! Single-page chat interface served on 127.0.0.1: agent picker (manifests
//! scanned from the agents directory), synchronous chat runs through the same
//! `AgentRuntime::run_prompt` path `rawmate run` uses, a collapsible tool-step
//! log, and HTTP-backed approval prompts for gated actions.
//!
//! Offline-first: the page is fully self-contained (inline CSS/JS, no CDN) and
//! every endpoint is loopback-only. Secrets are never rendered — error
//! strings pass through `rawmate_config::redact_secrets` before leaving the
//! process, matching the runtime's event-redaction posture.

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rawmate_agent_protocol::AgentManifest;
use rawmate_agent_sdk::{ApprovalGate, EventSink};
use rawmate_config::Config;
use rawmate_memory::Memory;
use rawmate_models::ChatMessage;
use rawmate_runtime::{load_manifest_dir, load_manifest_file, AgentRuntime, MemoryEventSink};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{oneshot, Mutex};

// ---------- HTTP approval gate ----------

/// Serializable view of one pending approval (never includes secrets — the
/// detail string is whatever the tool chose to show the human, same contract
/// as the CLI stdin prompt).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ApprovalInfo {
    pub id: String,
    pub action: String,
    pub detail: String,
    pub created_at: String,
}

struct PendingApproval {
    info: ApprovalInfo,
    respond: oneshot::Sender<bool>,
}

/// An [`ApprovalGate`] that parks requests until a browser client answers via
/// `POST /api/approve`. Fail-closed like `CliApprovalGate`: timeout, dropped
/// receivers, and unknown ids all resolve to denial.
///
/// Pending entries are keyed by a monotonic id (`appr-N`). `request` removes
/// its own entry on completion; `decide` removes on answer. If a run is
/// cancelled while a request is parked, the `request` future is dropped and
/// its entry can linger until the server exits — bounded, and `decide` on a
/// stale id simply finds no receiver (returns the entry as decided anyway is
/// avoided: a missing receiver means nobody is waiting, so we report false).
#[derive(Clone)]
pub struct HttpApprovalGate {
    pending: Arc<StdMutex<HashMap<String, PendingApproval>>>,
    timeout: Duration,
    next_id: Arc<AtomicU64>,
}

impl HttpApprovalGate {
    pub fn new(timeout: Duration) -> Self {
        Self {
            pending: Arc::new(StdMutex::new(HashMap::new())),
            timeout,
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Snapshot of approvals currently waiting for a human decision.
    pub fn pending(&self) -> Vec<ApprovalInfo> {
        let map = self.pending.lock().unwrap();
        let mut out: Vec<ApprovalInfo> = map.values().map(|p| p.info.clone()).collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Record a human decision. Returns `true` when a live request was
    /// answered; `false` when the id is unknown or its waiter already went
    /// away (timeout/cancelled run).
    pub fn decide(&self, id: &str, approved: bool) -> bool {
        let entry = self.pending.lock().unwrap().remove(id);
        match entry {
            Some(p) => p.respond.send(approved).is_ok(),
            None => false,
        }
    }
}

#[async_trait]
impl ApprovalGate for HttpApprovalGate {
    async fn request(&self, action: &str, detail: &str) -> bool {
        let id = format!("appr-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().unwrap();
            map.insert(
                id.clone(),
                PendingApproval {
                    info: ApprovalInfo {
                        id: id.clone(),
                        action: action.to_string(),
                        detail: detail.to_string(),
                        created_at: chrono::Utc::now().to_rfc3339(),
                    },
                    respond: tx,
                },
            );
        }

        let result = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(decision)) => decision,
            // Timeout or the waiter was dropped — fail closed.
            _ => false,
        };
        // Normally already removed by `decide`; this also covers the
        // timeout/cancel path so entries cannot accumulate.
        self.pending.lock().unwrap().remove(&id);
        result
    }
}

// ---------- Server state ----------

struct UiState {
    runtime: Arc<AgentRuntime>,
    /// (manifest, manifest file path) pairs discovered under agents_dir.
    agents: Vec<(AgentManifest, PathBuf)>,
    agents_dir: PathBuf,
    approvals: Arc<HttpApprovalGate>,
    /// One chat run at a time — the runtime is shared but runs serialize so
    /// step logs and approval prompts stay attributable to one conversation.
    chat_lock: Mutex<()>,
}

/// How long a parked approval waits for a browser decision before denying.
/// Mirrors the spirit of `CliApprovalGate`'s timeout but scaled for a human
/// reading a webpage: the run's own `run_timeout_secs` is the outer bound, so
/// use it (with sane floors/ceilings) rather than the 30s stdin default.
fn approval_timeout(cfg: &Config) -> Duration {
    if let Ok(raw) = std::env::var("RAWMATE_UI_APPROVAL_TIMEOUT_SECS") {
        if let Ok(secs) = raw.parse::<u64>() {
            if secs > 0 {
                return Duration::from_secs(secs);
            }
        }
    }
    let base = if cfg.runtime.run_timeout_secs > 0 {
        cfg.runtime.run_timeout_secs
    } else {
        600
    };
    Duration::from_secs(base.clamp(30, 3600))
}

/// Build the shared runtime exactly the way `cmd_run` does: same memory,
/// directory index, installation id, data-provider/outreach/mailbox wiring,
/// and tool registry — only the approval gate differs (HTTP instead of
/// stdin).
fn build_runtime(
    cfg: &Config,
    memory: Arc<Memory>,
) -> Result<(Arc<AgentRuntime>, Arc<HttpApprovalGate>)> {
    let events: Arc<dyn EventSink> = Arc::new(MemoryEventSink::new(memory.clone()));
    let approvals = Arc::new(HttpApprovalGate::new(approval_timeout(cfg)));

    let directory = crate::load_directory_index(cfg)?;
    let installation_id = crate::ensure_installation(cfg)?;
    let data_client = rawmate_treg::TregClient::new(
        rawmate_treg::TregSettings::from_config(cfg),
        memory.clone(),
        installation_id.clone(),
    );
    let outreach = rawmate_tools::outreach::SmtpMailer::from_config(cfg).map(Arc::new);
    let mailbox = rawmate_tools::mailbox::MailboxClient::from_config(cfg).map(Arc::new);
    let tools = rawmate_tools::default_tools(
        Some(installation_id),
        directory,
        cfg.network.http_allow_hosts.clone(),
        Some(Arc::new(data_client)),
        outreach,
        memory.clone(),
        mailbox,
    );
    let approvals_dyn: Arc<dyn ApprovalGate> = approvals.clone();
    let runtime = AgentRuntime::new(memory, cfg.clone(), tools, events, approvals_dyn);
    Ok((Arc::new(runtime), approvals))
}

/// Start the UI server on `127.0.0.1:port`. Blocks until the server exits.
pub async fn serve(cfg: Config, agents_dir: PathBuf, port: u16) -> Result<()> {
    let memory = crate::open_memory(&cfg)?;
    let (runtime, approvals) = build_runtime(&cfg, memory)?;

    let agents = load_manifest_dir(&agents_dir)
        .with_context(|| format!("scan agents directory {}", agents_dir.display()))?;
    if agents.is_empty() {
        tracing::warn!(dir = %agents_dir.display(), "no agent manifests found");
    }

    let state = Arc::new(UiState {
        runtime,
        agents,
        agents_dir,
        approvals,
        chat_lock: Mutex::new(()),
    });

    let app = router(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("bind 127.0.0.1:{port}"))?;
    println!("rawmate ui: http://127.0.0.1:{port}");
    axum::serve(listener, app)
        .await
        .context("ui server failed")?;
    Ok(())
}

fn router(state: Arc<UiState>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/agents", get(list_agents))
        .route("/api/chat", post(chat))
        .route("/api/approvals", get(list_approvals))
        .route("/api/approve", post(approve))
        .route("/api/runs/{id}", get(get_run))
        .with_state(state)
}

// ---------- Handlers ----------

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn list_agents(State(state): State<Arc<UiState>>) -> Json<Value> {
    let agents: Vec<Value> = state
        .agents
        .iter()
        .map(|(m, path)| {
            json!({
                "id": m.id,
                "name": m.name,
                "version": m.version,
                "side": m.side,
                "description": m.description,
                "path": path,
                "tools": m.tools,
                "permissions": m.permissions,
                "provider": m.model.as_ref().map(|s| s.provider.clone()),
                "model": m.model.as_ref().and_then(|s| s.model.clone()),
            })
        })
        .collect();
    Json(json!({
        "agents": agents,
        "agents_dir": state.agents_dir.display().to_string(),
    }))
}

#[derive(Debug, Deserialize)]
struct ChatRequest {
    /// Manifest id resolved under the agents directory.
    agent_id: Option<String>,
    /// Direct path to an agent.json manifest (alternative to agent_id).
    agent_path: Option<String>,
    message: String,
    /// Optional rolling conversation history ([{role, content}]).
    #[serde(default)]
    history: Vec<HistoryMessage>,
}

#[derive(Debug, Deserialize)]
struct HistoryMessage {
    role: String,
    content: String,
}

fn err_response(status: StatusCode, msg: impl Into<String>) -> Response {
    let msg: String = msg.into();
    let msg = rawmate_config::redact_secrets(&msg);
    (status, Json(json!({ "error": msg }))).into_response()
}

/// Resolve the requested agent to (manifest, effective system prompt),
/// mirroring `cmd_run`'s path handling and prompt fallback.
fn resolve_agent(
    state: &UiState,
    req: &ChatRequest,
) -> std::result::Result<(AgentManifest, String), Response> {
    let path = if let Some(p) = &req.agent_path {
        PathBuf::from(p)
    } else if let Some(id) = &req.agent_id {
        match state.agents.iter().find(|(m, _)| &m.id == id) {
            Some((_, path)) => path.clone(),
            None => {
                return Err(err_response(
                    StatusCode::NOT_FOUND,
                    format!(
                        "agent '{id}' not found under {}",
                        state.agents_dir.display()
                    ),
                ))
            }
        }
    } else {
        return Err(err_response(
            StatusCode::BAD_REQUEST,
            "chat request needs agent_id or agent_path",
        ));
    };

    if !path.is_file() {
        return Err(err_response(
            StatusCode::BAD_REQUEST,
            format!("agent manifest not found: {}", path.display()),
        ));
    }

    let (manifest, prompt_opt) = load_manifest_file(&path).map_err(|e| {
        err_response(
            StatusCode::BAD_REQUEST,
            format!("cannot load agent manifest {}: {e}", path.display()),
        )
    })?;
    let system_prompt = prompt_opt
        .or(manifest.system_prompt.clone())
        .unwrap_or_else(|| format!("You are {}. {}", manifest.name, manifest.description));
    Ok((manifest, system_prompt))
}

/// Fail fast with a clear message when the agent's provider is not
/// configured — same honesty rule as `WorkflowAgentRunner::check_provider`.
fn check_provider(state: &UiState, manifest: &AgentManifest) -> std::result::Result<(), Response> {
    let provider = manifest
        .model
        .as_ref()
        .map(|s| s.provider.as_str())
        .unwrap_or_else(|| state.runtime.config.model.default_provider.as_str());
    if state.runtime.config.providers.contains_key(provider) {
        return Ok(());
    }
    Err(err_response(
        StatusCode::BAD_REQUEST,
        format!(
            "provider '{provider}' is not configured — add [providers.{provider}] to rawmate.toml or set [model] default_provider"
        ),
    ))
}

async fn chat(State(state): State<Arc<UiState>>, Json(req): Json<ChatRequest>) -> Response {
    if req.message.trim().is_empty() {
        return err_response(StatusCode::BAD_REQUEST, "message is empty");
    }
    let (manifest, system_prompt) = match resolve_agent(&state, &req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(resp) = check_provider(&state, &manifest) {
        return resp;
    }

    let history: Vec<ChatMessage> = req
        .history
        .iter()
        .map(|h| match h.role.as_str() {
            "assistant" => ChatMessage::assistant(h.content.clone()),
            _ => ChatMessage::user(h.content.clone()),
        })
        .collect();

    // Serialize runs: one agent conversation at a time keeps approval
    // prompts and step logs unambiguous.
    let _guard = state.chat_lock.lock().await;
    let input = json!({ "message": req.message });
    match state
        .runtime
        .run_prompt(manifest, system_prompt, input, history)
        .await
    {
        Ok(out) => Json(out).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

async fn list_approvals(State(state): State<Arc<UiState>>) -> Json<Value> {
    Json(json!({ "pending": state.approvals.pending() }))
}

#[derive(Debug, Deserialize)]
struct ApproveRequest {
    id: String,
    approved: bool,
}

async fn approve(State(state): State<Arc<UiState>>, Json(req): Json<ApproveRequest>) -> Response {
    if state.approvals.decide(&req.id, req.approved) {
        Json(json!({ "ok": true, "id": req.id, "approved": req.approved })).into_response()
    } else {
        err_response(
            StatusCode::NOT_FOUND,
            format!(
                "no pending approval '{}' (expired, already decided, or run ended)",
                req.id
            ),
        )
    }
}

async fn get_run(State(state): State<Arc<UiState>>, AxumPath(id): AxumPath<String>) -> Response {
    match state.runtime.memory.get_run(&id) {
        Ok(Some(run)) => Json(crate::run_to_json(&run)).into_response(),
        Ok(None) => err_response(StatusCode::NOT_FOUND, "run not found"),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

// ---------- Embedded UI ----------

const INDEX_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>RawMate</title>
<style>
  :root { color-scheme: dark; }
  * { box-sizing: border-box; }
  body {
    margin: 0; background: #0d1117; color: #e6edf3;
    font: 14px/1.5 -apple-system, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
  }
  header {
    display: flex; align-items: center; gap: 12px;
    padding: 12px 20px; border-bottom: 1px solid #21262d;
    background: #010409;
  }
  header h1 { font-size: 16px; margin: 0; font-weight: 600; }
  header .dot { width: 8px; height: 8px; border-radius: 50%; background: #3fb950; }
  header .dot.busy { background: #d29922; }
  #agent-bar { display: flex; gap: 8px; align-items: center; margin-left: auto; }
  select, input[type=text], button {
    background: #161b22; color: #e6edf3; border: 1px solid #30363d;
    border-radius: 6px; padding: 6px 10px; font: inherit;
  }
  select:focus, input:focus { outline: none; border-color: #58a6ff; }
  #chat { max-width: 860px; margin: 0 auto; padding: 16px 20px 120px; }
  .msg { margin: 14px 0; padding: 10px 14px; border-radius: 8px; }
  .msg.user { background: #1f2937; border: 1px solid #2d3748; }
  .msg.assistant { background: #161b22; border: 1px solid #21262d; }
  .msg.system { background: transparent; border: none; color: #8b949e; font-style: italic; }
  .msg .who { font-size: 11px; text-transform: uppercase; letter-spacing: .06em; color: #8b949e; margin-bottom: 4px; }
  .msg pre { white-space: pre-wrap; word-break: break-word; margin: 0; font: inherit; }
  details.steps { margin-top: 8px; font-size: 12px; color: #8b949e; }
  details.steps summary { cursor: pointer; }
  details.steps .step { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; padding: 2px 0; }
  details.steps .step.ok::before { content: "✓ "; color: #3fb950; }
  details.steps .step.err::before { content: "✗ "; color: #f85149; }
  .approval {
    border: 1px solid #d29922; background: #2d2306; border-radius: 8px;
    padding: 10px 14px; margin: 12px 0;
  }
  .approval .action { font-family: ui-monospace, monospace; color: #e3b341; }
  .approval .detail { white-space: pre-wrap; word-break: break-word; margin: 6px 0 10px; color: #c9d1d9; }
  .approval button { margin-right: 8px; }
  .approval button.approve { background: #238636; border-color: #2ea043; }
  .approval button.deny { background: #da3633; border-color: #f85149; }
  #composer {
    position: fixed; left: 0; right: 0; bottom: 0;
    background: #010409; border-top: 1px solid #21262d; padding: 12px 20px;
  }
  #composer .inner { max-width: 860px; margin: 0 auto; display: flex; gap: 8px; }
  #composer input { flex: 1; }
  #composer button { background: #238636; border-color: #2ea043; cursor: pointer; }
  #composer button:disabled { opacity: .5; cursor: default; }
  .err { color: #f85149; }
  .meta { font-size: 11px; color: #6e7681; margin-top: 6px; }
</style>
</head>
<body>
<header>
  <span class="dot" id="dot"></span>
  <h1>RawMate</h1>
  <div id="agent-bar">
    <select id="agent"></select>
    <button id="refresh" title="Reload agent list">↻</button>
  </div>
</header>
<div id="chat"></div>
<div id="composer">
  <div class="inner">
    <input type="text" id="input" placeholder="Message the agent…" autocomplete="off">
    <button id="send">Send</button>
  </div>
</div>
<script>
const chat = document.getElementById('chat');
const agentSel = document.getElementById('agent');
const input = document.getElementById('input');
const sendBtn = document.getElementById('send');
const dot = document.getElementById('dot');
let history = [];
let running = false;
let pollTimer = null;

function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
}
function addMsg(cls, who, text) {
  const m = el('div', 'msg ' + cls);
  m.appendChild(el('div', 'who', who));
  m.appendChild(el('pre', '', text));
  chat.appendChild(m);
  chat.parentElement.scrollTop = chat.parentElement.scrollHeight;
  return m;
}
function addSystem(text) { addMsg('system', 'rawmate', text); }

async function loadAgents() {
  try {
    const res = await fetch('/api/agents');
    const data = await res.json();
    agentSel.innerHTML = '';
    if (!data.agents || data.agents.length === 0) {
      const o = el('option', '', 'No agents found in ' + (data.agents_dir || 'agents dir'));
      o.value = ''; agentSel.appendChild(o);
      return;
    }
    for (const a of data.agents) {
      const o = el('option', '', a.name + ' (' + a.id + ')');
      o.value = a.id;
      agentSel.appendChild(o);
    }
  } catch (e) {
    addSystem('Could not load agents: ' + e);
  }
}

function renderApprovals(pending) {
  document.querySelectorAll('.approval').forEach(n => n.remove());
  for (const p of pending || []) {
    const box = el('div', 'approval');
    box.appendChild(el('div', 'action', p.action));
    box.appendChild(el('div', 'detail', p.detail || '(no detail)'));
    const ok = el('button', 'approve', 'Approve');
    const no = el('button', 'deny', 'Deny');
    ok.onclick = () => decide(p.id, true, box);
    no.onclick = () => decide(p.id, false, box);
    box.appendChild(ok); box.appendChild(no);
    chat.appendChild(box);
  }
}
async function refreshApprovals() {
  try {
    const res = await fetch('/api/approvals');
    const data = await res.json();
    renderApprovals(data.pending);
  } catch (e) { /* server may be mid-shutdown */ }
}
async function decide(id, approved, box) {
  try {
    await fetch('/api/approve', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ id, approved })
    });
    box.remove();
  } catch (e) { addSystem('Approval request failed: ' + e); }
}

function renderSteps(steps) {
  if (!steps || !steps.length) return null;
  const d = el('details', 'steps');
  d.appendChild(el('summary', '', steps.length + ' tool step' + (steps.length > 1 ? 's' : '')));
  for (const s of steps) {
    const line = el('div', 'step ' + (s.ok ? 'ok' : 'err'),
      (s.tool || '?') + (s.ok ? '' : ' — ' + (s.error || 'failed')));
    d.appendChild(line);
  }
  return d;
}

async function send() {
  const text = input.value.trim();
  if (!text || running) return;
  const agent = agentSel.value;
  if (!agent) { addSystem('Select an agent first.'); return; }
  input.value = '';
  running = true; sendBtn.disabled = true; dot.classList.add('busy');
  addMsg('user', 'you', text);
  const pending = addMsg('assistant', agent, '…');

  pollTimer = setInterval(refreshApprovals, 1200);
  refreshApprovals();

  try {
    const res = await fetch('/api/chat', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        agent_id: agent,
        message: text,
        history: history.slice(-20)
      })
    });
    const data = await res.json();
    pending.querySelector('.who').textContent = agent;
    if (data.error) {
      const pre = pending.querySelector('pre');
      pre.textContent = data.error;
      pre.classList.add('err');
    } else {
      pending.querySelector('pre').textContent = data.answer || '(empty answer)';
      const steps = renderSteps(data.steps);
      if (steps) pending.appendChild(steps);
      const meta = el('div', 'meta',
        (data.model || '') + (data.provider ? ' · ' + data.provider : '') +
        (data.run_id ? ' · run ' + data.run_id.slice(0, 8) : ''));
      pending.appendChild(meta);
      history.push({ role: 'user', content: text });
      history.push({ role: 'assistant', content: data.answer || '' });
    }
  } catch (e) {
    pending.querySelector('pre').textContent = 'Request failed: ' + e;
    pending.querySelector('pre').classList.add('err');
  } finally {
    clearInterval(pollTimer); pollTimer = null;
    refreshApprovals();
    running = false; sendBtn.disabled = false; dot.classList.remove('busy');
    input.focus();
  }
}

sendBtn.onclick = send;
input.addEventListener('keydown', e => { if (e.key === 'Enter') send(); });
document.getElementById('refresh').onclick = loadAgents;
loadAgents();
addSystem('RawMate local UI — runs agents through the local runtime. Provider keys come from your env/config; nothing leaves this machine unless a tool calls out.');
input.focus();
</script>
</body>
</html>
"##;

// ---------- Tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use serde_json::json;
    use tower::ServiceExt;

    fn test_gate() -> HttpApprovalGate {
        HttpApprovalGate::new(Duration::from_secs(5))
    }

    #[tokio::test]
    async fn approval_gate_approve_roundtrip() {
        let gate = test_gate();
        let g = gate.clone();
        let waiter = tokio::spawn(async move { g.request("send_email", "to: a@b.c").await });

        // Wait until the request is parked, then approve it.
        for _ in 0..50 {
            if !gate.pending().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pending = gate.pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].action, "send_email");
        assert!(pending[0].detail.contains("a@b.c"));

        assert!(gate.decide(&pending[0].id, true));
        assert!(waiter.await.unwrap());
        assert!(gate.pending().is_empty());
    }

    #[tokio::test]
    async fn approval_gate_deny_and_unknown_id() {
        let gate = test_gate();
        let g = gate.clone();
        let waiter = tokio::spawn(async move { g.request("spend_money", "").await });
        for _ in 0..50 {
            if !gate.pending().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let id = gate.pending()[0].id.clone();
        assert!(gate.decide(&id, false));
        assert!(!waiter.await.unwrap());
        // Second decide on the same id finds nothing.
        assert!(!gate.decide(&id, true));
        assert!(!gate.decide("appr-999", true));
    }

    #[tokio::test]
    async fn approval_gate_times_out_fail_closed() {
        let gate = HttpApprovalGate::new(Duration::from_millis(50));
        assert!(!gate.request("x", "y").await);
        assert!(gate.pending().is_empty());
    }

    // ----- Endpoint smoke tests (in-process, no sockets) -----

    fn mock_config() -> Config {
        let mut providers = std::collections::HashMap::new();
        providers.insert(
            "mock".to_string(),
            rawmate_config::ProviderConfig {
                kind: "mock".to_string(),
                ..Default::default()
            },
        );
        Config {
            providers,
            model: rawmate_config::ModelConfig {
                default_provider: "mock".to_string(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn test_agent_file() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("rawmate-ui-test-agent-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"schema_version":"0.1.0","id":"test/echo","name":"Test Echo","version":"0.0.1","side":"shared","description":"test agent","tools":["echo"],"model":{"provider":"mock"}}"#,
        )
        .unwrap();
        path
    }

    fn test_state() -> Arc<UiState> {
        let cfg = mock_config();
        let memory = Arc::new(Memory::in_memory().unwrap());
        let events: Arc<dyn EventSink> = Arc::new(MemoryEventSink::new(memory.clone()));
        let approvals = Arc::new(HttpApprovalGate::new(Duration::from_secs(5)));
        let tools = rawmate_tools::default_tools(
            Some("ui-test".to_string()),
            None,
            vec![],
            None,
            None,
            memory.clone(),
            None,
        );
        let approvals_dyn: Arc<dyn ApprovalGate> = approvals.clone();
        let runtime = AgentRuntime::new(memory, cfg, tools, events, approvals_dyn);
        let agent_path = test_agent_file();
        let (manifest, _) = load_manifest_file(&agent_path).unwrap();
        Arc::new(UiState {
            runtime: Arc::new(runtime),
            agents: vec![(manifest, agent_path.clone())],
            agents_dir: agent_path.parent().unwrap().to_path_buf(),
            approvals,
            chat_lock: Mutex::new(()),
        })
    }

    async fn body_json(res: Response) -> Value {
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn index_serves_html() {
        let app = router(test_state());
        let res = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains("RawMate"));
        assert!(html.contains("/api/chat"));
    }

    #[tokio::test]
    async fn agents_endpoint_lists_manifest() {
        let app = router(test_state());
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/agents")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["agents"][0]["id"], "test/echo");
        assert_eq!(v["agents"][0]["provider"], "mock");
    }

    #[tokio::test]
    async fn chat_runs_mock_provider_and_records_steps() {
        let state = test_state();
        let app = router(state.clone());
        // "[tool]" makes the mock provider emit one echo tool call.
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/chat")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"agent_id": "test/echo", "message": "say [tool]"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["answer"], "mock response: say [tool]");
        assert_eq!(v["steps"][0]["tool"], "echo");
        assert!(v["steps"][0]["ok"].as_bool().unwrap());
        assert!(v["run_id"].is_string());

        // The run is persisted and fetchable.
        let run_id = v["run_id"].as_str().unwrap().to_string();
        let app2 = router(state);
        let res2 = app2
            .oneshot(
                Request::builder()
                    .uri(format!("/api/runs/{run_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res2.status(), StatusCode::OK);
        let run = body_json(res2).await;
        assert_eq!(run["status"], "completed");
    }

    #[tokio::test]
    async fn chat_unknown_agent_and_empty_message_error() {
        let app = router(test_state());
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/chat")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"agent_id": "nope", "message": "hi"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let v = body_json(res).await;
        assert!(v["error"].as_str().unwrap().contains("not found"));

        let res2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/chat")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"agent_id": "test/echo", "message": "  "}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res2.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn approvals_endpoints_roundtrip() {
        let state = test_state();
        let gate = state.approvals.clone();
        let app = router(state);

        // Park a request directly through the gate (no run needed).
        let g = gate.clone();
        let waiter = tokio::spawn(async move { g.request("test.action", "detail").await });
        for _ in 0..50 {
            if !gate.pending().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/approvals")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v = body_json(res).await;
        assert_eq!(v["pending"][0]["action"], "test.action");
        let id = v["pending"][0]["id"].as_str().unwrap().to_string();

        let res2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/approve")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"id": id, "approved": true}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res2.status(), StatusCode::OK);
        assert!(waiter.await.unwrap());

        // Unknown id → 404.
        let res3 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/approve")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"id": "appr-999", "approved": true}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res3.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn index_html_has_no_external_resources() {
        assert!(!INDEX_HTML.contains("http://") && !INDEX_HTML.contains("https://"));
        assert!(!INDEX_HTML.contains("cdn"));
        assert!(!INDEX_HTML.contains("<link"));
    }
}
