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

## Work log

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
  `cargo test --workspace` (32 tests), and release build all clean.
- CLI smoke: `doctor` reports `directory: OK (30418 companies, ...)`;
  `agents` lists both discovery agents with the new tools; a mock-provider run
  of the buyer agent completes.