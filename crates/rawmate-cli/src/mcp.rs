//! `rawmate mcp` — a stdio MCP (Model Context Protocol) server.
//!
//! Exposes the same tool registry `rawmate run` uses (`default_tools`) to any
//! MCP-capable host app (Claude Desktop, other stdio MCP clients). Tools are
//! advertised as `rawmate_<name>` to avoid collisions with host-app tools.
//!
//! Transport: newline-delimited JSON-RPC 2.0 on stdin/stdout, implemented
//! in-process (no `rmcp` dependency — see docs/MCP.md for the rationale).
//! Everything else — logging, diagnostics — goes to stderr so stdout stays
//! protocol-clean.
//!
//! Semantics that differ from `rawmate run`:
//!
//! - **No manifest, no run.** There is no `AgentManifest`, so manifest
//!   `permissions`/`events_emitted` scopes do not apply. The MCP session is
//!   treated as the operator: every registered tool is callable. The ONLY
//!   runtime gate is [`McpApprovalGate`], driven by `[mcp] auto_approve`
//!   (`never` default | `paid` | `all`).
//! - **Shared local state.** Tool calls write to the same SQLite database as
//!   the CLI. `emit_event` still only queues events locally — `rawmate sync`
//!   pushes them. Commercial tools (rfq/quote/negotiation) read/write the
//!   same local KV store. No `runs` rows are created per MCP call.
//! - **Synchronous request/response.** Approval-gated tools cannot prompt a
//!   human over stdio, so the gate resolves immediately per the configured
//!   policy and the tool returns its normal result (or a clear error).

use anyhow::{Context, Result};
use async_trait::async_trait;
use rawmate_agent_sdk::{ApprovalGate, EventSink, Tool, ToolContext, ToolError};
use rawmate_config::{Config, McpAutoApprove};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};

/// JSON-RPC error codes used by the server.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// MCP protocol revision we advertise when the client does not send one.
/// Also echoed back verbatim when the client proposes a version.
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

/// Prefix applied to every exposed tool name (`echo` -> `rawmate_echo`).
pub const TOOL_PREFIX: &str = "rawmate_";

// ---------- Approval gate ----------

/// Approval actions that count as "paid" spend/send under
/// [`McpAutoApprove::Paid`]. These are the exact action strings the gated
/// tools pass to [`ApprovalGate::request`]: data-provider calls
/// (`data.call`, `data.enrich_company`, `data.enrich_batch`) and outbound
/// email (`outreach.send_email`). Anything else — including arbitrary action
/// names an agent supplies to the `request_approval` tool — is denied.
fn is_paid_action(action: &str) -> bool {
    action.starts_with("data.") || action.starts_with("outreach.")
}

/// An [`ApprovalGate`] for the MCP transport. There is no human at a terminal,
/// so every request resolves immediately from the configured policy:
///
/// - `never` (default): deny everything. Gated tools surface their own error
///   text ("approval denied ... run via `rawmate run`/`ui` or set
///   [mcp] auto_approve").
/// - `paid`: approve only `data.*` / `outreach.*` actions (real money/email
///   side effects still have the data-provider daily-cap and SMTP config as
///   bounds).
/// - `all`: approve everything — trusted local hosts only.
///
/// The `request_approval` tool reports whatever this gate would decide for
/// the action name the caller supplies; it cannot bypass the real gates in
/// `data_call`/`company_enrich*`/`send_email`, which call `request` with
/// their own fixed action strings.
pub struct McpApprovalGate {
    mode: McpAutoApprove,
}

impl McpApprovalGate {
    pub fn new(mode: McpAutoApprove) -> Self {
        Self { mode }
    }
}

#[async_trait]
impl ApprovalGate for McpApprovalGate {
    async fn request(&self, action: &str, _detail: &str) -> bool {
        match self.mode {
            McpAutoApprove::Never => false,
            McpAutoApprove::All => true,
            McpAutoApprove::Paid => is_paid_action(action),
        }
    }
}

// ---------- Server state ----------

/// Shared state for one `rawmate mcp` session.
pub struct McpState {
    tools: Vec<Arc<dyn Tool>>,
    events: Arc<dyn EventSink>,
    approvals: Arc<dyn ApprovalGate>,
    http: reqwest::Client,
    /// Per-tool-call wall-clock cap. `0` disables the timeout.
    tool_timeout: Duration,
    auto_approve: McpAutoApprove,
}

