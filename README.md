# RawMate OS

Open-source, BYOK-powered AI agent runtime for commerce: buyer agents that find
suppliers, supplier agents that find buyers, and a permissioned event network
that connects them to the official RawMate data platform.

**Your models, your keys, your machine.** RawMate OS runs agents locally — you
bring your own model provider keys (OpenAI, Anthropic, Google, Groq, Ollama,
LM Studio, or any OpenAI-compatible endpoint). RawMate never pays your
inference and never sees your keys.

## Status

Early build (Phase 1): local runtime, BYOK model adapters, agent manifests,
tools, local event queue. Offline directory tools (30,418-company snapshot) and
a local reference ingest server with scoped-token sync are implemented;
sync to the official platform still awaits the pending Supabase migrations.

## Quickstart

```sh
# From source (Rust stable ≥ 1.80 required)
cargo build --release -p rawmate-cli

# Or Docker
docker compose up --build

# Configure
cp rawmate.toml.example rawmate.toml   # or: rawmate init
export OPENAI_API_KEY=sk-...           # any provider your config names

# Check everything
rawmate doctor

# Run an agent
rawmate run --agent agents/examples/hello-buyer/agent.json \
  "Find me a sustainable packaging supplier in Vietnam"

# Offline mock purchase (no key/network): discover -> award -> approval ->
# order -> deliver -> return/refund
rawmate demo buy --snapshot data/directory-snapshot.json.gz --json
```

Offline by default: runs, events, and history persist to local SQLite
(`~/.rawmate/rawmate.db`). Point `network.api_base_url` + `RAWMATE_TOKEN` at
the official RawMate API to sync events and unlock directory/enrichment tools.

## Easy download/install (no Rust required)

Buyers can use a prebuilt portable package instead of building from source:

1. Download `RawMate-OS-0.1.0-windows-x64.zip` (or the matching macOS/Linux
   build) and extract it.
2. Windows: run `install.ps1` in the folder (or
   `powershell -ExecutionPolicy Bypass -File .\install.ps1`).
   macOS/Linux: run `./install.sh`.
3. The installer verifies checksums, runs the offline smoke test in a clean
   temporary HOME, and prints the next command.
4. Try the mock purchase:
       rawmate demo buy --snapshot ./data/directory-snapshot.json.gz --json
   This is fully offline; supplier records come from the snapshot, while quotes,
   orders, delivery, and refunds are mock. Deny the award with
   `--decision deny` (exit 2, no order). Approve exits 0.

The package includes the prebuilt binary, a mock-provider `rawmate.toml`, the
30,418-company snapshot, a mock agent, and a workflow smoke. No Rust, API key,
or network is needed. The Windows package is rebuilt from merged `main` and
includes `rawmate demo buy`. The Linux zip still needs a Linux build (the
available musl target lacks a cross-linker), and no macOS binary was built.
See `packaging/README-PACKAGING.md` and the package's `START-HERE.txt`.

## Directory tools (local snapshot)

`directory_search` and `company_profile` run fully offline against a local
directory export (`.json` or `.json.gz`):

```sh
# option 1: environment variable
export RAWMATE_DIRECTORY_SNAPSHOT=data/directory-snapshot.json.gz

# option 2: rawmate.toml
# [directory]
# snapshot_path = "data/directory-snapshot.json.gz"
```

```sh
rawmate doctor   # prints: directory: OK (N companies, path)
rawmate run --agent agents/examples/buyer-discovery/agent.json \
  "Find me a soap supplier in India"

# Or query the snapshot directly:
rawmate directory --query soap --country IN --limit 10
rawmate directory --profile <id|slug|domain>
```

Without a configured snapshot the tools fail with a clear "directory snapshot
not configured" error instead of returning empty results. Searches are
deterministic and read only the snapshot — no companies, prices, or contacts
are invented.

### Snapshot download (local, gated)

```sh
# download (new file): no approval prompt
rawmate directory-download --url https://example.com/dir.json.gz --dest data/directory-snapshot.json.gz

# download with pinned checksum (recommended)
rawmate directory-download --url https://example.com/dir.json.gz --dest data/directory-snapshot.json.gz --sha256 <hex>

# overwrite existing file: requires interactive approval (or fails closed with --yes)
rawmate directory-download --url https://example.com/dir.json.gz --dest data/directory-snapshot.json.gz

# delete local snapshot: requires interactive approval
rawmate directory-delete --path data/directory-snapshot.json.gz
```

Downloads are size-limited (default 512 MiB, `--max-bytes`), checksum-verified
(`--sha256` or `<url>.sha256` sidecar unless `--no-sidecar`), written to a temp
file, fsynced, and atomically renamed into place. A failed/oversized/bad-checksum
download leaves no partial destination. Overwrite/delete are consequential actions
and go through the approval gate (`directory.snapshot.overwrite`,
`directory.snapshot.delete`); `--yes` denies them (fail-closed). Approval waits
`RAWMATE_APPROVAL_TIMEOUT_SECS` seconds (default 30) before denying.

