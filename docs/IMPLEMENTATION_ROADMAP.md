# IMPLEMENTATION_ROADMAP.md — phased plan for the agent network

Phase 0 deliverable. Reconciles spec Part 18 with verified current state.
Each phase lists: objective, what exists, work items, acceptance criteria,
risks. Phases are gates — do not start N+1 until N's criteria pass.

> **Status as of 2026-12-16:** this is the original plan, not a status board.
> The repo has moved past several phases. Use the status map below before
> treating the phases as a work queue; `AGENTS-worklog.md` is the more current
> running record.

---

## Status (2026-12-16, verified against the tree)

- **Pre-flight** — P0.1 not done for the production repo: the Dec-5 pivot is
  still uncommitted (550 changed paths as of 2026-12-16); the OS repo itself
  is clean. P0.2 not done: `20261214_agent_infrastructure.sql` and
  `20261216_network_events.sql` exist but are unapplied (SECURITY.md,
  CURRENT_STATE.md). P0.3 not recorded. P0.4 partial: workspace, LICENSE,
  README and CI exist; no git remote/public host yet.
- **Phase 1** — done in substance: 11-crate workspace, BYOK adapters, CLI,
  SQLite runs/events/KV, CI, Dockerfile/compose. Verified: 91 tests pass, fmt
  and clippy clean, `doctor` and a zero-key mock run work, and the CLI directory
  query works with the local snapshot. Not verified: Docker build, live-provider
  run. Deviations: rusqlite not sqlx; no `logs` command; repo not public.
- **Phase 2** — partial. Local installation ID and reference ingest server with
  scoped hashed tokens, dedupe, `/api/v1/me`, heartbeat stub, rate limiting, a
  persistence seam, and redaction. Missing: production register/revoke endpoints
  and applied migrations.
- **Phase 3** — partial. Event envelope, local queue, `emit_event`, reference
  ingest, and redaction at persistence boundaries work; the runtime emits
  `agent.run.started/completed/failed` lifecycle events. Missing:
  `network_events` table/tenant enforcement, identity/contact tables,
  contribution queue, and applied migration.
- **Phase 4** — not started in this repo. The TS enrichment pipeline exists,
  but there is no agent-facing gateway or margin ledger here.
- **Phase 5** — core done: manifest loader/validator, 7 built-in tools, tool
  loop, run persistence, `request_approval`, and lifecycle events. Missing:
  workflow engine (the crate is still a skeleton), snapshot download, and
  manifest-driven hard approval gates (approvals are informational; the tool
  must be called). Live OpenAI run not verified.
- **Phase 6** — manifests and directory tools done (`hello-buyer`,
  `buyer-discovery`, `supplier-discovery`, `demand-analyst`,
  `supplier-outreach-drafter`). Acceptance not met: only local snapshot and
  scripted/mock e2e; no live-directory end-to-end run.
- **Phase 7** — matching implemented as a library (hard filters, weighted
  scoring, `MatchExplanation`, paging); not wired into directory/CLI yet.
- **Phases 8–11** — not started: commercial/order tables, aggregation, or
  agent registry/compatibility suite.
- **Cross-cutting** — OSS readiness partial (LICENSE/README/CI; no public
  remote, gitleaks/NOTICE not verified). SEO recovery is work on the TS product,
  not this repo. Docs debt remains (this roadmap, FIRST_MILESTONE annotated,
  CURRENT_STATE describes the TS repo).

The preamble's gate rule is not being followed literally: Phase 2/3 stubs and
Phase 6 directory tools landed before Phase 1 Docker/live acceptance and before
P0.2.

---

## Pre-flight (blocking, ~days not weeks)

| # | Item | Why |
|---|---|---|
| P0.1 | Commit the working tree in reviewable slices | 555-file uncommitted pivot is the biggest risk |
| P0.2 | Apply `20261214_agent_infrastructure.sql` to Supabase | Unblocks all agent routes |
| P0.3 | Owner decisions (TARGET_ARCHITECTURE §8): license, repo name, directory-data licensing for OSS, hosted-agent billing, treg terms | Everything downstream depends on these |
| P0.4 | Create the new public repo skeleton (Cargo workspace, LICENSE, README, CI) | Phase 1 target |

---

