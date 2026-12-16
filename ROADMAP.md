# RawMate OS — Roadmap

The full phase plan lives in [`docs/IMPLEMENTATION_ROADMAP.md`](docs/IMPLEMENTATION_ROADMAP.md).
This file is the at-a-glance status board — update it when a phase's state changes.

Status legend: ✅ done · 🟡 partial · ❌ not started · ⛔ blocked

## Phases

| Phase | Scope | Status |
|---|---|---|
| **0 — Audit** | Phase-0 docs: current state, target architecture, data model, event spec, security, roadmap | ✅ Done (in `docs/`) |
| **1 — Rust foundation** | Cargo workspace, BYOK model adapters (openai-compatible, anthropic, google, ollama, mock), CLI, SQLite memory, CI, Dockerfile | ✅ Done — Docker build and live-provider run not yet verified |
| **2 — Auth & network identity** | Installation identity, scoped `rmt_` tokens, reference ingest server (`rawmate server`/`token`), sync stamping | 🟡 Partial — local identity + reference server done; production `/api/installations` + `/api/v1/me` pending |
| **3 — Canonical data & events** | Event envelope v0, local queue, `POST /api/v1/events` client contract, `network_events` ingestion server-side | 🟡 Partial — client + validator + migration built; server migration unapplied; no `agent.run.*` auto-emission |
| **4 — Enrichment revenue engine** | Provider-independent enrichment gateway over the existing treg pipeline, agent-facing enrich API, margin ledger | ❌ Not started |
| **5 — Local agent runtime** | Manifest loader/validator, tool loop, tool + `events_emitted` allowlists, run timeout, approval gates, run persistence | 🟡 Core done — missing workflow engine (handoffs/retries/cancel/resume) and snapshot download |
| **6 — First buyer & supplier agents** | Agent manifests + directory tools (`directory_search`, `company_profile` over local snapshot) | 🟡 Manifests done (`hello-buyer`, `buyer-discovery`, `supplier-discovery`); live-directory e2e acceptance not yet met |
| **7 — Matching & intelligence** | `rawmate-matching` crate: deterministic filters + explainable matches | ❌ Not started |
| **8 — Commercial workflows** | Agent-native requirements/RFQ/quotation/negotiation tables; humans approve, agents draft | ❌ Not started |
| **9 — Order & fulfilment** | POs, samples, production/shipment tracking, supplier performance | ❌ Not started |
| **10 — Shared intelligence network** | Permissioned aggregation: demand patterns, response times, price bands | ❌ Not started |
| **11 — Community ecosystem** | Public agent registry, SDK polish, examples, compatibility tests | ❌ Not started |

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
