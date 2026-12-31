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
| **4 — Enrichment revenue engine** | Provider-independent enrichment gateway over the existing data-provider pipeline, agent-facing enrich API, margin ledger | 🟡 Enrichment domain logic in `crates/rawmate-domain` (12 tests) + `rawmate-treg` client/enrich pipeline now exposed as agent tools (`data_catalog_search`, `data_call`, `company_enrich`, `company_enrich_batch` with `data:*` permission scopes and approval gating; the upstream provider is white-labeled — agents never see its name); first outbound channel landed — `send_email` SMTP tool (`outreach:send` scope, `[outreach.email]` config, approval-gated, `outreach.email_sent` events); production wiring/margin settlement not started |
| **5 — Local agent runtime** | Manifest loader/validator, tool loop, tool + `events_emitted` allowlists, run timeout, approval gates, run persistence | 🟡 Core done; workflow engine v1 + CLI commands implemented (validate/run/status/resume/cancel); `agent_run` executes through the runtime with a mock provider for deterministic tests (missing agent/provider fail with a clear class, never a fake output); interactive approvals have a 30s fail-closed timeout, persist `waiting_approval`, and are cancellable from another process (`workflow cancel`); `--yes` denies all; the JSON store is redacted/0600; snapshot download is size-capped/checksummed/atomic with hard overwrite/delete approval gates; the offline `demo buy` mock exercises directory→approval→order→delivery→refund without a provider |
| **6 — First buyer & supplier agents** | Agent manifests + directory tools (`directory_search`, `company_profile` over local snapshot) | 🟡 Manifests done (five original agents); live-directory acceptance harness added (55 tool/download checks plus a 30-check runtime script); production/live-provider e2e not met |
| **7 — Matching & intelligence** | `rawmate-matching` crate: deterministic filters + explainable matches | 🟡 Implemented and wired into `rawmate-directory` (rank/rank_page/rank_semantic, 9 new tests); CLI `matching rank` implemented with paging/exclusions/JSON output |
| **8 — Commercial workflows** | Agent-native requirements/RFQ/quotation/negotiation tables; humans approve, agents draft | 🟡 Commercial domain logic in `crates/rawmate-domain/src/commercial.rs` (41 tests) + agent-facing quote-intake/negotiation tools landed (`rfq_create`, `quote_submit`, `quote_list`, `quote_compare`, `negotiation_open`, `negotiation_evaluate` — local Memory KV records, no scope, private events); production app/schema/routes not started; still no live-provider e2e |
| **9 — Order & fulfilment** | POs, samples, production/shipment tracking, supplier performance | 🟡 Orders/fulfilment domain logic implemented in `crates/rawmate-domain/src/orders.rs` (16 tests); production app/logistics not started |
| **10 — Shared intelligence network** | Permissioned aggregation: demand patterns, response times, price bands | 🟡 Intelligence domain logic implemented in `crates/rawmate-domain/src/intelligence.rs` (29 tests); production network/privacy review not started |
| **11 — Community ecosystem** | Public agent registry, SDK polish, examples, compatibility tests | 🟡 SDK compat/registry/examples added (16 SDK tests: 9 compatibility incl. Phase 8/10 manifest validation, 3 onboarding, 4 doctests); public marketplace not started |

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
- Remaining: production push/migration application, the current Linux package
  rebuild, and live-provider/directory e2e.

## Workflow hardening, offline demo, and packaging (2026-12-21)

- Commits `355f69b`/`8de1a28`/`4bb395d`: single-owner stdin approvals with a
  30s fail-closed timeout, persisted `waiting_approval`, cross-process
  cancellation that wins over late writes, cancellation matched by error
  variant, bounded snapshot download (size cap + SHA-256 sidecar +
  temp/fsync/atomic rename), and hard `directory.snapshot.overwrite`/`delete`
  gates that `--yes` denies.
- `b9d7980`/`9f1d1e4`: deterministic offline `demo buy` mock (discover → quote
  → approve award → order → delivery → return/refund), exit 0/2, byte-identical
  repeats, 6 unit + 6 integration tests.
- `2d2291e`/`28c45c8`/`19bed45`/`0512878`/`b08ba06`/`b68306e`: easy
  installer/package scripts, START-HERE, checksums, MSYS zip fix, and a rebuilt
  Windows package containing the demo.
- Gates at `b68306e` plus the new cross-process CLI cancellation e2e: fmt
  clean, clippy `-D warnings` clean, 195 tests pass (192 before the concurrent
  event-timestamp tests landed), release CLI build clean.
- Test fix: `cli_e2e` now uses an absolute temp DB and isolated `HOME`; it
  previously read the real `~/.rawmate` queue and failed with
  `Synced 19 events`.
- Packaging evidence: Windows zip 10,958,982 bytes, SHA-256
  `2f91e34a26757886eb645eebb23e9e5669b41dcb7a4e0fe7346a110d6171d35a`
  (matches `dist/SHA256SUMS.txt`); packaged demo approve exit 0, deny exit 2,
  deterministic; `packaging/TEST-RESULTS.md` records installer runs, tamper
  rejection, and platform-mismatch exit 2.
- Limitations: no current Linux zip (`dist/archive/` copy is pre-demo; no musl
  linker here), macOS not executed, no signing/publish/push; live-provider e2e
  remains unmet.

## Critical path (as of latest update)

```
production pivot branch commits
(local, unpushed) → apply Supabase migrations to staging/production after a
backup and verification → issue events:write token → real event sync →
Phase 3 completes → live-provider/directory e2e →
current Linux package rebuild (needs a Linux toolchain/linker) → signing/publish
```

## Cross-cutting

- **Offline-first**: every feature must work with `NullSync` and no network.
- **BYOK**: never add code that calls a RawMate-hosted model for the user.
- **Honest capabilities**: unimplemented tools/endpoints fail loudly — never fake results.
- **Docs**: when behavior changes, update this file, `AGENTS.md`, and the relevant doc in `docs/`.