impl McpState {
    /// Build state from an already-assembled tool registry (same one
    /// `cmd_run`/`cmd_mcp` produce via `default_tools`) plus the shared event
    /// sink and config-derived approval policy.
    pub fn new(tools: Vec<Arc<dyn Tool>>, events: Arc<dyn EventSink>, cfg: &Config) -> Self {
        let approvals: Arc<dyn ApprovalGate> = Arc::new(McpApprovalGate::new(cfg.mcp.auto_approve));
        let timeout_secs = if cfg.runtime.run_timeout_secs > 0 {
            cfg.runtime.run_timeout_secs
        } else {
            0
        };
        Self {
            tools,
            events,
            approvals,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            tool_timeout: Duration::from_secs(timeout_secs),
            auto_approve: cfg.mcp.auto_approve,
        }
    }

    fn tool_context(&self) -> ToolContext {
        ToolContext {
            // MCP calls have no agent manifest; use a stable synthetic id so
            // emitted events/records are attributable to the MCP channel.
            agent_id: "mcp".to_string(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            events: self.events.clone(),
            approvals: self.approvals.clone(),
            http: self.http.clone(),
        }
    }

    fn find_tool(&self, mcp_name: &str) -> Option<Arc<dyn Tool>> {
        // Accept `rawmate_<name>` (what we advertise) and bare `<name>`.
        let bare = mcp_name.strip_prefix(TOOL_PREFIX).unwrap_or(mcp_name);
        self.tools.iter().find(|t| t.name() == bare).cloned()
    }

    fn tool_listing(&self) -> Vec<Value> {
        self.tools
            .iter()
            .map(|t| {
                json!({
                    "name": format!("{TOOL_PREFIX}{}", t.name()),
                    "description": t.description(),
                    "inputSchema": t.parameters(),
                })
            })
            .collect()
    }

    /// Execute one `tools/call`. Always returns a JSON-RPC *result* object —
    /// tool failures become `isError: true` content per the MCP spec, never
    /// a protocol error and never a panic.
    async fn call_tool(&self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| (INVALID_PARAMS, "tools/call requires 'name'".to_string()))?;
        let tool = self
            .find_tool(name)
            .ok_or_else(|| (INVALID_PARAMS, format!("unknown tool '{name}'")))?;
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !args.is_object() {
            return Err((
                INVALID_PARAMS,
                "'arguments' must be a JSON object".to_string(),
            ));
        }

        let ctx = self.tool_context();
        let fut = tool.execute(args, &ctx);
        let result = if self.tool_timeout.is_zero() {
            fut.await
        } else {
            match tokio::time::timeout(self.tool_timeout, fut).await {
                Ok(r) => r,
                Err(_) => {
                    return Ok(json!({
                        "content": [{
                            "type": "text",
                            "text": format!(
                                "tool '{}' timed out after {}s",
                                tool.name(),
                                self.tool_timeout.as_secs()
                            ),
                        }],
                        "isError": true,
                    }))
                }
            }
        };

        match result {
            Ok(value) => {
                let text = serde_json::to_string(&value).unwrap_or_else(|_| value.to_string());
                Ok(json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": value,
                }))
            }
            Err(e) => {
                let msg = tool_error_text(&e);
                Ok(json!({
                    "content": [{ "type": "text", "text": msg }],
                    "isError": true,
                }))
            }
        }
    }
}

/// Human-readable text for a tool failure. Approval denials get an explicit
/// pointer at the other front-ends and the `[mcp] auto_approve` escape hatch.
fn tool_error_text(e: &ToolError) -> String {
    match e {
        ToolError::ApprovalRequired => {
            "approval required — run via `rawmate run` or `rawmate ui`, \
             or set [mcp] auto_approve in rawmate.toml"
                .to_string()
        }
        other => other.to_string(),
    }
}

// ---------- JSON-RPC dispatch ----------

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
}

fn server_instructions(mode: McpAutoApprove) -> String {
    let policy = match mode {
        McpAutoApprove::Never => {
            "approval-gated tools (paid data-provider calls, company enrichment, send_email) are DENIED"
        }
        McpAutoApprove::Paid => {
            "approval-gated tools auto-approve only data.*/outreach.* spend+send actions"
        }
        McpAutoApprove::All => "ALL approval-gated tools auto-approve (trusted host)",
    };
    format!(
        "RawMate local agent runtime tools. {policy}. \
         Directory tools read the configured local snapshot; emit_event queues \
         events locally (push with `rawmate sync`). No agent runs are created \
         per call — results are returned synchronously."
    )
}

