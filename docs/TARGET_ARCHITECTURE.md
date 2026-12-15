# TARGET_ARCHITECTURE.md — RawMate Agent Network

Phase 0 deliverable. Defines the target two-layer architecture and — critically —
what stays TypeScript, what becomes Rust, and how the pieces connect. Based on the
master spec (Part 3) reconciled against the real repository (see CURRENT_STATE.md).

---

## 1. The two layers

### Layer A — Local open-source agent environment (Rust)

Runs on the user's machine/VPS/container. **No RawMate account required for basic
functionality.** Contents:

- `rawmate` CLI (Clap) — install, configure, run agents, inspect runs.
- Agent runtime (Tokio): manifest loading, task execution, tool loop, timeouts,
  retries, cancellation, persistent task state (SQLite), human-approval checkpoints.
- Model-provider abstraction: OpenAI-compatible, Anthropic-compatible, Google,
  local/self-hosted endpoints. BYOK — keys live in local config/secret store,
  never transmitted to RawMate central services.
- Tool adapters: directory search (public API or local snapshot), contribution
  submission, enrichment request (paid path goes through central), user-defined tools.
- Local event queue + append-only local event log; sync to central only for
  explicitly shared events.
- Agent manifest spec (versioned JSON) + SDK for third-party agents.

### Layer B — Official RawMate network (existing platform, extended)

The central services users connect to **when they choose to**:

- Auth (Supabase Auth — existing), tenants, installations, agent registry,
  scoped API credentials (`api_tokens`, `rmt_` — existing, needs migration applied).
- Company/contact/product/supplier/demand intelligence (existing D1 directory +
  Supabase enrichment records + new canonical tables where justified).
- Enrichment gateway (existing treg pipeline — first revenue engine).
- Event ingestion, permissioned sharing, usage metering (`api_usage` — existing),
  billing (existing payments/wallet).
- Matching engine (new).

**Hard rule (spec 2.3):** an open-source fork can remove login; RawMate protects
only what *it* operates. All Layer B endpoints stay server-side authenticated.

---

## 2. What stays TypeScript vs what becomes Rust

The spec mandates Rust-first for *new core platform components*, but also says
preserve working functionality and don't rewrite for its own sake. Reconciled:

| Component | Language | Rationale |
|---|---|---|
| Next.js website, directory pages, SEO, sitemaps | **TypeScript (unchanged)** | Working, indexed, Cloudflare-tuned. Never rewrite. |
| Payments (Stripe/Cashfree/wallet), enrichment orchestration, treg client | **TypeScript (unchanged for now)** | Live revenue path; money movement needs contract tests before any port. Rust `rawmate-core` already has pricing rules ported — keep as parity reference, do NOT cut over. |
| Auth, token mint/verify, quota, usage ledger routes | **TypeScript (existing)** | Already built (`lib/apiAuth.ts`, `lib/apiTokens.ts`, `lib/apiUsage.ts`). Reuse; the migration just needs applying. |
| MCP endpoint, `/api/v1` REST | **TypeScript (existing)** | Working agent surface; extend endpoints, don't port. |
| Built-in persona agent runner (`lib/agents/*`) | **TypeScript (hosted)** | This is the *hosted* agent product (RawMate pays inference — see §4). Keep as the managed offering; it is NOT the BYOK local runtime. |
| **Local agent runtime, CLI, model adapters, agent SDK, tool executor, local memory/event bus** | **Rust (new)** | Core of the OSS repo. This is where BYOK lives. |
| **Agent manifest/protocol contracts** | **Rust reference impl + JSON spec** | Language-independent contract; Rust is reference, not restriction. |
| Matching engine | **Rust (new, later)** | Deterministic filtering + ranking is CPU-bound and portable; start as a library crate usable by both local runtime and (later) a central service. |
| Central event ingestion / canonical intelligence store | **TypeScript first, Rust later if needed** | Existing Supabase + Workers ingest is sufficient at current scale. Revisit only if event volume demands it. |
| Canonical data model (companies/people/products/demand) | **Postgres (Supabase) + D1 (directory read model)** | See DATA_MODEL.md — do NOT duplicate the 613k/13M-row directory into Postgres. |

**Explicit non-goals for Phase 1+:** porting the Next.js app to Rust, replacing
Supabase auth, moving payments to Rust, rewriting the directory readers.

