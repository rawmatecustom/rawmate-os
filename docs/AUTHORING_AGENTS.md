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
| `permissions` | no | Capability scopes. Runtime-enforced for mapped tools: `net:fetch`, `data:read`, `data:call`, `data:enrich`, `outreach:send` — an agent that declares those tools but not the scopes is refused at run time |
| `events_emitted` | no | event types the agent may emit; runtime-enforced per run (empty = all) |
| `approvals` | no | action names that need human approval (informational; agent must call `request_approval`) |
| `inputs` / `outputs` | no | free-form JSON-schema-ish descriptors |
| `description`, `developer`, `license` | no | metadata |

## How tools resolve

`tools` is an **allowlist of names**, resolved against the runtime's tool
registry (`AgentRuntime::tools_for`). Unknown names are silently dropped from
the model's view; calls to undeclared tools are rejected at dispatch with
`tool_not_declared`. Registered built-ins: `echo`, `uuid`, `emit_event`,
`request_approval`, `http_get`, `directory_search`, `company_profile`,
`data_catalog_search`, `data_call`, `company_enrich`, `company_enrich_batch`,
`send_email`, `mail_check`, `rfq_create`, `quote_submit`, `quote_list`,
`quote_compare`, `negotiation_open`, `negotiation_evaluate`.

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

## data-provider tools and send_email

The data-provider tools spend real money and are approval-gated at the
tool level (in addition to the manifest `permissions` scopes):

- `data_catalog_search` — free endpoint discovery. Args: `query` (required),
  `limit` (1-25, default 10). Returns endpoint ids, methods, and
  `estimated_cost_usd`; requires `data:read`, no approval.
- `data_call` — paid call to one endpoint by id. Args: `endpoint_id` and
  `feature` (required), optional `params` (string-valued query params),
  `body` (JSON body → POST), `max_cost_usd`, `idempotency_key`,
  `timeout_ms`. ALWAYS requests approval (`data.call`) before any network
  traffic; denial returns `{approved:false}` with zero spend. Requires
  `data:call`.
- `company_enrich` — approval-gated 4-stage pipeline for one company
  (`company_name` required, `domain` optional; profile → decision-makers →
  email find/verify, per-job ceiling + daily cap, 48h cache). Emits one
  private `company.enriched` event per completed job — declare that type in
  `events_emitted`. Requires `data:enrich`.
- `company_enrich_batch` — same pipeline for up to 10 companies under ONE
  approval (`companies: [{name, domain?}]`). Same scope and event contract.
- `send_email` — sends one email via the user's own SMTP config. Args:
  `to`, `subject`, `body_text` (required), optional `body_html`, `cc`.
  ALWAYS approval-gated (`outreach.send_email`); emits `outreach.email_sent`
  on success — declare it in `events_emitted`. Requires `outreach:send`.

All data-provider tools fail with a "not configured" error unless the token
env var named by `[data_provider] token_env` (default `RAWMATE_DATA_TOKEN`,
legacy `TREG_TOKEN` fallback) is set; prompts should
instruct agents to relay that honestly rather than work around it.

### data-provider transport: direct vs RawMate proxy

`[data_provider] mode` selects where provider calls go:

- `mode = "direct"` (default) — calls the provider API directly with a
  member/agent token. Use this when you hold your own provider account/key.
- `mode = "rawmate"` — calls `{api_base_url}/api/v1/treg/*` on the RawMate
  server with an `rmt_` token (scopes `data:read` / `data:call`). Spend is
  billed against the RawMate dashboard wallet/top-ups; the server enforces
  balance and `daily_cap_usd` remains as client-side defense-in-depth.
  `api_base_url` falls back to `[network] api_base_url` when unset. Typical
  config:

  ```toml
  [data_provider]
  mode = "rawmate"
  token_env = "RAWMATE_TOKEN"   # rmt_ token, same one used for [network]
  # api_base_url = "https://www.rawmatecustom.com"  # optional; defaults to [network]
  ```

  Env overrides: `RAWMATE_DATA_MODE=rawmate|direct`,
  `RAWMATE_DATA_API_BASE=<url>` (legacy `RAWMATE_TREG_*` spellings still
  work as fallbacks). `rawmate doctor` reports the active mode
  and, in proxy mode, pings `/api/v1/treg/balance` for a live wallet line.

## mail_check (inbound replies)

`mail_check` polls the user's configured IMAP mailbox (`[mailbox]` in
rawmate.toml) for supplier replies — the inbound half of the outreach
loop. Args: `unseen_only` (default true), `limit` (1-50, default 20),
`since_uid` (optional), `mark_seen` (default **false** — mail is never
marked read unless the user asks). Returns uid/from/subject/date/~4k-char
body per message. Requires `mailbox:read`. When `[mailbox]` is
incomplete the tool returns a clear "not configured" error — prompts
should tell the agent to relay that and offer paste-in replies instead.
Credentials are env var NAMES (`user_env`/`pass_env`), resolved at call
time, never stored.

## quote-intake and negotiation tools

`rfq_create`, `quote_submit`, `quote_list`, `quote_compare`,
`negotiation_open`, and `negotiation_evaluate` are **local business records**
backed by the agent runtime's SQLite KV — no permission scope is required
(same convention as the directory tools), but they still pass through the
manifest `tools` allowlist, and the events they emit
(`rfq.created`, `quote.received`, `quote.compared`, `negotiation.opened`,
`negotiation.round`) must be declared in `events_emitted` or the event write
is rejected (logged, non-fatal — the tool result is still returned).

Money is **integer minor units** everywhere (`unit_price: 1250` = $12.50);
floats are rejected. Major-unit conveniences (`budget_total`, `max_total`,
proposal `total`) accept integers or decimal strings like `"1250.50"` and are
converted via the currency's minor-unit exponent. One currency per quote /
mandate / proposal — mixed currencies are rejected.

- `rfq_create` — stores an RFQ (`rfq_id` slug, `title`, `lines[]` of
  `{description, quantity, unit}`, optional budget, `delivery_location`,
  `needed_by`, `quality_notes`). Duplicate `rfq_id` is rejected unless
  `update: true`.
- `quote_submit` — normalizes one supplier reply onto an existing `rfq_id`
  (`supplier_name` required; optional domain/contact, `quote_ref`, freight,
  terms). Same `supplier_name`+`quote_ref` replaces the earlier quote.
- `quote_list` / `quote_compare` — list stored quotes / rank them against
  the RFQ budget (args can override). Ranking: within-budget first, then
  landed cost (total incl. freight), then lead time; `best_value` is the
  top rank.
- `negotiation_open` — opens a session (`session_id`, `rfq_id`,
  `supplier_name`, `mandate` with ceiling `max_total_minor`/`max_total` +
  `currency`, optional `max_lead_time_days`, `allowed_payment_terms`,
  `allowed_inco_terms`, `max_moq`).
- `negotiation_evaluate` — scores a counter-proposal against the mandate:
  returns `within_mandate`, `violations[]`, `acceptable_range`, and
  `recommendation` (`accept` inside mandate; `counter` with `counter_hint`
  when only the total is ≤15% over the ceiling; otherwise `reject`). Each
  call appends a round to the session.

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
