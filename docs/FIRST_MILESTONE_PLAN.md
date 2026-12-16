# FIRST_MILESTONE_PLAN.md — Phase 1 detail (Rust foundation)

Phase 0 deliverable. This is the concrete plan for the first build milestone in
the NEW open-source repo (`rawmate-network` — name TBD, owner decision P0.3).
Nothing here touches production routes.

---

## 1. Objective

A user on a clean machine can:

```sh
git clone <repo> && cd rawmate-network
cp .env.example .env          # add OPENAI_API_KEY (or any compatible)
docker compose up             # or: cargo run -p rawmate-cli -- run demo
docker compose exec runtime rawmate run examples/hello-buyer
```

…and get a structured agent run persisted locally — with **zero** RawMate
account, zero central connectivity, zero RawMate-paid inference.

> **As-built deviations (2026-12-16):** this plan predates the Phase 6 slice.
> The workspace uses rusqlite (not sqlx), stores step logs as JSON in `runs`
> (no `run_steps` table), implements `HttpSync` (not a stub), ships the
> directory tools, and `rawmate init` writes only `rawmate.toml` (no example
> agent). Treat this file as the original Phase-1 plan, not the current layout.

## 2. Repository layout (new repo)

```
rawmate-network/
  Cargo.toml                  # workspace
  crates/
    rawmate-cli/              # binary: init/doctor/run/logs/config
    rawmate-config/           # layered config + secret refs (never values in manifests)
    rawmate-models/           # ModelProvider trait + adapters
    rawmate-agent-protocol/   # manifest/event/tool JSON schemas (serde types + validation)
    rawmate-agent-sdk/        # Agent trait, tool trait, test harness
    rawmate-runtime/          # task scheduler, tool loop, approvals, persistence hooks
    rawmate-tools/            # built-in tools (offline-capable subset first)
    rawmate-memory/           # SQLite (sqlx, dynamic queries) — runs, events, entities
    rawmate-events/           # local event queue + envelope validation + sync client stub
  agents/
    examples/hello-buyer/     # manifest + prompt — proves the loop end-to-end
  docs/
  docker-compose.yml
  Dockerfile
  LICENSE (Apache-2.0 proposed)
  README.md, SECURITY.md, CONTRIBUTING.md
  .github/workflows/ci.yml    # fmt, clippy, test, build, cargo-deny/audit
```

## 3. Crate responsibilities (Phase 1 scope)

| Crate | Phase-1 contents | Explicitly NOT yet |
|---|---|---|
| `rawmate-config` | TOML config, env overlay, `ProviderConfig{provider, base_url, model, key_env}`; key resolution from env/keychain ref only | secret-manager integrations |
| `rawmate-models` | `ModelProvider` trait: `chat(messages, tools) -> ChatResult`; adapters: `openai_compatible` (works for OpenAI/Groq/OpenCode/Ollama/LM Studio), `anthropic`, `google`; capability flags (tools, streaming, json_mode); retry+timeout; usage tokens | provider-specific fine-tuning, batch APIs |
| `rawmate-agent-protocol` | `AgentManifest` serde struct (spec §5.4 fields), `EventEnvelope` v0, `ToolSpec`; JSON-schema export for non-Rust authors | registry/discovery |
| `rawmate-agent-sdk` | `trait Agent { manifest(); run(ctx) }`, `Tool` trait, `ToolContext` (memory, events, approvals, http), in-memory test harness | WASM sandbox (Phase 5 eval) |
| `rawmate-runtime` | load manifests → registry; `run(task)` executing tool loop (max rounds, timeout, cancel token); run records; approval request/response channel (CLI prompt for now) | distributed workers, workflows DSL, handoffs |
| `rawmate-tools` | `echo`, `http_get` (allowlisted), `emit_event` (local queue), `request_approval` | directory/enrich tools (need Phase 2–4 endpoints) |
| `rawmate-memory` | SQLite schema: `runs`, `run_steps`, `events`, `kv`; migrations embedded; WAL mode | vector search, cloud sync |
| `rawmate-events` | envelope validation, local append, `SyncClient` trait + `NullSync` impl | real `/api/v1/events` client (Phase 3) |
| `rawmate-cli` | `init` (writes config+example agent), `doctor` (checks keys/models/sqlite), `run`, `agents list`, `runs list/show`, `events tail` | login/sync commands (Phase 2) |

## 4. Key technical decisions

