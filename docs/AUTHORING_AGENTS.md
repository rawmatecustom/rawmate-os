# Authoring RawMate Agents

An agent is a JSON manifest plus an optional system prompt — no code required.
The runtime discovers manifests under a directory, validates them, and runs
them through a shared model tool-loop.

## Minimal agent

```
agents/my-agent/
  agent.json          # the manifest (required)
  system_prompt.md    # optional, referenced via system_prompt_file
```

`agent.json`:

```json
{
  "schema_version": "0.1.0",
  "id": "acme/buyer-scout",
  "name": "Buyer Scout",
  "description": "Finds and vets suppliers for a buyer.",
  "version": "0.1.0",
  "developer": "Acme",
  "license": "Apache-2.0",
  "side": "buyer",
  "system_prompt_file": "system_prompt.md",
  "model": { "provider": "openai-compatible", "model": "gpt-4o-mini" },
  "tools": ["echo", "uuid", "emit_event", "request_approval"],
  "permissions": [],
  "events_emitted": ["company.discovered"],
  "approvals": ["send_message", "spend_money"],
  "inputs": { "message": { "type": "string" } },
  "outputs": { "answer": { "type": "string" } }
}
```

## Manifest fields

See `docs/MANIFEST_SPEC.md` for the full field-by-field reference. The short
version:

| Field | Required | Notes |
|-------|----------|-------|
| `schema_version` | yes | must be `"0.1.0"` |
| `id` | yes | stable id, e.g. `rawmate/hello-buyer` |
| `name` | yes | display name |
| `version` | yes | semver-ish string |
| `side` | yes | `buyer` \| `supplier` \| `shared` |
| `system_prompt` | no | inline prompt text |
| `system_prompt_file` | no | path relative to the manifest dir; takes precedence over `system_prompt` |
| `model` | no | `{ "provider": "<name>", "model": "<id>" }`; the model id overrides the provider default, and the provider falls back to config default when omitted |
| `tools` | no | allowlist of tool names; empty = all registered tools |
| `permissions` | no | API scopes needed for network sync (informational; not enforced locally) |
| `events_emitted` | no | event types the agent may emit; runtime-enforced per run (empty = all) |
| `approvals` | no | action names that need human approval (informational; agent must call `request_approval`) |
| `inputs` / `outputs` | no | free-form JSON-schema-ish descriptors |
| `description`, `developer`, `license` | no | metadata |

## How tools resolve

`tools` is an **allowlist of names**, resolved against the runtime's tool
registry (`AgentRuntime::tools_for`). Unknown names are silently dropped from
the model's view; calls to undeclared tools are rejected at dispatch with
`tool_not_declared`. Registered built-ins: `echo`, `uuid`, `emit_event`,
`request_approval`, `http_get`, `directory_search`, `company_profile`.

The model sees each allowed tool's name, description, and JSON Schema
parameters. Arguments arrive as a JSON object — `additionalProperties: false`
is enforced by tool schemas, and tools return `ToolError::InvalidArgs` on bad
input.

## emit_event

The agent emits structured events into the local queue (synced only when the
network is configured and the event passes validation). Required args:
`event_type` (dotted, e.g. `company.discovered`), `entity_type`, `entity_id`,
`payload`. Optional: `visibility` (`private`|`shared`|`public`, default
`private`), `license_scope` (`private`|`attributed`|`public`), `inferred`
(true = model hypothesis — can never be public), `confidence`, `source_url`
(added to evidence refs).

All envelopes are validated (`EventEnvelope::validate`): payload ≤64KB, no
inferred-public events, public requires attributed/public license, contact
entities cap at `shared` without a consent reference.

## directory_search / company_profile

Both tools read a local directory snapshot (`.json` or `.json.gz`) configured
by `[directory] snapshot_path` or `RAWMATE_DIRECTORY_SNAPSHOT`.

- `directory_search` args: `query` (required), optional `country`, `state`,
  `category`, `company_type`, `limit` (1-50, default 10), and `offset`
  (0-based pagination). Returns
  `{query, count, offset, limit, results:[...]}`.
- `company_profile` args: `key` (company id, slug, or website domain; scheme/
  www/path ignored). Returns `{found: true, company: {...},
  source: "local-directory-snapshot"}` or `{found: false, key, message}`.

If no snapshot is configured, both tools fail with a "not configured" error
rather than returning empty results. Searches are deterministic and read only
the snapshot. A company's own `verified` flag is data from the snapshot, not a
RawMate verification; never emit events for companies that did not come back
from a tool call.

## request_approval

`request_approval` blocks for a human decision before a consequential action.
Args: `action` (short name, e.g. `send_message`) and `detail` (full context).
Returns `{ "approved": bool }` — treat `false` as a hard stop. In the CLI the
gate prompts `[y/N]` on stdin; `--yes` denies everything.

## Model selection

`model.provider` must match a `[providers.<name>]` block in `rawmate.toml`.
If `model` is omitted, `model.default_provider` from config is used. Provider
`kind` is one of `openai-compatible`, `anthropic`, `google`, `ollama` — see
`rawmate.toml.example` for working blocks per provider.

## Example walkthrough: hello-buyer

`agents/examples/hello-buyer/` is the reference agent:

- `agent.json` — side `buyer`, `system_prompt_file: "system_prompt.md"`,
  provider `openai-compatible`, tools `echo`, `uuid`, `emit_event`,
  `request_approval`, declared `events_emitted` and `approvals`.
- `system_prompt.md` — instructs the model to answer concisely, demonstrate
  tools, emit `company.discovered` at `private` visibility only when the user
  describes a company, and never fabricate suppliers/prices/contacts.

Run it:

```sh
rawmate run --agent agents/examples/hello-buyer/agent.json \
  "Find me a sustainable packaging supplier in Vietnam"
```

The run is persisted to `~/.rawmate/rawmate.db` (inspect with `rawmate runs`,
`rawmate run-show <id>`, `rawmate events`).

## Custom Rust agents

Prompt agents cover most cases. For code-level control, implement
`rawmate_agent_sdk::Agent` (`manifest()` + `run(input, ctx)`) and
`rawmate_agent_sdk::Tool`, then register through `AgentRuntime` — see
`crates/rawmate-agent-sdk/src/lib.rs` and `crates/rawmate-runtime/src/lib.rs`.
The manifest format stays the language-neutral contract.
