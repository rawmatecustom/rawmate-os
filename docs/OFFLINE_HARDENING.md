# Offline hardening — roadmap phases 2, 3, 5, 6, 11

Date: 2026-12-25. Scope: concrete gaps that can be closed without live
providers, credentials, or a deployed Supabase/project. No change was made to
`crates/rawmate-domain`, `production-cursor`, or the protected `AGENTS.md`; no
commit or push was made.

This document is the per-pass record. The phase status board (`ROADMAP.md`,
`docs/IMPLEMENTATION_ROADMAP.md`) was not edited in this pass so it can absorb
the parallel domain-phase work without merge churn; this file is the authoritative
list of what changed and what is still blocked.

## What changed in this pass

| Area | Change | Tests |
|---|---|---|
| Phase 3 sync | `AgentRuntime::sync_events` no longer marks a batch synced when the server reports any rejection, or when `accepted + duplicates` does not equal the queued count. Rejected/inconsistent batches return `Err` and leave every event queued for an idempotent retry. | `crates/rawmate-runtime/tests/sync_contract.rs`: +3 (partial rejection, inconsistent counts, duplicates-as-delivered). Runtime: 14 → 17 |
| Phase 2 revoke | New admin endpoint `POST /api/v1/installations/revoke` on the reference server: revokes every token for an installation (default) and can delete the installation. Revoked tokens get 401 immediately; the installation survives by default and can mint a fresh token. | `crates/rawmate-network/tests/ingest.rs`: +3 (revoke all tokens/delete/no-op+admin validation). Network: 6 → 9 |
| Phase 2 CLI revoke | New `rawmate revoke-token <token>` calls the reference server's admin revoke endpoint and exits non-zero on unknown/failed revocation. | `crates/rawmate-cli/tests/token_revoke.rs`: +1 (issue → revoke → 401 → unknown token fails). CLI suite 55 → 56 |
| Phase 11 manifest hash | New `canonicalize_json` + `compute_manifest_sha256_json` in `rawmate-agent-protocol`, mirroring `computeManifestSha256` in `procurement-cursor/lib/registry/protocol.ts` (canonical JSON: sorted keys, compact, JS number formatting). Hashes raw JSON so unknown publisher fields are covered. | `crates/rawmate-agent-protocol/src/lib.rs`: +6 (production fixture parity, key order/whitespace, content sensitivity, canonical numbers/unknown fields, invalid JSON). Protocol: 6 → 12 |
| Phase 11 CLI | New `rawmate manifest-hash <path>` prints the registry SHA-256. | `crates/rawmate-cli/tests/manifest_hash.rs`: +2 (fixture parity, invalid JSON exits non-zero). CLI suite +2 |

Key detail on the sync fix: the module doc already promised "queued events stay
pending when the network rejects the batch", but the implementation marked the
whole pending batch synced whenever the HTTP call succeeded, silently dropping
rejected events on the next `rawmate sync`. The fix also refuses to trust
counts that do not add up, which prevents a misbehaving/mocked server from
clearing the queue.

## Phase status (offline-verified vs. blocked)

| Phase | Offline state now | Still blocked (live services/credentials) |
|---|---|---|
| 2 — Auth & identity | Reference server issues scoped hashed tokens, dedupes, rate-limits, persists events (optionally SQLite), redacts at the persistence boundary, and now revokes an installation's tokens. CLI can issue/revoke tokens and show the local installation. | Production registration/revoke routes and tenant enforcement: the production repo has the installation service, Supabase adapter, and `20261217_installations_and_identity.sql`, but **no `/api/v1/installations/register` route**, the Supabase adapter is unrun, and the migration is unapplied. Applying it needs a Supabase project URL/keys and a backup/verification step. |
| 3 — Canonical data & events | Envelope validation, local queue, redaction at persistence (memory + SQLite), lifecycle events, sync transport errors, and the rejection-handling fix above. Reference ingest validates/dedupes/limits batches. | `network_events` server-side ingestion/tenant enforcement, contribution queue projection, and applied migrations are production-side. The reference store is per-process for installations/tokens/heartbeats (events are durable when `RAWMATE_SERVER_DB` is set); restart re-issues tokens. |
| 5 — Local runtime/snapshot | Manifest validation, tool loop/allowlists, run timeout/persistence, durable resumable workflow engine (23 tests), bounded/atomic/checksummed snapshot downloads, offline `demo buy`. | Live-provider runs (BYOK key), hard manifest-driven approval gating (approvals remain informational; the tool must be called), Docker build (no daemon here), Linux package rebuild (needs a Linux toolchain/musl linker), macOS not executed. |
| 6 — Buyer/supplier agents | Five manifests + directory tools over a local snapshot; live-directory harness (67 Python + 55 tool checks, 0 failed) covers download/checksum/error paths, filters, pagination, profiles, and limit clamping. | Real end-to-end runs against the production directory API and a real model provider. The harness deliberately uses a local mock HTTP server and the committed snapshot; there is no production directory base URL/auth in the repo and no provider key. |
| 11 — Community ecosystem | SDK compatibility suite (16 tests: 9 compat, 3 onboarding, 4 doctests), local registry layout, canonical manifest hash + `rawmate manifest-hash` with production parity. | Public registry/marketplace service: no listing/backend, signing/attestation, moderation/abuse handling, licensing/pricing, search/install flow. Also owner decisions (P0.3) on licensing and publishing. |

