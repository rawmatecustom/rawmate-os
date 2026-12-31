# `rawmate mcp` — MCP server over stdio

`rawmate mcp` exposes the local agent tool registry to any MCP-capable host
application — Claude Desktop, other desktop agent apps, IDE assistants, or
any stdio MCP client. This makes "any agent harness" literal: the same tools
`rawmate run` gives an agent manifest are available to an external app
without writing a manifest or running the LLM loop.

## Transport choice: hand-rolled JSON-RPC, not `rmcp`

The official `rmcp` crate (modelcontextprotocol/rust-sdk) was evaluated and
rejected for now:

- `rmcp` 3.x requires **Rust 1.88**; this workspace declares
  `rust-version = 1.80` and must keep building on stable 1.80.
- It pulls a heavy dependency tree (schemars, proc-macro crates) for a
  protocol subset this server only needs a slice of.

`crates/rawmate-cli/src/mcp.rs` implements the stdio transport directly:
newline-delimited JSON-RPC 2.0 on stdin/stdout with `initialize`,
`notifications/initialized`, `ping`, `tools/list`, `tools/call`, and honest
empty `resources/list` / `prompts/list`. All logs go to stderr so stdout
stays protocol-clean. If `rmcp` ever drops its MSRV to ≤1.80 (or the
workspace MSRV is raised), migrating is a drop-in replacement of the
transport layer only — tool dispatch is already protocol-shaped.

## What is exposed

Every tool from `rawmate_tools::default_tools` — the exact same registry
`rawmate run` assembles: `echo`, `uuid`, `emit_event`, `request_approval`,
`http_get`, `directory_search`, `company_profile`, the commercial tools
(`rfq_create`, `quote_submit`, `quote_list`, `quote_compare`,
`negotiation_open`, `negotiation_evaluate`), and — when configured —
`data_catalog_search`, `data_call`, `company_enrich`,
`company_enrich_batch`, `send_email`, `mail_check`.

Tool names are advertised as `rawmate_<name>` (e.g. `rawmate_directory_search`)
to avoid collisions with host-app tools. Descriptions and JSON Schemas come
straight from each tool's `Tool::parameters()`.

`tools/call` results return `{content:[{type:"text",text:<json-string>}],
structuredContent:<result>}`; tool errors return `isError:true` content (the
server never crashes on a bad call). Unknown tools → JSON-RPC `-32602`;
unknown methods → `-32601`; malformed JSON → `-32700`.

## Semantics that differ from `rawmate run`

- **No manifest, no run record.** There is no `AgentManifest`, so manifest
  `permissions` and `events_emitted` do not apply. MCP calls are treated as
  the operator: every registered tool is callable. No `runs` rows are
  created per call.
- **Shared local state.** Tools use the same SQLite DB, directory snapshot,
  installation id, and data-provider/outreach/mailbox clients as the CLI.
  `emit_event` still only *queues* events locally — `rawmate sync` pushes
  them to the configured destinations. Commercial records live in the same
  local KV store.
- **Synchronous.** Each `tools/call` is one request/response; there is no
  conversational agent loop. For multi-step sourcing workflows, the host
  app's own model orchestrates the calls.

## Approval policy — `[mcp] auto_approve`

Stdio MCP has no terminal to prompt, so `McpApprovalGate`
(`crates/rawmate-cli/src/mcp.rs`) resolves every approval request
immediately from config:

| `auto_approve` | Behaviour |
|---|---|
| `"never"` (default) | Deny ALL approval-gated calls. `data_call`, `company_enrich*`, `send_email` return their in-band `{approved:false}` / error result. |
| `"paid"` | Auto-approve only actions whose approval string starts with `data.` or `outreach.` — i.e. the real spend/send tools. Everything else denied. |
| `"all"` | Approve everything. Only for fully trusted local hosts — the host app can then spend money and send email. |

Set it in `rawmate.toml`:

```toml
[mcp]
auto_approve = "paid"   # never | paid | all
```

or via env overlay: `RAWMATE_MCP_AUTO_APPROVE=paid`.

Notes:

- The `paid` whitelist matches the exact approval action strings the tools
  pass to the gate (`data.call`, `data.enrich_company`,
  `data.enrich_batch`, `outreach.send_email`). A bare `send_email` string is
  NOT treated as paid — only the tool-issued `outreach.*` actions are.
- The `request_approval` tool simply reports what the gate would decide for
  the action name the caller supplies; it cannot bypass the real gates,
  which call `request` with their own fixed action strings.
- Even under `paid`/`all`, the data-provider daily spend cap (`[data_provider] daily_cap_usd`)
  and job ceiling still bound spend, and `send_email` still requires
  `[outreach.email]` SMTP config.

## Configuration discovery

Config resolution order (first match wins):

1. `--config <path>` global flag — works before the subcommand:
   `rawmate --config C:/path/rawmate.toml mcp`
2. `RAWMATE_CONFIG` env var pointing at a TOML file
3. `~/.rawmate/rawmate.toml`, then `./rawmate.toml`, then `./.rawmate.toml`

For desktop hosts, prefer `RAWMATE_CONFIG` or `--config` so the server does
not depend on the host's working directory.

## Claude Desktop setup

`claude_desktop_config.json` (macOS:
`~/Library/Application Support/Claude/claude_desktop_config.json`, Windows:
`%APPDATA%\Claude\claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "rawmate": {
      "command": "rawmate",
      "args": ["--config", "C:/Users/you/.rawmate/rawmate.toml", "mcp"]
    }
  }
}
```

Use the absolute path to the `rawmate` binary if it is not on `PATH`
(e.g. `"C:/path/to/target/release/rawmate.exe"` or the packaged binary).

Alternatively set `RAWMATE_CONFIG` in the host's environment and drop
`--config` from `args`.

**Safety:** the default `auto_approve = "never"` means paid tools and
`send_email` simply refuse over MCP. Only raise it to `"paid"`/`"all"` if you
trust every prompt the host app sends.

## ChatGPT / other hosts — honest limits

- **Claude Desktop and any stdio MCP client** work today.
- **ChatGPT**: OpenAI's MCP connector support is URL-based (remote MCP
  servers over HTTP/SSE) and currently limited to developer mode / allowed
  apps. `rawmate mcp` is stdio-only — it does NOT expose a network port, by
design (loopback attack surface stays zero). To use RawMate tools from
ChatGPT you would need a hosted MCP endpoint or an adapter; that is future
work, not something this command pretends to provide.
- Other desktop agent apps that support stdio MCP servers (e.g. some IDE
  assistants) can use the same `command`/`args` shape as Claude Desktop.

## Manual smoke test

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rawmate_uuid","arguments":{}}}' \
  | rawmate mcp
```

Expect one JSON response per line on stdout; diagnostics on stderr.
