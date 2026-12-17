# Contributing to RawMate OS

Thanks for helping. This is an early build — expect API churn, and keep changes
small and reviewable.

## Prerequisites

- Rust stable ≥ 1.80 (`rust-version` in the workspace `Cargo.toml`)
- `cargo`, `rustfmt`, `clippy` components installed

## Build, test, lint

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --all --check          # or `cargo fmt --all` to fix
cargo clippy --workspace --all-targets -- -D warnings
```

The lint bar is strict: **clippy with `-D warnings` must be clean** before a PR
merges, and `cargo fmt` must produce no diff. CI enforces both.

## Repository layout

```
crates/
  rawmate-cli            # `rawmate` binary (init, doctor, agents, run, runs, events,
                         # directory, install, server, token, emit, sync)
  rawmate-config         # layered config + secret handling + redact_secrets()
  rawmate-models         # provider-agnostic model adapters (BYOK)
  rawmate-agent-protocol # manifest + event envelope contracts (the schema)
  rawmate-agent-sdk      # Agent/Tool/EventSink/ApprovalGate traits
  rawmate-runtime        # tool-loop execution, approvals, persistence
  rawmate-memory         # local SQLite store (runs, events, kv)
  rawmate-events         # event validation + network sync client
  rawmate-tools          # built-in tools (echo, uuid, emit_event, request_approval,
                         # http_get, directory_search, company_profile)
  rawmate-directory      # local snapshot index used by the directory tools
  rawmate-network        # reference ingest server (axum, scoped rmt_ tokens)
agents/examples/         # first-party example agents (hello-buyer, buyer-discovery,
                         # supplier-discovery, demand-analyst, supplier-outreach-drafter)
docs/                    # specs and authoring guides
rawmate.toml.example     # starter config
```

Tests live inline in each crate (`#[cfg(test)]` modules) and in
`crates/*/tests/` for integration/e2e (CLI e2e, ingest, directory tools,
sync identity). There is no top-level `tests/` directory.

Dependency direction is one-way: `cli → runtime, network, memory, config,
directory, events, tools, models, protocol, sdk`; `runtime → memory, models,
events, protocol, sdk, config`; `tools → directory`; `events → protocol/config`.
Lower crates must not depend on higher ones. Keep it that way — put shared
contracts in `rawmate-agent-protocol` or `rawmate-agent-sdk`, not in `runtime`.

## Pull request expectations

- One concern per PR. Manifest schema changes, runtime changes, and new tools are
  separate PRs.
- Update docs when behavior changes: `README.md`, `docs/MANIFEST_SPEC.md`,
  `docs/AUTHORING_AGENTS.md`, or `SECURITY.md` as applicable.
- New events or tools: extend the protocol/tools crates with tests — the
  event envelope validation rules (payload ≤64KB, no inferred-public, contact
  visibility caps) must stay enforced in `EventEnvelope::validate`.
- Never commit secrets, real API keys, or tokens. Config uses `key_env`
  indirection only — see `SECURITY.md`.
- Tests for new code are expected; `cargo test --workspace` must pass.

## Adding a model provider adapter

1. Add a module under `crates/rawmate-models/src/` implementing
   `ModelProvider` (`name`, `model`, `capabilities`, `chat`). Look at the
   OpenAI-compatible adapter in `lib.rs` (there is no separate
   `openai_compatible.rs` file yet) — most providers are just an
   OpenAI-compatible endpoint with a different `base_url` and no new code.
2. Register the `kind` in `build_provider` (`crates/rawmate-models/src/lib.rs`).
3. Add a default model in `default_model_for`.
4. Document the provider block in `rawmate.toml.example` and `.env.example`.
   Keys stay out of config: `key_env = "PROVIDER_API_KEY"` only.
5. Tests: at minimum a unit test for config mapping; live API tests are not
   required in CI.

## Adding a tool

1. Implement `rawmate_agent_sdk::Tool` in `crates/rawmate-tools/src/lib.rs`
   (or a new module in that crate for larger tools).
   - `name()` — stable snake_case name; this is what manifests declare.
   - `parameters()` — JSON Schema for the args object (`additionalProperties:
     false`, explicit `required`).
   - `execute()` — return `ToolError::InvalidArgs` for bad input, never panic.
2. Register it in `default_tools()` (or wherever the tool set is assembled).
3. Respect the security model (`SECURITY.md`): tools emit events only through
   `ctx.events` (validation happens in the sink), request human approval through
   `ctx.approvals` for side effects, and any network access must be allowlisted.
4. Agents opt in by name via `tools` in their manifest — the runtime rejects
   undeclared tool calls.

## Adding an agent

Prompt agents need no code: drop `agent.json` + optional `system_prompt.md`
under `agents/` — see `docs/AUTHORING_AGENTS.md` and the examples.
Custom Rust agents implement `rawmate_agent_sdk::Agent`; the CLI currently runs
prompt manifests only, so expose a runtime entry point (there is no
`AgentRuntime::run_agent` yet) before adding that path.