## Exact live-service blockers (not faked)

1. **Production install/register/revoke.** `procurement-cursor` has
   `lib/installations/*` (service + in-memory/Supabase adapters, 12 tests) and
   `app/api/v1/installations/revoke` + `/heartbeat` routes, but no register
   route. `docs/CURRENT_STATE.md` and `docs/MIGRATIONS_RUNBOOK.md` record that
   the Supabase adapter is unrun and `20261217_installations_and_identity.sql`
   is unapplied. A live check needs: a Supabase project URL/anon or service-role
   key, the migrations applied in order (including
   `20261216_network_events.sql` before `20261217_...`), and a registered user
   session or agent token. This repo contains no Supabase client or credentials
   and must not call production from tests. The local reference endpoint added
   here is admin-only and installation-scoped; it is **not** a drop-in
   replacement for the production route (which authenticates with an agent token
   carrying `agents:write` and takes `token_id`/`agent_id`/`status`).
2. **Migrations.** The migration files live in the production repo, not here.
   Applying them requires a live project, a backup, and verification; there is
   no offline equivalent. The local SQLite schema created by `rawmate-memory`
   is not the production schema and must not be presented as one.
3. **Live directory/provider e2e.** Needs the production directory endpoint
   (base URL/auth/export), a BYOK model key, and network egress. The phase 6
   harness uses a local mock server and the committed snapshot precisely so it
   can run with zero credentials; it cannot validate production routes or a real
   model. See `docs/PHASE6_ACCEPTANCE.md`.
4. **Packaging/CI.** Docker build was not run (no daemon here), the current
   Linux package rebuild needs a Linux toolchain/musl linker, and macOS was not
   executed. These are recorded in `packaging/TEST-RESULTS.md`; this pass did
   not re-run them.

## Verify offline (commands and observed results)

```sh
# Focused suites touched by this pass
cargo test -p rawmate-agent-protocol -p rawmate-runtime -p rawmate-network --no-fail-fast
cargo test -p rawmate-cli --test manifest_hash
cargo test -p rawmate-cli --test token_revoke
cargo test -p rawmate-cli            # full crate: 56 passed

cargo clippy -p rawmate-agent-protocol -p rawmate-runtime -p rawmate-network \
  -p rawmate-cli --all-targets -- -D warnings
cargo fmt --all -- --check

# Phase 6 harness (uses the committed 30,418-company snapshot; no credentials)
python3 scripts/live_directory_acceptance.py --skip-build
# observed: PASS (67 Python checks + 55 tool checks, 0 failed)
```

Observed in this pass:

- `rawmate-agent-protocol`: 12 passed / 0 failed (6 hash tests added).
- `rawmate-runtime`: 17 passed / 0 failed (3 sync tests added).
- `rawmate-network`: 9 passed / 0 failed (3 revoke tests added).
- `rawmate-cli`: 56 passed / 0 failed, including the new `manifest_hash`
  suite (2/2), the `token_revoke` e2e (1/1), and the live-directory test
  (1/1).
- `cargo fmt --all -- --check`: clean. `cargo clippy ... -- -D warnings`: clean
  for the touched crates.
- `python3 scripts/live_directory_acceptance.py --skip-build`: PASS, 67 + 55
  checks, 0 failed.

No full workspace gate was run (other agents may be working in other repos, and
the parent asked for focused runs plus fmt/clippy on touched crates).

## Deliberately not claimed

- No production register/revoke route, applied migration, or live-provider run
  was simulated. The new revoke endpoint and `rawmate revoke-token` are local
  reference-server operations using an admin token, not the production
  agent-token/user-session auth path.
- The manifest hash fixture is a real output of the production TS function for
  `agents/registry/example/agent.json`; it is not a placeholder. The hash covers
  the JSON as supplied (including unknown fields), so registry listings should
  hash the file/text, not a re-serialized typed struct.
- No credentials, tokens, or provider keys were added to the repo or tests.