## Phase 1 — Rust foundation (new repo)

**Objective:** a compilable, tested, installable `rawmate` CLI skeleton with BYOK
model layer — no network features yet.

Work items:
- Cargo workspace: `rawmate-cli`, `rawmate-config`, `rawmate-models`,
  `rawmate-runtime` (minimal), `rawmate-agent-protocol`, `rawmate-events` (local
  queue), `rawmate-memory` (SQLite via sqlx), `rawmate-agent-sdk`.
- Model adapters: OpenAI-compatible (covers Groq/OpenCode/local Ollama),
  Anthropic, Google. Capability detection (tools/streaming/structured output).
  BYOK config: env > `~/.rawmate/config.toml` > manifest override.
- CLI: `rawmate init`, `rawmate doctor`, `rawmate run <agent>`, `rawmate logs`.
- Local event log + run records in SQLite.
- CI: `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`,
  `cargo build --release`; cargo-audit optional.
- Dockerfile + docker-compose for one-command run.

Acceptance: fresh machine → `cargo install`/compose → `rawmate doctor` → run a
hello-world agent against a local/mock model → run record in SQLite. No RawMate
connectivity required.

Risks: sqlx compile-time query macros need either a live DB at build or
`sqlx::query` dynamic — prefer dynamic queries + runtime-checked migrations to
keep OSS builds hermetic.

## Phase 2 — Auth & network identity (this repo + migration)

**Objective:** local installs can register and authenticate to central APIs.

Work items:
- New migration: `installations`, `install_tokens` (or extend api_tokens with
  `installation_id` — decide), `events:write` + `demand:*` scopes in
  `API_SCOPES`.
- `POST /api/v1/installations/register` (user session or bootstrap token),
  `POST /api/v1/installations/heartbeat`, token revoke.
- Rate limiting (Upstash or Workers-native) on agent routes; fail-closed quota
  for write scopes.
- Apply pending migration; verify `/api/agents*` returns real data.

Acceptance: CLI `rawmate login` → install token minted → `GET /api/v1/companies`
authenticates as that install → quota/scope enforced → revoke kills access.
Tenant isolation test: user A's token cannot read user B's agent runs.

## Phase 3 — Canonical data & event foundation

**Objective:** agents can publish structured events; first-class entities begin.

Work items:
- `network_events` table + `POST /api/v1/events` (batch, idempotent,
  visibility-enforced) per EVENT_SPECIFICATION.
- `company_identities` mapping table; reconcile US vs global directory keys.
- `people`/`contact_points`/`contact_suppressions` populated from enrichment
  job completion (lazy upsert).
- Local runtime: event emission for the v0 taxonomy subset
  (`agent.run.*`, `company.discovered`, `supplier.discovered`,
  `contact.discovered`, `demand.created`[inferred flag]).
- Contribution review queue projection for public-bound events.

Acceptance: test agent emits `company.discovered` + `demand.created` events →
stored with tenant/provenance/visibility → private event invisible to other
tenants → inferred demand never surfaces as confirmed.

## Phase 4 — Enrichment revenue engine (consolidation, not rewrite)

**Objective:** provider-independent gateway interface over the existing treg
pipeline; margin/cost ledger.

Work items:
- `lib/enrichment/gateway.ts` interface: `resolveCompany → findDecisionMakers
  → findEmails → verifyEmails → normalize`; treg adapter implements it;
  scraper fallback stays a provider.
- Enrichment jobs expose a machine API for agents: `POST /api/v1/enrich/requests`
  (enrich:write) → returns payment requirement → existing payment flow →
  `GET /api/v1/enrich/jobs/{id}` polling or webhook.
- Cost ledger: join `treg_usage.cost_micro` to `payment_orders.amount_minor` →
  margin report (admin).
- Per-provider licensing flags in config (cache/redistribute/share).

Acceptance: authenticated agent requests enrichment for a company → gets
payment link → pays → job completes → agent polls result → usage + margin
rows correct. Failed job → documented refund path.

**Implemented (domain only):** `crates/rawmate-domain/src/enrichment.rs`
provides the provider-independent gateway contract, budget/idempotency,
partial-vs-failed semantics, cost/margin ledger, and redaction boundary with
12 tests. Production payment wiring, job API, and ledger settlement are not
started.