1. **sqlx without compile-time macros** — `sqlx::query`/`query_as` dynamic +
   runtime migrations, so `cargo build` never needs a database. (Alternative:
   `sea-orm`/`rusqlite`; sqlx chosen per spec preference — flag if build
   ergonomics suffer.)
2. **Model trait mirrors what agents need, not provider APIs** —
   `chat()` with optional tool specs; providers report `supports_tools`,
   `supports_streaming`, `supports_json_mode`. Runtime refuses downgrade
   silently: if a manifest requires tool-calling and the model lacks it →
   explicit error, not degraded behavior (spec Part 7).
3. **Secrets:** keys resolved from env vars named in config
   (`key_env = "OPENAI_API_KEY"`), never stored in config files or manifests;
   `rawmate doctor` verifies presence without printing values; event/log
   pipeline has a redaction pass for `sk-*`/`rmt_*`/JWT-shaped strings.
4. **No network calls to RawMate in Phase 1** — `SyncClient` is a trait with a
   null impl; keeps the "useful without central" guarantee testable.
5. **Edition/rust-version:** workspace `edition = "2021"` (widest compat) or
   2024 — pick one and pin `rust-version` in Cargo.toml; document MSRV.
   Existing `rust/` used edition 2024 — fine to match if toolchain is new
   enough, but 2021 maximizes contributor compatibility. **Decision: 2021.**
6. **Licensing of copied code:** `rust/crates/core` pricing rules are
   UNLICENSED — either relicense that crate (owner decision) or reimplement
   from `lib/payments/pricing.ts` spec. Prefer reimplementation with a
   parity-test fixture exported from the TS tests.

## 5. Work breakdown (ordered PRs)

1. **PR-1 repo skeleton**: workspace, CI (fmt/clippy/test), LICENSE, README,
   docker-compose (postgres NOT needed; just the runtime), hello-world bin.
2. **PR-2 config + models**: `rawmate-config`, `rawmate-models` with
   openai_compatible adapter; unit tests with mocked HTTP (wiremock or
   httpmock); `rawmate doctor`.
3. **PR-3 protocol + sdk + memory**: manifest/event serde types + validation
   tests; SDK traits; SQLite memory with migrations + tests (tempdir DB).
4. **PR-4 runtime + cli**: tool loop, run persistence, approval channel,
   `rawmate run` against `examples/hello-buyer`; integration test with a fake
   model provider (deterministic script, no network).
5. **PR-5 tools + events**: built-in tools, event queue, `events tail`;
   redaction tests.
6. **PR-6 docs**: quickstart, agent-authoring guide, security model,
   manifest spec v0.1, examples walkthrough.

Each PR: `cargo fmt`, `clippy -D warnings`, `cargo test` green; README updated;
no Phase-2+ scope creep.

## 6. Test plan

- Unit: config layering, secret redaction, provider capability detection,
  manifest validation (good/bad fixtures), event envelope validation,
  memory CRUD, retry/timeout logic.
- Integration: full `run` against `FakeProvider` (scripted tool calls) →
  assert run row, steps, events emitted, approval gate blocks until approved.
- Contract: manifest JSON schema round-trips; example manifest validates.
- Manual: `docker compose up` on a clean machine; `rawmate doctor` output;
  run with a real OpenAI-compatible key (documented as optional manual check).

## 7. Cost & ops

- Runtime cost to RawMate: **$0** (local execution, BYOK).
- CI: GitHub Actions free tier for public repo.
- Distribution: `cargo install --git` initially; crates.io publish once API
  stabilizes (names `rawmate-*` — check availability early, squat if needed).

## 8. Explicit non-goals for Phase 1

No RawMate API calls, no auth, no directory tools, no payments, no hosted
anything, no WASM, no workflow DSL, no embeddings. If a PR needs one of these,
it's the wrong PR.

## 9. What could go wrong

- **Scope creep** into tools/endpoints that don't exist yet → mitigated by
  NullSync + fake tools only.
- **Provider quirks** (tool-call formats differ) → mitigate with the
  OpenAI-compatible adapter first (de facto standard), Anthropic/Google as
  fast-follow adapters in the same PR-2 if trivial, else Phase 5.
- **Manifest format churn** → version `schema_version` from day one; treat
  0.1 as unstable, document breaking-change policy.
- **Contributor confusion** (two repos) → new repo README links back to the
  production app/docs; this repo's `docs/` holds the audit trail.
