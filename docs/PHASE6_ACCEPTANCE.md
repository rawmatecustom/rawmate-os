# Phase 6 — first buyer/supplier agents: harness and live-e2e status

Status: **offline acceptance harness is green; live end-to-end acceptance is not
met and cannot be met without live services/credentials.** This doc records what
the harness covers, how to run it, and the exact blockers for a real run.

## What Phase 6 acceptance requires

From `docs/IMPLEMENTATION_ROADMAP.md`: real end-to-end runs against live
directory data producing structured, evidence-backed results; `pending_workflow`
capabilities stay gated until Phase 8. The repo has the manifests and tools, but
no live-directory e2e has been run: directory tools read a local snapshot and
never hit the network, and the live `/api/v1/companies` API is not wired as an
agent tool (`AGENTS.md`, known gaps).

## Offline harness (what runs today)

Two complementary harnesses, both credential-free:

1. `crates/rawmate-cli/tests/live_directory_tools.rs` — Rust integration test
   using the real 30,418-company snapshot and a local mock HTTP directory
   server (started on localhost, or point `RAWMATE_ACCEPTANCE_DIR_URL` at an
   external server implementing the same routes). It covers:
   - HTTP snapshot download with SHA-256 sidecar verification;
   - download error paths: 404, 500, 429, oversize, checksum mismatch (and no
     partial destination left behind);
   - `directory_search` ranking and hard filters (country, state, category,
     company type), offset pagination at two page sizes, limit clamping, empty
     results;
   - `company_profile` by id, slug, and domain (with scheme/www/path), missing
     keys, and the "snapshot not configured" error.
2. `scripts/live_directory_acceptance.py` — drives the same scenario end to end
   with the real CLI and a mock server that serves the snapshot, its sidecar,
   plain JSON, and error routes. It adds a CLI matrix (search, hard filters,
   offset pagination at 10/50-row pages, profile by id/slug/domain compared
   field-for-field against the snapshot JSON as an independent oracle, empty
   results, limit clamping, error paths, `doctor`, config `snapshot_path`, and
   plain-JSON snapshots) and asserts pagination walks agree.

Observed in this pass:

```sh
python3 scripts/live_directory_acceptance.py --skip-build
# LIVE-DIRECTORY ACCEPTANCE: PASS (67 Python checks + 55 tool checks, 0 failed)
```

The Python harness builds the CLI with `cargo build -p rawmate-cli --locked`
unless `--skip-build` is given; it needs `data/directory-snapshot.json.gz`
(30,418 companies) and exits 0 on success, 1 on a failed check, 2 on a
setup/preflight error (missing snapshot/build). `--verbose` prints every
command; `--keep` keeps temporary artifacts.

### What the harness proves

- Downloads are checksum-verified and size-capped, and corrupt/too-large/
  error responses fail cleanly without leaving a partial snapshot.
- Search/filters/pagination/profile behavior matches the snapshot data, not a
  hardcoded expectation; pagination is internally consistent across page sizes
  and offsets.
- The tools fail loudly when no snapshot is configured (no fake empty results).
- The CLI and the tool layer agree on the same snapshot.

### What it does not prove

- Anything about the production directory route: the mock server implements the
  snapshot/download contract, not `/api/v1/companies` or production auth/rate
  limits. There is no production base URL or credentials in the repo.
- Anything about a real model/provider: no LLM is involved; this is a data and
  tool-contract test.
- Snapshot licensing/terms, refresh cadence, or production data fidelity beyond
  the committed snapshot.
- Registry/marketplace publication (Phase 11) or server-side event ingestion.

## Live e2e: exact steps and blockers

A real Phase 6 run needs all of the following; none are available offline and
none were faked:

1. **Live directory data/export.** A production directory endpoint or an
   exported snapshot with a stable schema, checksum sidecar, and license/terms
   resolution (owner decision P0.3). The current tools read
   `[directory] snapshot_path` or `RAWMATE_DIRECTORY_SNAPSHOT` and do not call
   the network; wiring `/api/v1/companies` as agent tools is a separate change.
2. **A real model/provider.** A BYOK key in the environment/config for an
   OpenAI-compatible, Anthropic, or Google adapter (or Ollama locally). The mock
   provider is deterministic and is not a real e2e. Example shape (values come
   from the user's own config, never this repo):
   `rawmate run --agent agents/buyer-discovery/agent.json "find HVAC suppliers in Texas"`.
3. **Server-side identity/events (optional for a pure directory run).** A
   registered installation and an `events:write` token if events should sync.
   Production registration has no HTTP route yet and the Supabase adapter is
   unrun (see `docs/OFFLINE_HARDENING.md`); the local reference server can issue
   tokens for a local run only.
4. **Network/CI environment.** Docker build (no daemon here), Linux package
   rebuild (Linux toolchain/musl linker), and macOS execution were not run; see
   `packaging/TEST-RESULTS.md`.

Until those exist, the honest status is: manifests, tools, snapshot handling,
and the offline acceptance harness are done and verified; live-directory e2e and
live-provider runs are blocked on the items above.