## Phase 5 — Local Rust agent runtime (the core build)

**Objective:** BYOK agents run locally, use tools, emit events, request human
approval.

Work items:
- Manifest loader + validator (`rawmate-agent-protocol`), agent registry.
- Tool executor: built-in tools — `directory_search`, `company_profile`
  (REST or local snapshot), `submit_contribution`/`emit_event` (queued),
  `request_enrichment` (returns payment URL), `request_approval`.
- Workflow engine: sequential/parallel steps, handoffs, timeouts, retries,
  cancellation, persistent state (resume after restart).
- Approval checkpoints for consequential actions (send outreach, spend,
  accept terms) — hard gate, not prompt-level.
- Snapshot download: public endpoint serving directory snapshot (decide
  tier/scope — licensing question P0.3).
- `docker-compose.yml`: runtime + optional local model (Ollama) profile.

Acceptance: user installs, sets `OPENAI_API_KEY` (or any compatible), runs the
first-party `supplier_discovery` agent: "find HVAC suppliers in Texas" →
structured shortlist with evidence → events queued/emitted → zero RawMate
inference cost.

## Phase 6 — First buyer & supplier agents (local manifests)

Port the live archetypes to local agent manifests; implement the tools they
declare. Buyer: need-understanding → spec → product/supplier discovery →
company research → verification. Supplier: catalogue → market discovery →
buyer discovery → decision-maker finder → enrichment → lead qualification.

Acceptance: real end-to-end runs against live directory data producing
structured, evidence-backed results; `pending_workflow` capabilities stay
gated until Phase 8.

## Phase 7 — Matching & intelligence

`rawmate-matching` crate: deterministic filters (vertical/state/tier/products)
before embedding similarity; explainable match output (matched/missing
criteria, verified vs inferred). Consume `us_pools` + new product intel.

## Phase 8 — Commercial workflows (agent-native rebuild)

New tenant-scoped tables: requirements, rfqs, quotations, negotiation_sessions,
price_observations, purchase_orders. Agents draft; humans approve; counterparty
visibility scoped. This is the spec's Part 13 — the largest single build after
the runtime. Reuse outreach email infra (`lib/outreach/email.ts`, Resend/SMTP)
for delivery with approval gates + suppression checks.

**Implemented (domain only):** `crates/rawmate-domain/src/commercial.rs`
provides quote/RFQ matching, negotiation transitions/approval, award state
machinery, visibility caps, deterministic simulator, and 41 tests. Tenant
tables, HTTP routes, email delivery, and production approvals are not started.

## Phase 9 — Order & fulfilment

POs, samples, production tracking, inspection, shipment tracking, supplier
performance, reorder. Integrate logistics only when a real carrier need exists
(env hooks already exist).

**Implemented (domain only):** `crates/rawmate-domain/src/orders.rs` provides
order/sample/production/shipment/return state machines, allocation and
reconciliation, supplier metrics, a simulator, and 16 tests. Production app,
carrier integration, and logistics services are not started.

## Phase 10 — Shared intelligence network

Aggregated, permissioned insights: demand patterns, supplier response times,
price bands. Privacy review per event class before any aggregation ships.

**Implemented (domain only):** `crates/rawmate-domain/src/intelligence.rs`
provides aggregation/suppression, epsilon/budget accounting, idempotency,
private/consentless handling, conflicts, and an aggregation simulator with
29 tests. Production network tables, privacy review, and serving paths are not
started.

## Phase 11 — Community ecosystem

Agent registry (public listings of manifest+hash), SDK polish, examples,
compatibility tests, third-party agent docs. No marketplace until contracts
are stable (spec Part 16).

---

## Cross-cutting workstreams (parallel, low-risk)

- **SEO recovery** (independent of pivot): GSC manual-actions check, sitemap
  diet (~400k URLs likely hurting), WAF rules vs scraper fleet, GA4 bot
  filtering. Owner-approved actions only.
- **OSS readiness** for THIS repo if it ever goes public: LICENSE, README
  rewrite, gitleaks, NOTICE files. The *new* repo is public from day one.
- **Docs debt**: DATABASE.md/POLICIES.md/WORKFLOWS.md/BUSINESS_RULES.md are
  procurement-era stale — rewrite for the data+agent product.