---

## 3. Repository topology

Per owner direction, the OSS agent network is a **separate repository**. Proposed:

```
rawmate-network/            (NEW public repo — the OSS deliverable)
  Cargo.toml                (workspace root)
  crates/
    rawmate-cli/            # `rawmate` binary: init, config, run, logs, doctor
    rawmate-runtime/        # orchestration: tasks, workflows, approvals, recovery
    rawmate-agent-sdk/      # manifest types, trait Agent, testing helpers
    rawmate-agent-protocol/ # wire formats: manifests, events, tool contracts
    rawmate-models/         # provider adapters (OpenAI-compat, Anthropic, Google, local)
    rawmate-tools/          # built-in tool adapters (directory, contributions, enrich-req)
    rawmate-memory/         # local memory + entity cache (SQLite via sqlx)
    rawmate-events/         # local event queue, schema validation, sync client
    rawmate-config/         # layered config (file/env/flags), secret handling
    rawmate-matching/       # deterministic match/rank library (Phase 7+)
  agents/                   # first-party agent definitions (manifest + prompts)
    buyer/ supplier/ shared/
  examples/                 # minimal community agent + tutorial
  docs/                     # architecture, agent-authoring, security
  docker-compose.yml        # one-command local stack
  LICENSE, README.md, SECURITY.md

procurement-cursor/         (THIS repo — stays the production control plane)
  app/, components/, lib/, rust/ (pricing-parity slice only)
  docs/phase-0/*.md         # this audit (source of truth for the split)
```

The existing `rust/` workspace in this repo is **not** moved — it remains the
pricing-parity experiment. The new repo starts fresh with the real crate layout.
`rawmate-core` pricing logic can be copied over as a starting point for shared
domain rules (it is UNLICENSED today — relicensing decision needed, see
SECURITY_AND_PRIVACY / open questions).

---

## 4. BYOK and the inference-cost boundary

Two distinct execution modes must coexist — this is the subtlest part of the
architecture:

1. **Hosted persona agents** (`/agents` page, `lib/agents/runner.ts`): RawMate
   runs the tool loop server-side on Workers using RawMate's own LLM keys
   (GROQ/OPENCODE). This is a *managed service* — inference cost is RawMate's,
   recoverable via plan/quota/billing later. Keep, meter via `agent_runs` +
   `api_usage`. Do not pretend this is BYOK.

2. **Local BYOK agents** (new Rust runtime): user's own keys, user's own
   inference bill, user's own machine. RawMate is only a *data/tool/network*
   provider. Local runtime must be fully useful with zero RawMate connectivity
   (directory snapshot download or public API for reads; contributions queue
   locally until connected).

Config precedence in the local runtime: env vars > `~/.rawmate/config.toml` >
per-agent manifest overrides. Keys never leave the machine; the sync client sends
only events/contributions, never credentials. Telemetry is opt-in and redacted.

---

## 5. How Rust connects to the existing platform

```
┌─ user's machine ──────────────────┐         ┌─ RawMate control plane ─────────┐
│ rawmate CLI / runtime (Rust)      │  HTTPS  │ Next.js on Cloudflare Workers     │
│  ├─ model adapters (BYOK)         │ ──────► │  ├─ /api/v1/*  (REST, rmt_ token) │
│  ├─ tool executor                 │ Bearer  │  ├─ /api/mcp   (JSON-RPC)         │
│  ├─ local SQLite memory/events    │         │  ├─ /api/agents/* (registry, runs)│
│  └─ sync client (events out)      │ ◄────── │  ├─ /api/payments/* (enrich gate) │
└───────────────────────────────────┘         │  └─ Supabase (auth, intel tables) │
                                              │  D1 rawmate-directory (613k US + │
                                              │     global directory read model) │
                                              └──────────────────────────────────┘
```

- **Reads:** local agents call `/api/v1/companies*` and `/api/mcp` with `rmt_`
  tokens (scopes enforced server-side). For offline/air-gapped use, ship a
  downloadable directory snapshot (the KV snapshot format already exists —
  `DIRECTORY_SNAPSHOT` blob; a public export endpoint or R2 object can serve it).
- **Writes:** contributions/events POST to a new `/api/v1/events` ingestion
  endpoint (Phase 3), authenticated by installation token; validated against the
  event schema, idempotent on `idempotency_key`, visibility-classified.