/// Handle one parsed JSON-RPC message. Returns `Some(response)` for requests
/// that need a reply; notifications (no `id`) and unknown notifications
/// produce `None`.
async fn dispatch(state: &McpState, msg: &Value) -> Option<Value> {
    // Notifications have no id — never respond, whatever the method.
    let id = msg.get("id");
    let method = msg.get("method").and_then(|v| v.as_str());
    let Some(method) = method else {
        // A bare response or malformed object with an id is not our concern;
        // only reply when it looks like a request we can't understand.
        return id.map(|i| rpc_error(i, INVALID_REQUEST, "missing 'method'"));
    };
    let id = id?;
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Some(rpc_result(
                id,
                json!({
                    "protocolVersion": requested,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "rawmate",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": server_instructions(state.auto_approve),
                }),
            ))
        }
        "ping" => Some(rpc_result(id, json!({}))),
        "tools/list" => Some(rpc_result(id, json!({ "tools": state.tool_listing() }))),
        "tools/call" => match state.call_tool(&params).await {
            Ok(result) => Some(rpc_result(id, result)),
            Err((code, message)) => Some(rpc_error(id, code, message)),
        },
        // We advertise no resources/prompts; answer honestly and empty.
        "resources/list" => Some(rpc_result(id, json!({ "resources": [] }))),
        "resources/templates/list" => Some(rpc_result(id, json!({ "resourceTemplates": [] }))),
        "prompts/list" => Some(rpc_result(id, json!({ "prompts": [] }))),
        _ => Some(rpc_error(
            id,
            METHOD_NOT_FOUND,
            format!("unknown method '{method}'"),
        )),
    }
}

/// Handle one raw stdout-bound input line. Returns the response object to
/// write, or `None` for notifications/blank lines.
async fn handle_line(state: &McpState, line: &str) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let msg: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            return Some(rpc_error(
                &Value::Null,
                PARSE_ERROR,
                format!("parse error: {e}"),
            ));
        }
    };
    if msg.is_array() {
        // JSON-RPC batches are not part of the MCP stdio transport.
        return Some(rpc_error(
            &Value::Null,
            INVALID_REQUEST,
            "batch requests are not supported",
        ));
    }
    dispatch(state, &msg).await
}

