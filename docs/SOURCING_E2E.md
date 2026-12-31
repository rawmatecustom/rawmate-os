# Sourcing E2E — deterministic offline proof of the buyer-sourcing chain

`crates/rawmate-cli/tests/sourcing_e2e.rs` proves the whole sourcing process
works end-to-end with **zero external network**: every dependency is a mock
server on `127.0.0.1` with an ephemeral port.

## What it proves

The test drives the exact tool sequence the `buyer-sourcing` agent performs,
through the real `default_tools` registry (not tool mocks):

1. `directory_search` — local snapshot fixture (3 hotel-soap suppliers).
2. `data_catalog_search` — mock data-provider catalog returns
   people/web/company endpoints with cost estimates.
3. `data_call` — paid catalog probe; approval-gated, cost recorded.
4. `company_enrich_batch` — two companies through the real 4-stage pipeline
   (company enrich → employee-finder → email find → email verify), emitting
   `company.enriched` events into `Memory` and accumulating the
   `treg:spend:{date}:{customer}` ledger.
5. `send_email` — approval-gated SMTP send through `lettre` to a mock SMTP
   server; asserts the captured DATA payload contains recipient, subject,
   and a body marker; emits `outreach.email_sent`.

A `RecordingGate` asserts the approval channel saw `data.call`,
`data.enrich_batch` (detail lists both companies + worst-case spend), and
`outreach.send_email` (detail contains recipient + subject).

A second test (`denied_approvals_block_all_spend_and_send`) runs the same
chain under a denying gate: every gated tool returns `{approved:false}` and
both mock servers record **zero** new requests — no `/call/*`, no balance
reads, no SMTP sessions, no events, no spend.

## Mock servers

- **data provider (axum mock)**: `GET /catalog/search`, `GET /orgs/{org}/balance`
  (admin-token path), `POST|GET /call/{endpoint}` for
  `treg.companies.enrich`, `blitzapi.people.employee-finder`,
  `treg.people.email.find`, `treg.people.email.verify`, `treg.web.search`.
  Every request is recorded (method, path, query, headers minus the token,
  body). Assertions cover `X-Treg-Token`, sanitized `X-Treg-Meta`
  (`customer=e2e_buyer, feature=...`), `Idempotency-Key`, and
  `X-Treg-Route-Max-Cost` ≤ daily cap.
- **SMTP (tokio TcpListener)**: minimal line-based server — `220` greeting,
  `250` to EHLO (advertises `AUTH PLAIN`)/MAIL/RCPT/NOOP/RSET, `334`/`235`
  AUTH exchange, `354`→DATA until `<CR><LF>.<CR><LF>`→`250`, `221` QUIT.
  Captures each DATA payload for content assertions. Runs with
  `security = "plain"` (`EmailSecurity::Plain` → `builder_dangerous`).

## How to run

```sh
cargo test -p rawmate-cli --test sourcing_e2e
```

Config is built programmatically (equivalent to `[data_provider]`,
`[outreach.email]`, `[directory]` in `rawmate.toml`); credentials come from
`RAWMATE_E2E_*` env vars set by the test itself.

## What's real vs mocked

Real: `TregClient` (headers, idempotency, meta sanitisation, daily-cap
clamping, spend ledger, call log, enrichment cache), all four data-provider tools,
`SmtpMailer`/`SendEmailTool` (lettre transport, approval gate, event
emission), `DirectoryIndex`/`DirectorySearchTool`, `MemoryEventSink` →
`Memory` event queue, `default_tools` assembly.

Mocked: the data-provider HTTP API and the SMTP server only. No model/LLM is
involved — the chain is deterministic tool calls, matching what a
scripted/manifest-driven run does.

## Workflow manifest

`packaging/workflows/sourcing-e2e.json` encodes the same chain as
`tool_call` steps with `{{inputs.*}}` templating and `requires_approval`
on the spend/send steps (the tools' internal approval gates fire as well).
Validate with:

```sh
rawmate workflow validate packaging/workflows/sourcing-e2e.json
```
