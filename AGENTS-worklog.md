# RawMate OS — agent work log

Working notes for any agent (AI or human) continuing this repo. Update this
file after each completed slice: what changed, how it was verified, what is
still open.

(Note: `AGENTS.md` is a protected agent-instruction file in this environment
and writes to it require explicit approval, so this log lives here instead.)

## Build & test

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo build --release -p rawmate-cli
```

A slice is done only when the workspace builds, clippy is clean with
`-D warnings`, tests pass, and the CLI behavior was exercised (not just unit
tests).

## Layout

- `crates/rawmate-cli` — `rawmate` command (init/doctor/run/runs/events/sync).
- `crates/rawmate-config` — layered TOML + env config, secret resolution.
- `crates/rawmate-models` — OpenAI-compatible, Anthropic, Google, Ollama, mock.
- `crates/rawmate-agent-protocol` — manifest/event/tool contracts.
- `crates/rawmate-agent-sdk` — Tool/Agent traits, ToolContext, errors.
- `crates/rawmate-runtime` — manifest loading, tool loop, approvals, runs.
- `crates/rawmate-memory` — SQLite runs/events/kv.
- `crates/rawmate-events` — local queue + NullSync/HttpSync client.
- `crates/rawmate-tools` — built-in tools (echo, uuid, http_get, emit_event,
  request_approval, directory_search, company_profile).
- `crates/rawmate-directory` — local directory snapshot loader/search.
- `agents/examples/` — example manifests + prompts.

## Directory tools

`directory_search` and `company_profile` read a local directory export
(`.json` or `.json.gz`) from `[directory] snapshot_path` or
`RAWMATE_DIRECTORY_SNAPSHOT`. If no snapshot is configured, the tools fail with
a clear "directory snapshot not configured" error. They never invent companies,
prices, or contacts.

## Fleet integration (2026-12-18)

- Ran 4 Hermes workers plus OpenCode/Kilo CLI checks. Fixed the SDK
  tool-context borrow, directory test fixtures, runtime e2e lifecycle
  expectations, and matching clippy issues.
- Integrated commits c8f0d9b, 40069b7, dc493c3, a930501, 7f57a9f, 5fe6e64,
  87e8c56.
- 91 tests pass; fmt and clippy clean; release CLI build passes.
- Open: workflow engine is still a skeleton (0 tests); matching/workflow are
  not wired into the runtime/CLI; Docker build unverified; production repo
  P0.1/P0.2/P0.4 blockers.

## Phase index (as of 2026-12-16)

- Phase 1 scaffold — complete (80abb3a); extended by the directory and sync
  slices below.
- Phase 2/3 stubs — items 9–13: installation identity, agent_version, reference
  ingest server, CLI emit + end-to-end sync test.
- Phase 6 slice — items 1–8: directory crate, tools, discovery examples,
  http allowlist, CLI directory command, pagination/company_type.
- Docs/security — AGENTS/MANIFEST/AUTHORING/README/FIRST_MILESTONE/CONTRIBUTING
  corrections; Google API key moved to a header with a regression test.
- Not started in this repo — Phase 4 enrichment gateway, Phases 7–11.
- Caveat: the roadmap's gate rule is not being followed literally; Phase 2/3
  stubs and Phase 6 tools landed before Phase 1 acceptance and P0.2.

## Approval and snapshot safety (Phase 5)

- `RAWMATE_APPROVAL_TIMEOUT_SECS` controls how long the interactive CLI approval
  gate waits for a stdin response. Default is 30 seconds. Invalid or `0` values
  fall back to 30 seconds. Timeout, EOF, read errors, and any answer other than
  `y`/`yes` are treated as denial (fail-closed).
- Consequential snapshot actions require explicit approval:
  - `directory.snapshot.overwrite` — downloading a snapshot over an existing file.
  - `directory.snapshot.delete` — deleting a local snapshot file.
  The CLI uses `CliApprovalGate` for interactive runs and `DenyAllApprovals` when
  `--yes` is passed (non-interactive), so `--yes` cannot silently approve
  destructive snapshot actions.
- `rawmate directory-download --url <URL> --dest <PATH> [--sha256 <HEX>] [--max-bytes N] [--no-sidecar]`
  downloads a snapshot through `DirectoryIndex::download_snapshot`: size cap
  (default 512 MiB), optional SHA-256 pin or `<url>.sha256` sidecar verification,
  temp-file write, fsync, checksum check, then atomic rename into place. Failed
  downloads remove the temp file and never leave a partial destination.
- `rawmate directory-delete --path <PATH>` deletes a local snapshot only after
  approval.

## Work log

### 2026-12-16 — docs xcheck (AGENTS.md vs code)

- Verified against the tree: fmt clean, clippy clean (`-D warnings`), 49 tests pass,
  release/debug build clean; zero-key mock demo (`[tool]` → one echo) and the
  30,418-company directory smoke both work.
- Corrected docs: `MANIFEST_SPEC.md` (model override is applied; `events_emitted`
  is runtime-enforced via `ManifestEventSink`; `approvals` are informational),
  `README.md` (status now reflects directory tools + local sync stub; server port
  8787, not 8797), and the `init` output path (`agents/examples/hello-buyer/...`).
- Corrected in `AGENTS.md`: zero-key demo caveat (manifest must not pin a provider),
  no 100/batch cap (client sends up to 200 pending), no `20261216_installations.sql`
  yet, and `run_timeout_secs = 0` disables the timeout.
- Applied the remaining layout corrections (`rawmate-memory` runs/step logs;
  `rawmate-network` is the ingest server) and the matching `AUTHORING_AGENTS.md`
  field notes.
- Security fix: the Google adapter now sends the API key in the
  `x-goog-api-key` header instead of the query string, with a regression test
  that asserts the key never appears in the request URL.

### 2026-12-16 — Phase 6 slice: real directory tools + discovery agents

Status: in progress.

1. `rawmate-directory` crate: snapshot model, gzip/JSON loader, deterministic
   search and lookup. — done (5 unit tests pass, incl. gzip load + filters + lookup)
2. `directory_search` / `company_profile` tools + config/CLI wiring. — done
   (6 tool tests incl. 3 new; doctor loads the snapshot; CLI smoke passes)
3. Repoint buyer-discovery/supplier-discovery examples at the tools + scripted
   end-to-end test. — done (manifest/prompt rewrites + runtime e2e pass)
4. Docs, example config, full fmt/clippy/test/build verification. — done
   (32 workspace tests pass; clippy/fmt/build clean)
5. This work log updated per item. — done
6. Wire `network.http_allow_hosts` into `http_get` (defaults + extras,
   subdomain matching, CLI passthrough). — done (8 tool tests incl. a local
   HTTP server test; full gate green)
7. Add `rawmate directory search/profile` CLI command + shared company JSON
   helper. — done (manual search/profile/no-query smoke; full gate green)
8. Add pagination (`offset`) and `company_type` filtering to search, tool, and
   CLI. — done (library/tool/CLI smoke; full gate green)

### Item 1 — `rawmate-directory` crate (complete)

- New crate with `Snapshot`/`Company` models, JSON and gzipped-JSON loading,
  deterministic search (exact name/domain first, then token overlap, then
  categories/products/location), hard country/state/category filters, and
  lookup by id/slug/domain.
- Tests: country filter, product/category matching, empty-text deterministic
  ordering, id/slug/domain lookup, gzip round-trip. All 5 pass.
- Deliberately no fuzzy/fabrication layer: unmatched queries return empty.

### Item 2 — directory tools + wiring (complete)

- `DirectorySearchTool` (`directory_search`) and `CompanyProfileTool`
  (`company_profile`) in `rawmate-tools`, both failing with a clear
  "directory snapshot not configured" error when no index is loaded.
- New `[directory] snapshot_path` config + `RAWMATE_DIRECTORY_SNAPSHOT` env
  overlay; CLI loads the snapshot per run and reports it in `doctor`.
- `default_tools` now takes the optional directory index; the CLI wires it.
- Tests: ranked search, missing snapshot error, profile by domain, missing key.
  Tools crate: 6 tests pass.
- Copied the local 30,418-company snapshot to `data/directory-snapshot.json.gz`
  (gitignored) for offline use.

### Item 3 — discovery examples + e2e (complete)

- `buyer-discovery` and `supplier-discovery` manifests now declare
  `directory_search` + `company_profile`; their prompts now instruct real
  search/profile/shortlist behavior and forbid inventing companies.
- New runtime e2e drives a scripted model through `directory_search` →
  `company_profile` and asserts the steps, final answer, and completed run.
  Runtime suite: 4 tests pass.

### Item 4 — docs + verification (complete)

- README: directory tools section + layout entry.
- `docs/AUTHORING_AGENTS.md`: built-in tool list + directory tool contract.
- `rawmate.toml.example`: `[directory] snapshot_path` documentation.
- `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace` (32 at that point; 43 now), and release build all clean.
- CLI smoke: `doctor` reports `directory: OK (30418 companies, ...)`;
  `agents` lists both discovery agents with the new tools; a mock-provider run
  of the buyer agent completes.

### Follow-up — wire `network.http_allow_hosts` (complete)

- `default_tools` now takes extra http hosts and builds the allowlist from
  defaults (`example.com`, `rawmatecustom.com`) + configured extras.
- Extracted `is_allowed_host` (exact or `.suffix` match) and use it in
  `http_get`; added `HttpGetTool::allowed_hosts` and `default_http_hosts`.
- CLI passes `cfg.network.http_allow_hosts` into the registry and `doctor`
  prints the effective allowlist.
- Tests: exact/subdomain/negative allowlist cases, host-list construction,
  and a real localhost HTTP request proving a configured host is allowed.
  Tools crate: 9 tests pass; workspace gate clean (36 tests).

### Follow-up 2 — `rawmate directory` CLI command (complete)

- `rawmate directory --query ... --country/--state/--category/--limit` prints
  scored JSON results; `--profile <id|slug|domain>` prints one record or
  `{"found": false, ...}`. Missing snapshot/query exits with a clear error.
- `company_json` moved into `rawmate-directory` and shared by the tools and CLI.
- Smoke against the 30,418-company snapshot: search "soap" in IN returns
  Anil Soap Industries (score 400); profile by id returns the full record;
  missing key returns `found: false`; missing query errors clearly.

### Follow-up 3 — pagination and company_type (complete)

- `SearchQuery` gains `offset` (0-based) and `company_type`; filters are hard
  filters and paging is deterministic after the score/name sort.
- `directory_search` exposes `offset`/`company_type` and echoes `offset`/
  `limit`; the CLI exposes `--offset` and `--company-type`.
- Tests: library pagination + type filter, tool offset/type behavior (including
  an offset past the page), and CLI smoke on the real snapshot.

### Item 9 — installation identity + sync stamping (complete)

- `rawmate install` creates/prints a stable installation id (stored in kv);
  `run`/`sync` auto-create it and pass it to tools so `emit_event` records it.
- `doctor` shows the installation id read-only.
- `sync` now passes the installation id into the runtime, which stamps every
  envelope before upload; a runtime test asserts the id reaches the sync impl
  and events are marked delivered only on a successful push (offline stays
  queued).
- Fixed a silent data-loss bug: reconstruction omitted `agent_version` and
  `occurred_at`, so `filter_map` dropped every queued event. Reconstruction now
  supplies both and propagates errors instead of dropping rows.
- HttpSync tested against a local mock server: bearer token, POST path/body,
  and 401 rejection. Events crate: 6 tests; runtime: 3; workspace gate clean
  (43 tests).

Limitation: `agent_version` was not persisted and token issuance was not
wired at that point; Items 10 and 12 below address those.

### Item 10 — persist agent_version (complete)

- `events` gains an `agent_version` column; `insert_event`/`unsynced_events`
  and the sync reconstruction use it. Existing databases get an additive
  `ALTER TABLE` via `ensure_column` in `migrate`.
- The runtime sync now sends the stored version; a runtime test asserts
  `1.2.3` reaches the sync implementation.
- Tests: memory/runtime suite green (43), fmt/clippy/build clean.

### Item 12 — reference ingest server + scoped token issuance (complete)

- New `rawmate-network` crate (axum): admin endpoint mints `rmt_` tokens and
  stores only SHA-256 hashes; token issuance assigns a tenant and scopes.
  Ingest validates the bearer, requires `events:write`, binds the event to the
  token's installation, validates the envelope, and dedupes on
  (installation_id, idempotency_key). Response includes accepted/duplicates/
  rejected, tenant_id, and per-event errors.
- CLI: `rawmate server [--port]` and `rawmate token [--scopes,
  --expires-in-secs]`; config gains `[network] admin_token_env`.
- Tests: accept + intra-batch dedupe + repeat dedupe; 403 for missing scope,
  401 for bad token, rejected for invalid events and installation mismatch.
  Workspace: 45 tests, fmt/clippy/build clean.
- CLI smoke: healthz ok, token issued, sync online reports 0 queued, sync
  without a token falls back to offline.

Limitations: in-memory state (restart invalidates tokens), no TLS/persistence/
rate limiting; production needs the real platform service. Token issuance is
wired to the reference server only.

### Item 13 — CLI event queue + end-to-end sync test (complete)

- `rawmate emit --event-type --entity-type --entity-id --payload
  [--visibility --license-scope]` validates the envelope, stamps the current
  installation id, and queues it locally.
- New CLI e2e test: start the reference server, issue a token, emit an event,
  sync (expects "Synced 1 events"), sync again (expects "Synced 0 events").
  This closes the previous gap of never exercising the CLI path with a real
  queued event.
- Test fix: the e2e used a current-thread tokio runtime, so the blocking
  `Command::output()` calls starved the in-process server. It now uses a
  multi-threaded runtime.
- Workspace: 46 tests, fmt/clippy/build clean.

### Item 14 — durable workflow engine v1 (complete)

- Implemented `crates/rawmate-workflow` from `docs/WORKFLOW_ENGINE.md`: manifest
  validation, templates/conditions, sequential/parallel/condition steps,
  retries with backoff and error-class filtering, per-step/workflow timeouts,
  cooperative cancellation, persistent attempts/resume, and handoff pause.
- New modules: `engine.rs`, `manifest.rs`, `store.rs`, `template.rs`,
  `error.rs`; 13 integration tests plus 1 doctest. Workspace: 116 tests,
  fmt/clippy/build clean.
- Kept the engine decoupled from CLI/runtime; CLI commands are the next slice.

### Item 15 — matching/directory ranking facade (complete)

- Moved the matching core into `rawmate-directory/src/matching.rs` so
  `DirectoryIndex::rank/rank_all/rank_page/rank_semantic` work directly;
  `rawmate-matching` is now a re-export facade. 14 matching unit tests moved,
  plus 9 ranking/paging/exclusion/semantic integration tests and 2 facade
  smoke tests. Workspace: 116 tests, fmt/clippy/build clean.
- Existing search behavior is unchanged.

### Item 16 — production pivot branch (local, not pushed/applied)

- `procurement-cursor` branch `pivot/agent-infrastructure` with five commits:
  lint scope/Stripe placeholders, seven Dec 5-16 migrations, the 516-file
  public-directory/agents pivot, config/Next/middleware/agent hooks, and docs
  plus the standalone Rust rebuild (`rust/`, target ignored).
- Gates on the branch: lint 0 errors (4 warnings), `tsc --noEmit` 0, 667 tests
  pass, `next build` passes.
- Not pushed (remote URL returns 404/visibility unknown); migrations not applied
  (no Supabase credentials). `.env.local` and local backups remain untracked.

### Item 17 — workflow/matching CLI commands (complete)

- `rawmate workflow validate/run/status/resume/cancel` with a persistent
  `JsonFileStore` (`~/.rawmate/workflows` or `--store`), `KEY=VALUE` inputs,
  handoff pause/resume, deterministic JSON output, and a clear `agent_run`
  refusal naming the unsupported step/agent.
- `rawmate matching rank --criteria ... [--snapshot ...] [--limit/--offset/--all]`
  loads the snapshot via the existing config/env path, uses
  `DirectoryIndex::rank_all` plus stable slicing, and emits scores/exclusion
  reasons/evidence.
- Added 12 workflow unit tests, 6 matching unit tests, and 7 binary e2e tests.
  Workspace: 136 tests, fmt/clippy/build clean.
- Limitations: no `AgentRunner`/model provider, so `agent_run` manifests are
  refused before a run is created; approvals use the engine's deny-all gate;
  workflow runs live in JSON, not the SQLite memory store; matching slices
  `rank_all` so excluded companies remain visible with reasons.

### Item 18 — workflow store redaction/permissions (complete)

- `JsonFileStore` redacts the full serialized run (inputs, context, step
  outputs/errors, manifest) before writing and loads only redacted durable
  state; the engine keeps unredacted values in memory for execution.
- On Unix, store directories are 0700 and run files 0600. A regression test
  covers a secret in both run input and a step output, plus file modes.

### Item 19 — agent_run execution and interactive approvals (complete)

- `WorkflowAgentRunner` resolves agent paths/ids under `--agents-dir`, checks
  the provider is configured, and runs the agent through
  `AgentRuntime::run_prompt_cancellable` with the workflow's tools, memory, and
  approval gate. It stores a deterministic projection (`answer`, `steps`,
  `model`, `provider`), never fabricates output, and detaches the sub-run so
  cancellation/timeout still finalizes its memory row.
- `requires_approval` steps use `CliApprovalGate` (action/detail prompt) or
  `DenyAllApprovals` with `--yes`; denials fail with `approval_denied` on one
  attempt even when the retry policy includes it.
- Added 9 CLI e2e tests: mock agent success, custom agents dir, resume after
  handoff, unknown agent/unconfigured provider refusal, approval allow/deny,
  `--yes` deny-all, and handoff/resume. Workspace: 145 tests, fmt/clippy/
  release build clean.
- Limitations: cancellation is detected by matching the runtime's exact
  "cancelled" error string; sub-run id/token counters are omitted from the
  step projection; a configured-but-keyless provider fails at the model call;
  `--agents-dir` defaults to cwd-relative `agents`; a hard SIGKILL can leave a
  sub-run row `running`.

### Item 20 — review fixes (complete)

- Fixed the OpenCode CLI findings: `validate` no longer hardcodes valid for a
  bad DAG (it reports an empty order/invalid), `Interrupted` is resumable while
  cancel refuses it, and run IDs are whitelisted against traversal/Windows/
  ADS/reserved names. Added unit/e2e coverage. Commit `6de9e67`; 149 tests.

### Item 21 — Phase 11 SDK compatibility/registry (complete)

- Added `crates/rawmate-agent-sdk/tests/compat.rs` with 6 compatibility tests:
  tool specs/context/errors, approval action/detail recording, event envelope
  contracts (public/inferred/contact/payload/empty), manifest validation,
  registry example parsing, and sink ordering.
- SDK suite: 13 tests (6 compatibility + 3 onboarding + 4 doctests); workspace
  155 tests, fmt/clippy/release clean. Added `docs/AGENT_SDK.md`,
  `agents/registry/{README.md,example/agent.json,example/system_prompt.md}`,
  and a link from `agents/examples/README.md`. No core semantics or existing
  test assertions changed.

### Item 22 — Phase 4 enrichment design/mock (complete)

- Added `docs/PHASE4_ENRICHMENT.md`: gateway architecture, agent-facing API,
  provider/retry/idempotency model, cost/margin ledger, redaction/privacy,
  failure taxonomy, and acceptance criteria, grounded in the existing
  `procurement-cursor/lib/treg` client/orchestrator behavior.
- Added stdlib-only `scripts/enrichment_mock.py`: baseline job, idempotent
  replay, transient verification retry, quota partial, and secret redaction.
  It exits nonzero on assertion failure; it does not call live providers or
  wire the runtime. ROADMAP Phase 4 now reflects design/mock status.

### Item 23 — Phase 9 orders/fulfilment design/mock (complete)

- Integrated the failed subagent's outputs: a design-only `docs/PHASE9_ORDERS.md`
  covering samples, POs, production/shipment states, supplier performance,
  approvals, reconciliation, transitions, and acceptance criteria.
- Added `agents/examples/orders-fulfilment/` agent manifest/prompt: a prompt-level
  mock that walks sample → PO → production → shipment → reconciliation and marks
  approval gates; it explicitly has no persistence/authorization/state-machine
  enforcement.
- Added an SDK manifest-validation test; SDK suite is 14 tests (7 compatibility
  + 3 onboarding + 4 doctests), workspace 156 tests. No core semantics or
  existing assertions changed.

### Item 24 — Phase 6 live-directory harness and runtime verification (complete)

- Added `crates/rawmate-cli/tests/live_directory_tools.rs`: 55 checks covering
  snapshot download/SHA-256 sidecar, 404/500/429/oversize/checksum failures,
  directory search ranking/filters/pagination/limit clamping, company_profile
  by id/slug/domain, missing keys, and clear "not configured" errors. It passes
  against the 30,418-company snapshot.
- Added `scripts/live_directory_acceptance.py` (67 Python checks + 55 tool
  checks, 0 failures) and a README section. Default and `--skip-build` runs
  pass; the harness is offline and does not change CLI behavior.
- Added `scripts/verify_runtime.sh` and `docs/DOCKER_VERIFICATION.md`: 30
  checks for init/doctor/stats/offline run/workflow validate-run-resume-cancel/
  cancel/matching/directory, with no Docker build claimed. The script passes
  30/30; findings (unknown tools pass structural validate, doctor strictness,
  bare-ID status/cancel, cancelled handoff labeling) are documented.
- Added the `sha2` dev-dependency needed by the download checksum test. No
  command behavior changes.

### Item 25 — Phase 8/10 design/mock examples (complete)

- Added `docs/PHASE8_COMMERCIAL.md` and
  `agents/examples/commercial-workflow/`, plus
  `docs/PHASE10_INTELLIGENCE.md` and
  `agents/examples/phase10-intelligence/`; both are design-only, prompt-level
  mocks with approval/redaction/suppression gates and explicit non-claims.
- Added SDK manifest-validation tests for both; no core semantics or existing
  assertions changed.

### Item 26 — workflow approvals and cross-process cancellation (complete)

Commits `355f69b` (harden), merged by `8ba7501`; `4bb395d` adds the order-write
gate test.

- `CliApprovalGate` now has a single stdin owner (one reader task, per-request
  oneshot replies) so concurrent approvals cannot race for a line; EOF, read
  errors, timeouts, and anything other than `y`/`yes` deny (fail-closed).
- `RAWMATE_APPROVAL_TIMEOUT_SECS` bounds the wait (default 30s; `0`/invalid
  fall back to 30s), checked by a runtime unit test.
- Approval waits persist `waiting_approval` (status, current step) before
  prompting and emit `approval_requested`/`approval_decision` events; a second
  engine watching the same store cancels within ~50ms. A durable cancel wins
  over late in-process writes (`persist`/`finish_run` refuse to overwrite it),
  and the interrupted approval is recorded as a failed attempt.
- Runtime cancellation is matched by `AgentError::Cancelled` downcast, not the
  display string, so wording changes cannot turn a cancel into a failure.
- Tests: engine approval allow/deny/timeout/no-input/cancel-while-pending/
  cancel-from-other-engine/order-write gate; CLI e2e allow/deny/no-input/EOF/
  `--yes` deny-all.
- **Added this pass:** `workflow_cancel_from_other_process_while_approval_pending`
  in `crates/rawmate-cli/tests/workflow_matching.rs` starts a real `workflow run`
  in one process, waits for the durable `waiting_approval` state, cancels it from
  a second `workflow cancel` process, and asserts the first process exits with
  `status: cancelled`, the agent and later steps never run, and the stored run
  stays `cancelled` (step `think` failed with a cancelled error). Passes 3/3 in
  ~0.2s.

### Item 27 — bounded snapshot download and hard approval gates (complete)

Commit `8de1a28`, merged by `8ba7501`.

- `DirectoryIndex::download_snapshot` enforces `--max-bytes` (default 512 MiB)
  while streaming, fetches/verifies `<url>.sha256` unless `--no-sidecar`, writes
  a temp file, fsyncs, checks SHA-256, and atomically renames into place.
  Oversize, HTTP error, and checksum mismatch remove the temp file and never
  create the destination.
- `rawmate directory-download` and `rawmate directory-delete` route overwrite and
  delete through the approval gate (`directory.snapshot.overwrite`,
  `directory.snapshot.delete`); `--yes` uses `DenyAllApprovals`, so non-interactive
  runs fail closed instead of approving.
- Tests: directory unit tests for atomic write + checksum, oversize (no dest,
  no temp), checksum mismatch (no dest), and 404 (no dest); CLI unit tests that
  `--yes` denies delete and overwrite and leaves the original file intact; the
  live-directory harness covers the sidecar and 404/500/429/oversize paths.
- Docs: README snapshot-download section, `docs/SECURITY_AND_PRIVACY.md`,
  `AGENTS-worklog.md`.

### Item 28 — deterministic offline demo buy (complete)

Commit `b9d7980` (merged by `9f1d1e4`).

- New `rawmate demo buy`: discover suppliers from the local snapshot, shortlist
  verified suppliers, quote, award behind the existing approval gate, create an
  order, deliver, and process one return/refund. Fixed clock, UUIDv5 IDs, and
  integer-cent pricing make repeated runs byte-identical; no LLM, `http_get`,
  sync, or paid API. Exit `0` completed, `2` approval denied/aborted, `1` tool/
  IO/config error.
- Tests: 6 unit + 6 integration, including fixture approve/deny/no-input, award
  rule (lowest verified quote), totals/refund reconciliation, exit codes, and a
  real 30,418-company snapshot smoke (skips when the gitignored snapshot is
  absent); `repeat_runs_are_deterministic` compares full JSON.
- Docs: `docs/DEMO_BUY.md`, README section, packaging buyer flow.

### Item 29 — easy installer packaging (complete)

Commits `2d2291e`, `9f1d1e4`, `28c45c8`, `19bed45`, `0512878`, `b08ba06`,
`b68306e`.

- `packaging/install.ps1`/`install.sh` verify `SHA256SUMS.txt`, install to
  `-Destination/--destination` or in place, run `init`/`install`/`doctor`/
  directory search/mock agent/workflow in a clean temp HOME, and exit `0`
  success, `1` validation failure, `2` wrong-platform package.
- `packaging/package.ps1`/`package.sh` stage the prebuilt binary + bundled
  snapshot/agent/workflow and zip with a top-level folder; `package.sh` was fixed
  for MSYS (`cygpath -w` before Python zip creation).
- Windows zip rebuilt from merged `main`: 10,958,982 bytes,
  SHA-256 `2f91e34a26757886eb645eebb23e9e5669b41dcb7a4e0fe7346a110d6171d35a`
  (matches `dist/SHA256SUMS.txt`), 11 files. Packaged `rawmate.exe demo buy`
  verified directly: approve exit 0 with order/delivery/refund, deny exit 2 with
  no order/delivery/refund, and two approve runs produce identical JSON.
- `packaging/TEST-RESULTS.md` records the Windows/Linux installer runs, clean
  `HOME`/`PATH` without cargo/rustc, tamper detection, platform mismatch exit
  2, and the rebuilt package section. macOS was syntax-checked only (no macOS
  machine); no code signing, publishing, push, or migration application.

### Item 30 — verification pass and test-isolation fix (complete)

Ran at HEAD `b68306e` (plus the new test below) on the shared worktree:

```sh
cargo fmt --all -- --check                 # clean
cargo clippy --workspace --all-targets -- -D warnings   # clean
cargo test --workspace                     # 195 passed, 0 failed
cargo build --release -p rawmate-cli        # clean
```

(192 at the first full run; the other worker's three event-timestamp tests
landed mid-pass and are included in the final 195.)

- Fixed a real test-isolation bug in `cli_e2e.rs`: the e2e config used a
  relative `db_path`, which resolved to the developer's
  `~/.rawmate/rawmate.db` (288 events, including 19 unsynced demo events), so
  the first sync reported `Synced 19 events` and the test failed. It now uses
  an absolute temp DB path and sets `HOME`/`USERPROFILE` to the temp dir for
  token/emit/sync. `cli_e2e` passes 2/2 three consecutive runs, including with
  the real DB still populated.
- Added the cross-process cancellation e2e in Item 26 (two real processes);
  passes 3/3.
- Note: the shared worktree also carries unstaged event-timestamp edits
  (`crates/rawmate-memory/src/lib.rs`, `crates/rawmate-runtime/src/lib.rs`,
  `crates/rawmate-runtime/tests/sync_contract.rs`, `Cargo.lock`) from another
  worker. They are not mine, are uncommitted, and were green in the final run;
  re-run the gates if they change again.

Remaining gaps: the Linux zip in `dist/archive/` is the earlier pre-demo build
and no current Linux zip exists (the musl target is installed but there is no
musl linker, so it cannot be rebuilt here); macOS was not executed; no signing,
publishing, or push was performed; live-provider e2e remains unmet.