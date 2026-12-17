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
| **4 — Enrichment revenue engine** | Provider-independent enrichment gateway over the existing treg pipeline, agent-facing enrich API, margin ledger | ❌ Not started |
| **5 — Local agent runtime** | Manifest loader/validator, tool loop, tool + `events_emitted` allowlists, run timeout, approval gates, run persistence | 🟡 Core done; workflow crate is still a skeleton (no implementation/tests); snapshot download and hard approval gates pending |
| **6 — First buyer & supplier agents** | Agent manifests + directory tools (`directory_search`, `company_profile` over local snapshot) | 🟡 Manifests done (`hello-buyer`, `buyer-discovery`, `supplier-discovery`, `demand-analyst`, `supplier-outreach-drafter`); live-directory e2e acceptance not yet met |
| **7 — Matching & intelligence** | `rawmate-matching` crate: deterministic filters + explainable matches | 🟡 Implemented as a library (filters + `MatchExplanation`); not yet wired into directory/CLI |
| **8 — Commercial workflows** | Agent-native requirements/RFQ/quotation/negotiation tables; humans approve, agents draft | ❌ Not started |
| **9 — Order & fulfilment** | POs, samples, production/shipment tracking, supplier performance | ❌ Not started |
| **10 — Shared intelligence network** | Permissioned aggregation: demand patterns, response times, price bands | ❌ Not started |
| **11 — Community ecosystem** | Public agent registry, SDK polish, examples, compatibility tests | ❌ Not started |

## Fleet integration (2026-12-18)

- Integrated: matching implementation; network `/me`, heartbeat stub, rate
  limiting, persistence seam, and redaction; memory/runtime/CLI redaction plus
  run lifecycle events; SDK/config/model/directory helpers; Docker packaging;
  two new example agents.
- Gates: 91 tests pass, fmt clean, clippy clean with `-D warnings`, release
  CLI build passes. Docker build not run (no Docker daemon).
- Open: workflow engine is still a skeleton (0 tests); matching/workflow are
  not wired into the runtime/CLI; production repo P0.1/P0.2/P0.4 blockers;
  live-provider and live-directory e2e not run.

## Critical path (as of latest update)

```
production pivot commit → apply Supabase migrations
(20261214_agent_infrastructure.sql, 20261216_network_events.sql)
→ issue events:write token → real event sync → Phase 3 completes
→ Phase 4 enrichment gateway + Phase 5 workflow engine
```

## Cross-cutting

- **Offline-first**: every feature must work with `NullSync` and no network.
- **BYOK**: never add code that calls a RawMate-hosted model for the user.
- **Honest capabilities**: unimplemented tools/endpoints fail loudly — never fake results.
- **Docs**: when behavior changes, update this file, `AGENTS.md`, and the relevant doc in `docs/`.