### Live-directory acceptance harness (Phase 6)

`scripts/live_directory_acceptance.py` is the repeatable acceptance gate for
`rawmate directory` and the `directory_search` / `company_profile` tools. It
uses the 30,418-company snapshot plus a local mock HTTP directory server
(snapshot, SHA-256 sidecar, plain JSON, and 404/500/429/oversize routes). The
harness downloads the snapshot over HTTP with checksum verification, runs the
Rust tool-level test against that server, then runs a CLI matrix: search, hard
filters (country/state/category/company_type), offset pagination at 50- and
10-row page sizes (cross-page order equality and slice invariants), profile by
id/slug/domain compared field-for-field against the snapshot, empty results,
limit clamping, config/plain-JSON paths, and error paths (missing/malformed
snapshot, missing configuration, missing `--query`).

```sh
python3 scripts/live_directory_acceptance.py
# optional: --snapshot PATH, --keep, --skip-build, --verbose
```

Expected tail:

```
LIVE-DIRECTORY ACCEPTANCE: PASS (67 Python checks + 55 tool checks, 0 failed)
```

The harness is offline: it never calls the shared RawMate API, so it is not
exposed to API 429s. `rawmate directory` is snapshot-file based by design; the
mock HTTP server is the distribution path that produces the snapshot and
exercises the directory crate's download/checksum/error handling. The tool
test also runs standalone:

```sh
cargo test -p rawmate-cli --test live_directory_tools
```

The snapshot is `data/directory-snapshot.json.gz` (30,418 companies, generated
2026-12-15T17:45:28Z; a local, gitignored build artifact). The harness does
not modify CLI behavior or existing tests.

## Workflows and matching (local)

`rawmate workflow` runs JSON manifests with the durable engine in
`rawmate-workflow` (tool steps, handoffs, retries, timeouts, cancellation,
resumable across processes):

```sh
rawmate workflow validate workflow.json
rawmate workflow run workflow.json --input message="find HVAC suppliers"
rawmate workflow status <run-id>
rawmate workflow resume <run-id> --input answer=42
rawmate workflow cancel <run-id>
```

Runs are persisted as JSON files under `~/.rawmate/workflows` (`--store DIR`
overrides). `run` prints one JSON document (status, per-step outputs, and on
failure the failing step + error class) and exits 0 when completed or paused
at a handoff, 2 when failed. `resume` passes `--input` values through as
strings — they become the handoff step's output. `agent_run` steps are not
executed by this build: `run` refuses them with an error naming the step
instead of inventing output.

`rawmate matching rank` scores a directory snapshot against criteria JSON with
the deterministic ranker in `rawmate-matching`/`rawmate-directory`:

```sh
rawmate matching rank --criteria criteria.json --snapshot data/directory-snapshot.json.gz --limit 10
rawmate matching rank --criteria criteria.json --snapshot data/directory-snapshot.json.gz --all
```

Output is one JSON document: `results[]` entries carry `score`, `excluded`,
`exclusion_reasons`, per-criterion evidence, and the library's `reasons()`
strings. `--limit/--offset` page the full ranking (hard-filtered companies
come last with their reasons); `--all` returns it unpaginated. Without
`--snapshot` it falls back to `[directory] snapshot_path` or
`RAWMATE_DIRECTORY_SNAPSHOT`, like `rawmate directory`.

## Mock purchase demo (offline, deterministic)

`rawmate demo buy` walks a buyer through one scripted purchase using the local
snapshot and the existing directory/approval/emit tools: discover suppliers,
shortlist, quote, award behind an approval gate, create an order, deliver it,
and process one return/refund. Supplier records are real snapshot rows; the
quote/award/order/delivery/return/refund are explicitly labeled mock objects.
No LLM, network tool, Supabase sync, or paid API is used.

```sh
rawmate demo buy --snapshot data/directory-snapshot.json.gz
rawmate demo buy --snapshot data/directory-snapshot.json.gz --json
rawmate demo buy --snapshot data/directory-snapshot.json.gz --decision deny --json  # exit 2
rawmate demo buy --snapshot data/directory-snapshot.json.gz --decision prompt        # interactive y/N
```

Exit codes: `0` completed, `2` approval denied/aborted (no order created),
`1` tool/IO/config error. `--decision approve|deny` scripts the single human
decision for deterministic CI runs; `--decision prompt` uses the real CLI gate.
See [docs/DEMO_BUY.md](docs/DEMO_BUY.md) for the step table, output excerpt,
mock-vs-real boundaries, and test coverage. The command is covered by 6
integration tests (including the real 30,418-company snapshot when present).

## MCP server (desktop agent apps)

