# RawMate OS — Agent Guide

Open-source, BYOK-powered local AI agent runtime for commerce. Anyone clones
this repo, self-hosts, plugs in their own model provider keys, and runs buyer/
supplier agents. RawMate never pays user inference and never sees their keys.

**Source of truth for architecture: `docs/` (Phase-0 audit + specs). This file
is the operational quick reference — keep it in sync when conventions move.**

## Golden rules (from the spec — do not violate)

- **BYOK**: all inference goes through user-configured providers. Never add
  code that calls a RawMate-hosted model on the user's behalf.
- **No fabrication**: agents must never invent supplier names, prices,
  certifications, contact details, or buying intent. Example agent system
  prompts encode this — keep it that way.
- **Secrets**: API keys live ONLY in env vars named by `key_env`/`token_env`
  config fields. Never store, log, or serialize key values. `redact_secrets()`
  (rawmate-config) is applied to event payloads before persistence — extend
  its use, don't bypass it.
- **Honest capabilities**: if a tool/endpoint doesn't exist, the agent says
  so — never fake directory results. Directory tools fail loudly when no
  snapshot is configured; `http_get` is host-allowlisted.
- **Approvals**: side-effecting actions (send_message, spend_money) require
  `request_approval`. External comms are never sent without it.
- **Offline-first**: everything must work with zero network. `NullSync` is the
  default; sync only engages when `network.api_base_url` + token env are set.
- **Event integrity**: envelopes validate before persistence; `inferred`
  events can never be `public`; contact entities need `consent_reference`
  for `public`. The server re-validates everything — client validation is
  UX, not security.

## Layout

```
crates/
  rawmate-cli            # `rawmate` binary (see Commands)
  rawmate-config         # layered TOML + RAWMATE_* env; secrets via key_env only; redact_secrets()
  rawmate-models         # ModelProvider trait + adapters: openai-compatible, anthropic, google, ollama, mock
  rawmate-agent-protocol # AgentManifest + EventEnvelope v0 serde types + validation
  rawmate-agent-sdk      # Agent/Tool/ApprovalGate/EventSink traits + RunContext
  rawmate-runtime        # tool loop (bounded rounds → forced synthesis), tools + events_emitted
                         # allowlists, run timeout, approval gates, run persistence
  rawmate-memory         # local SQLite: runs (with step logs), events queue, KV
    rawmate-events         # envelope validation + HttpSync client (POST /api/v1/events) + NullSync
    rawmate-tools          # echo, uuid, emit_event, request_approval, http_get (allowlisted),
                           # directory_search, company_profile (local snapshot)
    rawmate-directory      # local directory snapshot index + `rawmate directory` search/profile
    rawmate-network        # reference ingest server (axum): scoped rmt_ tokens, ingest + dedupe
agents/examples/         # hello-buyer, buyer-discovery, supplier-discovery manifests + prompts
docs/                    # Phase-0 audit + specs (see below)
```

## Commands

```sh
cargo build --release -p rawmate-cli   # build
cargo test --workspace                 # tests (unit + e2e.rs + cli_e2e.rs + directory/sync tests)
cargo clippy --workspace --all-targets -- -D warnings   # MUST be clean
cargo fmt --all -- --check             # MUST be clean

./target/debug/rawmate init            # write starter rawmate.toml
./target/debug/rawmate doctor          # check config/providers/db/network
./target/debug/rawmate agents --dir agents   # list manifests (recursive)
./target/debug/rawmate run --agent agents/examples/hello-buyer/agent.json "task"
./target/debug/rawmate run --agent <manifest> --yes "task"   # non-interactive (deny approvals)
./target/debug/rawmate runs / run-show <id> / events / sync
./target/debug/rawmate directory --query "hvac" --country US   # local snapshot search
./target/debug/rawmate directory --profile <slug|domain|id>    # one company
./target/debug/rawmate install         # create/show local installation identity
./target/debug/rawmate emit --event-type X --entity-type Y --entity-id Z --payload '{...}'
./target/debug/rawmate server --port 8787   # reference ingest server (Phase 2b stub)
./target/debug/rawmate token --scopes events:write            # issue scoped ingest token
```

Zero-key demo: `[providers.mock] kind="mock"` + `default_provider="mock"`;
prompt containing `[tool]` triggers one echo tool call. Use a manifest that
does not pin a provider (`hello-buyer` pins `openai-compatible`, so it needs a key).

## Docs map

- `docs/CURRENT_STATE.md` — audit of the production repo (what exists server-side)
- `docs/TARGET_ARCHITECTURE.md` — two-layer design, TS-vs-Rust split
- `docs/DATA_MODEL.md` — canonical model
- `docs/EVENT_SPECIFICATION.md` — **event envelope v0 contract** (client+server must match)
- `docs/SECURITY_AND_PRIVACY.md` — controls and pre-launch checklist
- `docs/IMPLEMENTATION_ROADMAP.md` — phases
- `docs/FIRST_MILESTONE_PLAN.md` — Phase 1 plan (complete)
- `docs/AUTHORING_AGENTS.md` — how to write agent manifests
- `docs/MANIFEST_SPEC.md` — manifest schema v0.1 reference
- `CONTRIBUTING.md`, `SECURITY.md`, `README.md`, `rawmate.toml.example`, `.env.example`

## Server contract (production repo: ../procurement-cursor)

- `POST {api_base_url}/api/v1/events` — `{events:[...]}` → `{accepted,duplicates,rejected}`;
  Bearer token needs `events:write` scope; the client sends its whole pending
  set (runtime caps at 200) and the server has no batch cap; dedupe on
  `idempotency_key` per installation.
- `GET /api/v1/companies[/{slug}]` — directory search (scope `directory:read`).
- `GET /api/v1/me`, `POST/GET/DELETE /api/installations` — in progress (Phase 3).
- Migrations pending application: `20261214_agent_infrastructure.sql` and
  `20261216_network_events.sql`. There is no `20261216_installations.sql` yet;
  installations/heartbeats are still unbuilt.

## Known gaps / honest limitations (don't claim otherwise)

- `permissions` and `approvals` manifest fields are declarative only;
  `tools` and `events_emitted` are runtime-enforced; run timeout is enforced
  via `runtime.run_timeout_secs` (0 disables; default 300).
- Directory tools read a LOCAL snapshot (`[directory] snapshot_path` or
  `RAWMATE_DIRECTORY_SNAPSHOT`) — they never hit the network; the live
  `/api/v1/companies` API is not yet wired as agent tools.
- `rawmate server`/`token` are a local reference ingest stub for Phase 2b
  testing, not the production endpoint.
- No WASM sandbox, no workflow DSL, no streaming UI, no vector memory.
- `emit_event` provenance methods are limited (UserInput/Inference).
- Per-provider quirks: Anthropic/Google adapters are best-effort;
  OpenAI-compatible is the reference path; `mock` is deterministic offline.

## Conventions

- Edition 2021, rust-version 1.80. Workspace deps in root Cargo.toml.
- Errors: `thiserror` enums per crate boundary, `anyhow` inside crates.
- Async: `async_trait` for traits, tokio runtime.
- Tests live inline (`#[cfg(test)]`) or `tests/` for integration;
  scripted/mock providers — never hit real APIs in tests.
- When you change behavior, update README/docs AND this file if conventions move.