- **Enrichment:** agent requests enrichment → central returns a payment
  requirement → user pays (existing Stripe/Cashfree/wallet) → job runs → results
  returned to agent. The Rust side never sees treg credentials; it sees only the
  job API. `enrich:write` scope already reserved in `API_SCOPES`.
- **No new infra for Phase 1–2:** everything above runs on existing Workers +
  Supabase + D1. Postgres-for-central-intelligence is deferred until event volume
  or relational complexity justifies it (see DATA_MODEL.md).

---

## 6. Agent manifest contract (v1 sketch)

Versioned JSON, validated by `rawmate-agent-protocol`. Required fields per spec
5.4: `id`, `name`, `description`, `version`, `developer`, `license`, `side`
(buyer|supplier|shared), `inputs`, `outputs`, `required_tools`, `permissions`
(scopes subset of API_SCOPES), `model` (provider+model or "user default"),
`memory`, `data_access`, `events_emitted`, `approvals` (consequential actions),
`resources`, `retry`, `error_handling`. The existing `AgentArchetype` TS type
(`lib/agents/archetypes.ts`) is the seed for the buyer/supplier persona catalog —
port its fields, don't fork the concept.

First-party agents ship as manifest+prompt bundles in `agents/`; third parties
can implement the same contract in any language against the JSON-RPC/REST surface.

---

## 7. Phasing reality-check vs spec Part 18

| Spec phase | Status today | Delta |
|---|---|---|
| 0 Audit | **This document set** | done on approval |
| 1 Rust foundation | `rust/` has 2 crates (pricing port + axum preview), untracked, UNLICENSED | new repo workspace; reuse crate patterns, not the code blindly |
| 2 Auth/network identity | **~60% exists**: `agents`, `api_tokens`, `api_usage`, scope clamp, `/api/agents/*`, `/api/v1`, `/api/developers/keys` — migration unapplied | apply migration; add installations table + installation tokens; tenant = user_id today |
| 3 Canonical data + events | `intelligence_contributions` table + 2 write tools exist; no event schema/ingestion | event spec + `/api/v1/events` + visibility policy |
| 4 Enrichment revenue | **Exists in TS**: full treg pipeline, payments, wallet, bundles | consolidate behind provider-adapter interface; add cost/margin ledger fields |
| 5 Local runtime | nothing | the big build — CLI, runtime, BYOK adapters, SQLite |
| 6 First agents | hosted archetypes exist (11 personas, 4 tools); buyer/supplier discovery is live-capable | port discovery archetypes to local manifests; add real tools |
| 7 Matching | nothing (us_pools is a primitive similar-supplier pool) | Rust matching lib |
| 8–9 Commercial workflows | deleted in Dec-5 pivot; `pending_workflow` archetypes stubbed | rebuild agent-native, tenant-isolated |
| 10 Shared intelligence | contributions pending-review only | aggregation + provenance pipeline |
| 11 Ecosystem | developers pages + keys exist | SDK, registry, docs |

---

## 8. Open questions for owner sign-off

1. **License:** spec says evaluate. Recommendation: Apache-2.0 for the new repo
   (permits commercial forks, patent grant, matches "open-source business
   infrastructure" goal). Existing `rust/` is UNLICENSED — relicensing needed if
   code is copied.
2. **Repo name/visibility:** confirm new repo name (e.g. `rawmate-network`) and
   that this repo stays private until the OSS-readiness audit items land
   (LICENSE, README rewrite, gitleaks).
3. **Directory data licensing for OSS:** the 13M-row US dataset derives from
   public sources (SOS registries, SAM.gov) but enrichment outputs (emails) are
   paid. Decide what the local runtime may bundle: full snapshot? tier-2 only?
   API-only? This is a legal/product decision, not just technical.
4. **Supabase as control-plane DB:** spec says "do not introduce Supabase as the
   default backend" — but auth/payments/intel already live there. Proposal:
   Supabase remains the control-plane store (it IS the existing backend); the
   *directory* stays D1. Flagging explicitly so the spec's intent (don't rebuild
   working infra) is honored.
5. **Hosted agents billing:** hosted persona runs currently cost RawMate real
   LLM spend with no charge. Before Phase 6 promotion, decide: free tier quota,
   wallet-metered, or plan-gated.
