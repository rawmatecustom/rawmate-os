# RawMate OS — Roadmap

The full phase plan lives in [`docs/IMPLEMENTATION_ROADMAP.md`](docs/IMPLEMENTATION_ROADMAP.md).
This file is the at-a-glance status board — update it when a phase's state changes.

Status legend: ✅ done · 🟡 partial · ❌ not started · ⛔ blocked

## Phases

| Phase | Scope | Status |
|---|---|---|
| **0 — Audit** | Phase-0 docs: current state, target architecture, data model, event spec, security, roadmap | ✅ Done (in `docs/`) |
| **1 — Rust foundation** | Cargo workspace, BYOK model adapters (openai-compatible, anthropic, google, ollama, mock), CLI, SQLite memory, CI, Dockerfile | ✅ Done — Docker build and live-provider run not yet verified |
| **2 — Auth & network identity** | Installation identity, scoped `rmt_` tokens, reference ingest server (`rawmate server`/`token`), sync stamping | 🟡 Partial — reference server has `/api/v1/me`, heartbeat stub, rate limiting, and a persistence seam; production install/revoke endpoints and migrations pending |
| **3 — Canonical data & events** | Event envelope v0, local queue, `POST /api/v1/events` client contract, `network_events` ingestion server-side | 🟡 Partial — client + validator + migration built; events are redacted at persistence boundaries and run lifecycle events are emitted; server migration unapplied |
| **4 — Enrichment revenue engine** | Provider-independent enrichment gateway over the existing treg pipeline, agent-facing enrich API, margin ledger | 🟡 Design + mock prototype (not wired; not production-ready) |
| **5 — Local agent runtime** | Manifest loader/validator, tool loop, tool + `events_emitted` allowlists, run timeout, approval gates, run persistence | 🟡 Core done; workflow engine v1 + CLI commands implemented (validate/run/status/resume/cancel); `agent_run` executes through the runtime with a mock provider for deterministic tests (missing agent/provider fail with a clear class, never a fake output); approvals are interactive (`--yes` denies all); the JSON store is redacted/0600; snapshot download/hard approval gates pending |
| **6 — First buyer & supplier agents** | Agent manifests + directory tools (`directory_search`, `company_profile` over local snapshot) | 🟡 Manifests done (five original agents); live-directory acceptance harness added (55 tool/download checks plus a 30-check runtime script); production/live-provider e2e not met |
| **7 — Matching & intelligence** | `rawmate-matching` crate: deterministic filters + explainable matches | 🟡 Implemented and wired into `rawmate-directory` (rank/rank_page/rank_semantic, 9 new tests); CLI `matching rank` implemented with paging/exclusions/JSON output |
| **8 — Commercial workflows** | Agent-native requirements/RFQ/quotation/negotiation tables; humans approve, agents draft | 🟡 Design + mock example (prompt-level, not implemented) |
| **9 — Order & fulfilment** | POs, samples, production/shipment tracking, supplier performance | 🟡 Design + mock example (prompt-level, not implemented) |
| **10 — Shared intelligence network** | Permissioned aggregation: demand patterns, response times, price bands | 🟡 Design + mock example (prompt-level, not implemented) |
| **11 — Community ecosystem** | Public agent registry, SDK polish, examples, compatibility tests | 🟡 SDK compat/registry/examples added (14 SDK tests before Phase 8/10 manifest tests); public marketplace not started |

## Fleet integration (2026-12-18)

- Integrated: matching implementation; network `/me`, heartbeat stub, rate
  limiting, persistence seam, and redaction; memory/runtime/CLI redaction plus
  run lifecycle events; SDK/config/model/directory helpers; Docker packaging;
  two new example agents.
- Gates: 136 tests pass, fmt clean, clippy clean with `-D warnings`, release
  CLI build passes. Docker build not run (no Docker daemon).
- Added workflow engine v1 (commit `8a2f96f`; 14 tests) and the
  matching/directory facade (`0d53265`; 9 rank tests plus facade tests).
- CLI workflow/matching commands are committed (`880d027`; 136 tests), and
  workflow runs are redacted with 0700/0600 permissions on disk (`9f98878`).
- Remaining: an `agent_run` runner, interactive workflow approvals, production
  push/migration application, and live-provider/directory e2e.

## Critical path (as of latest update)

```
agent_run runner + interactive approvals → production pivot branch commits
(local, unpushed) → apply Supabase migrations to staging/production after a
backup and verification → issue events:write token → real event sync →
Phase 3 completes → Phase 4 enrichment design/mock (implementation next)
→ live-provider/directory e2e.
```

## Cross-cutting

- **Offline-first**: every feature must work with `NullSync` and no network.
- **BYOK**: never add code that calls a RawMate-hosted model for the user.
- **Honest capabilities**: unimplemented tools/endpoints fail loudly — never fake results.
- **Docs**: when behavior changes, update this file, `AGENTS.md`, and the relevant doc in `docs/`.