/// Run the MCP server on stdin/stdout until EOF. Blocks for the lifetime of
/// the host-app connection; exits cleanly when the client closes stdin.
pub async fn serve_stdio(state: McpState) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let stdout = tokio::io::stdout();
    let mut out = BufWriter::new(stdout);

    tracing::info!(
        tools = state.tools.len(),
        auto_approve = ?state.auto_approve,
        "rawmate mcp: stdio server ready"
    );
    eprintln!(
        "rawmate mcp: serving {} tools on stdio (auto_approve={:?}); \
         protocol messages go to stdout, logs to stderr",
        state.tools.len(),
        state.auto_approve,
    );

    while let Some(line) = lines
        .next_line()
        .await
        .context("read stdin for MCP transport")?
    {
        if let Some(resp) = handle_line(&state, &line).await {
            let text = serde_json::to_string(&resp).context("serialize MCP response")?;
            out.write_all(text.as_bytes()).await?;
            out.write_all(b"\n").await?;
            out.flush().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_sdk::FnTool;
    use rawmate_tools::{EchoTool, UuidTool};
    use serde_json::json;

    /// A probe tool that mimics the real gated tools: it asks the approval
    /// gate for `action` and reports the verdict.
    fn gated_probe(name: &'static str, action: &'static str) -> Arc<dyn Tool> {
        Arc::new(FnTool::new(
            name,
            "test probe: request approval then report",
            json!({"type": "object", "properties": {}}),
            move |_args, ctx| {
                let action = action.to_string();
                Box::pin(async move {
                    let ok = ctx.approvals.request(&action, "test detail").await;
                    Ok(json!({ "approved": ok }))
                })
            },
        ))
    }

    fn test_state(mode: McpAutoApprove) -> McpState {
        let cfg = Config {
            mcp: rawmate_config::McpConfig { auto_approve: mode },
            ..Default::default()
        };
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(EchoTool),
            Arc::new(UuidTool),
            gated_probe("paid_probe", "data.call"),
            gated_probe("other_probe", "custom.action"),
        ];
        McpState::new(
            tools,
            Arc::new(rawmate_agent_sdk::CollectingSink::default()),
            &cfg,
        )
    }

    async fn call(state: &McpState, method: &str, params: Value, id: i64) -> Value {
        handle_line(
            state,
            &serde_json::to_string(&json!({
                "jsonrpc": "2.0", "id": id, "method": method, "params": params,
            }))
            .unwrap(),
        )
        .await
        .expect("request must produce a response")
    }

    async fn tool_call(state: &McpState, name: &str, args: Value) -> Value {
        call(
            state,
            "tools/call",
            json!({ "name": name, "arguments": args }),
            7,
        )
        .await
    }

    #[tokio::test]
    async fn initialize_echoes_protocol_and_advertises_tools() {
        let state = test_state(McpAutoApprove::Never);
        let resp = call(
            &state,
            "initialize",
            json!({ "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name":"t","version":"1"} }),
            1,
        )
        .await;
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(resp["result"]["serverInfo"]["name"], "rawmate");
        assert!(resp["result"]["capabilities"]["tools"].is_object());
        // Default version when client omits it.
        let resp2 = call(&state, "initialize", json!({}), 2).await;
        assert_eq!(resp2["result"]["protocolVersion"], DEFAULT_PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn notifications_get_no_response() {
        let state = test_state(McpAutoApprove::Never);
        let resp = handle_line(
            &state,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .await;
        assert!(resp.is_none());
        let resp = handle_line(&state, r#"{"jsonrpc":"2.0","method":"ping"}"#).await;
        assert!(resp.is_none(), "id-less ping is a notification");
    }

    #[tokio::test]
    async fn ping_and_empty_lists() {
        let state = test_state(McpAutoApprove::Never);
        let resp = call(&state, "ping", Value::Null, 3).await;
        assert_eq!(resp["result"], json!({}));
        let resp = call(&state, "resources/list", Value::Null, 4).await;
        assert_eq!(resp["result"], json!({ "resources": [] }));
    }

    #[tokio::test]
    async fn tools_list_prefixes_and_schemas() {
        let state = test_state(McpAutoApprove::Never);
        let resp = call(&state, "tools/list", Value::Null, 5).await;
        let tools = resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"rawmate_echo"));
        assert!(names.contains(&"rawmate_uuid"));
        assert!(names.contains(&"rawmate_paid_probe"));
        let echo = tools.iter().find(|t| t["name"] == "rawmate_echo").unwrap();
        assert_eq!(echo["inputSchema"]["type"], "object");
        assert!(echo["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("text")));
    }

    #[tokio::test]
    async fn echo_and_uuid_work() {
        let state = test_state(McpAutoApprove::Never);
        let resp = tool_call(&state, "rawmate_echo", json!({"text": "hi"})).await;
        let result = &resp["result"];
        assert!(result.get("isError").is_none());
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"echo\":\"hi\""), "{text}");
        assert_eq!(result["structuredContent"]["echo"], "hi");

        let resp = tool_call(&state, "rawmate_uuid", json!({})).await;
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("uuid"), "{text}");
    }

    #[tokio::test]
    async fn unknown_tool_is_invalid_params() {
        let state = test_state(McpAutoApprove::Never);
        let resp = tool_call(&state, "rawmate_nope", json!({})).await;
        assert_eq!(resp["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn gated_denied_under_never() {
        let state = test_state(McpAutoApprove::Never);
        let resp = tool_call(&state, "rawmate_paid_probe", json!({})).await;
        // Probe reports {approved:false} — the gate denied.
        assert_eq!(resp["result"]["structuredContent"]["approved"], false);
    }

    #[tokio::test]
    async fn paid_approves_only_data_and_outreach() {
        let state = test_state(McpAutoApprove::Paid);
        let resp = tool_call(&state, "rawmate_paid_probe", json!({})).await;
        assert_eq!(resp["result"]["structuredContent"]["approved"], true);
        let resp = tool_call(&state, "rawmate_other_probe", json!({})).await;
        assert_eq!(resp["result"]["structuredContent"]["approved"], false);
    }

    #[tokio::test]
    async fn all_approves_everything() {
        let state = test_state(McpAutoApprove::All);
        for name in ["rawmate_paid_probe", "rawmate_other_probe"] {
            let resp = tool_call(&state, name, json!({})).await;
            assert_eq!(resp["result"]["structuredContent"]["approved"], true);
        }
    }

    #[tokio::test]
    async fn tool_error_becomes_iserror_content() {
        // echo requires `text`; a missing arg is a ToolError, not a crash.
        let state = test_state(McpAutoApprove::Never);
        let resp = tool_call(&state, "rawmate_echo", json!({})).await;
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("text"), "{text}");
    }

    #[tokio::test]
    async fn malformed_json_is_parse_error() {
        let state = test_state(McpAutoApprove::Never);
        let resp = handle_line(&state, "{not json").await.unwrap();
        assert_eq!(resp["error"]["code"], PARSE_ERROR);
        assert!(resp["id"].is_null());
    }

    #[tokio::test]
    async fn unknown_method_is_method_not_found() {
        let state = test_state(McpAutoApprove::Never);
        let resp = call(&state, "bogus/method", Value::Null, 9).await;
        assert_eq!(resp["error"]["code"], METHOD_NOT_FOUND);
    }

    #[test]
    fn paid_action_prefixes() {
        assert!(is_paid_action("data.call"));
        assert!(is_paid_action("data.enrich_batch"));
        assert!(is_paid_action("outreach.send_email"));
        assert!(!is_paid_action("mailbox.read"));
        assert!(!is_paid_action("send_email")); // bare names are NOT paid
        assert!(!is_paid_action("data"));
    }
}