`rawmate mcp` runs a stdio MCP (Model Context Protocol) server so MCP-capable
apps — Claude Desktop, IDE assistants, any stdio MCP client — can call the
same tools `rawmate run` uses, without writing an agent manifest:

```json
// claude_desktop_config.json → mcpServers
{
  "rawmate": {
    "command": "rawmate",
    "args": ["--config", "C:/Users/you/.rawmate/rawmate.toml", "mcp"]
  }
}
```

Tools are exposed as `rawmate_<name>` (e.g. `rawmate_directory_search`).
Approval-gated tools (paid data-provider calls, `send_email`) cannot prompt
a human over stdio, so they are controlled by `[mcp] auto_approve` in
`rawmate.toml`: `"never"` (default, safest), `"paid"` (auto-approve only
data.*/outreach.* spend+send), or `"all"`. No agent runs are created per call; `emit_event`
still queues locally and `rawmate sync` pushes. See
[docs/MCP.md](docs/MCP.md) for the full contract, honest limits (ChatGPT
connectors need a hosted endpoint — stdio only today), and a smoke test.

## Installation and sync

Each install gets a local identity (`rawmate install`; also created
automatically by `run`/`sync`):

```sh
rawmate install          # prints the installation id
rawmate doctor           # shows it alongside provider/directory status
rawmate sync             # posts queued events to [network] api_base_url
```

`sync` sends `POST {api_base_url}/api/v1/events` with the bearer token named
by `network.token_env` (normally `RAWMATE_TOKEN`). Events are marked delivered
only after a 2xx response; a failure leaves them queued and retried on the next
sync. Every event carries the installation id so the server can dedupe and
attribute it. Without `api_base_url`/`token_env`, sync is offline and nothing
leaves the machine.

### Reference ingest server (Phase 2b, local)

```sh
rawmate server --port 8787
# in another shell:
export RAWMATE_ADMIN_TOKEN=...
rawmate token --scopes events:write
export RAWMATE_TOKEN=...   # token printed by the command
rawmate sync
```

Queue a local event with the current installation id, then send it:

```sh
rawmate emit --event-type company.discovered --entity-type company \
  --entity-id example.com --payload '{"name":"Example"}'
rawmate sync
```

`rawmate token` calls the server's admin endpoint with the token named by
`[network] admin_token_env` (default `RAWMATE_ADMIN_TOKEN`). The reference
server keeps installations/tokens in memory, so restarting it invalidates them;
it is a contract stub, not a production service (no TLS, persistence, or rate
limiting).

## Repository layout

```
crates/
  rawmate-cli            # `rawmate` binary
  rawmate-config         # layered config + secret handling
  rawmate-directory      # local directory snapshot loader/search
  rawmate-models         # provider-agnostic model adapters (BYOK)
  rawmate-agent-protocol # manifest + event envelope contracts
  rawmate-agent-sdk      # Agent/Tool traits for custom agents
  rawmate-runtime        # tool-loop execution, approvals, persistence
  rawmate-memory         # local SQLite store
  rawmate-events         # event validation + network sync client
  rawmate-tools          # built-in tools
agents/examples/         # first-party example agents
docs/                    # specs and authoring guides
scripts/                 # verification and acceptance harnesses
rawmate.toml.example     # starter config (cp to rawmate.toml)
.env.example             # provider keys + RAWMATE_TOKEN (never commit real values)
```

## Agent manifests

Agents are JSON manifests (`schema_version: "0.1.0"`) + optional system prompt.
They declare: id, side (buyer|supplier|shared), model provider, allowed tools,
required permissions/scopes, emitted event types, and actions needing human
approval. See `agents/examples/hello-buyer/agent.json`.

## Docs

- [ROADMAP.md](ROADMAP.md) — phase status board; full plan in `docs/IMPLEMENTATION_ROADMAP.md`
- [CONTRIBUTING.md](CONTRIBUTING.md) — build/test/lint bar, crate layout, how to add providers, tools, agents
- [SECURITY.md](SECURITY.md) — secrets handling, allowlists, approval gates, event validation, vulnerability reporting
- [docs/AUTHORING_AGENTS.md](docs/AUTHORING_AGENTS.md) — agent-authoring guide with the hello-buyer walkthrough
- [docs/MCP.md](docs/MCP.md) — `rawmate mcp` stdio server: transport, tool naming, `[mcp] auto_approve`, desktop config snippets
- [docs/MANIFEST_SPEC.md](docs/MANIFEST_SPEC.md) — v0.1 manifest schema reference
- [.env.example](.env.example) — provider API keys and `RAWMATE_TOKEN` (values live in env vars, never in config)
- `docs/` — architecture specs (TARGET_ARCHITECTURE, EVENT_SPECIFICATION, DATA_MODEL, etc.)

## License

Apache-2.0 — see LICENSE.
