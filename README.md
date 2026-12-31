# RawMate OS

**An open-source, offline-first AI agent runtime for procurement and sourcing. Run agents locally, bring your own AI keys, own your data, and approve every consequential action.**

[![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Offline First](https://img.shields.io/badge/runtime-offline--first-success)](#design-principles)
[![BYOK](https://img.shields.io/badge/inference-BYOK-purple)](#model-providers)

---

## The problem

Most agentic procurement software falls into one of two categories:

1. **Closed SaaS platforms:** your company data, workflows, model usage, and operational spend live on someone else's infrastructure.
2. **Research demos:** impressive demonstrations that cannot reliably interact with real procurement tools, maintain state, or execute operational workflows.

Teams need agents that can do actual work:

- Discover and evaluate suppliers.
- Search company and product directories.
- Enrich company and decision-maker information.
- Draft and send supplier outreach.
- Create RFQs and collect supplier quotes.
- Compare pricing and evaluate offers.
- Support negotiation and procurement decisions.

But giving an AI agent access to operational tools introduces another problem: **autonomy without accountability**. Sending an email, purchasing external data, or committing money should not happen silently.

There is no reason these capabilities should require surrendering control of your infrastructure, credentials, execution history, and business data to a hosted SaaS provider.

## What RawMate OS does

RawMate OS is an open-source AI agent runtime written in Rust.

It provides the infrastructure to build, execute, inspect, and extend procurement and sourcing agents locally.

You bring your own model API keys (BYOK). RawMate OS handles agent execution, tools, local persistence, permissions, approval gates, and event logging.

**Your machine runs the agents. Your credentials stay yours. Your workflows remain inspectable.**

### Core principles

| Principle | Implementation |
|---|---|
| Local execution | Agents execute on your machine |
| BYOK | You supply model provider credentials |
| Offline-first | Core runtime and local tools work without internet |
| Human approval | Sensitive actions require explicit approval |
| Event sourcing | Actions produce structured, validated events |
| Portable | Rust workspace with documented interfaces |
| Extensible | Custom agents, tools, workflows, and providers |
| Optional sync | Synchronize local events with a remote endpoint |

RawMate OS does not require a RawMate account to execute local agents or use direct model providers.

---

## Architecture

RawMate OS is a Rust workspace of 15 crates.

### System overview

```mermaid
flowchart TB
    subgraph Interfaces["Execution Interfaces"]
        CLI["rawmate run"]
        UI["rawmate ui"]
        MCP["rawmate mcp"]
    end

    subgraph Runtime["Local Rust Runtime"]
        SDK["Agent SDK"]
        PROTOCOL["Agent Protocol"]
        ENGINE["Agent Runtime"]
        APPROVAL["Approval Gates"]
        WORKFLOW["Workflow Engine"]
        MATCHING["Supplier Matching"]
    end

    subgraph Models["Model Providers · BYOK"]
        OPENAI["OpenAI Compatible"]
        ANTHROPIC["Anthropic"]
        GOOGLE["Google"]
        LOCAL["Ollama / LM Studio"]
        MOCK["Deterministic Mock"]
    end

    subgraph Tools["Built-in Tools"]
        DIRECTORY["Directory Search"]
        ENRICH["Company Enrichment"]
        DATA["Data Provider"]
        EMAIL["Email / IMAP"]
        PROCUREMENT["RFQ / Quotes"]
        NEGOTIATE["Negotiation"]
    end

    subgraph Storage["Local Persistence"]
        SQLITE["SQLite"]
        EVENTS["Event Queue"]
        KV["Local KV"]
    end

    subgraph Remote["Optional Remote Services"]
        SYNC["OS Sync Worker"]
        D1["Cloudflare D1"]
        MANAGED["Managed Data API"]
    end

    CLI --> ENGINE
    UI --> ENGINE
    MCP --> ENGINE

    SDK --> ENGINE
    PROTOCOL --> ENGINE
    ENGINE --> MODELS
    ENGINE --> APPROVAL
    ENGINE --> WORKFLOW

    MODELS --> OPENAI
    MODELS --> ANTHROPIC
    MODELS --> GOOGLE
    MODELS --> LOCAL
    MODELS --> MOCK

    ENGINE --> Tools
    Tools --> DIRECTORY
    Tools --> ENRICH
    Tools --> DATA
    Tools --> EMAIL
    Tools --> PROCUREMENT
    Tools --> NEGOTIATE

    ENGINE --> SQLITE
    SQLITE --> EVENTS
    SQLITE --> KV

    EVENTS -. Optional sync .-> SYNC
    SYNC --> D1
    DATA -. Managed billing .-> MANAGED
```

### Crate map

| Crate | Role |
|---|---|
| `rawmate-cli` | The `rawmate` binary — `run`, `ui`, `mcp`, `sync`, `directory`, `workflow`, `matching`, `demo` |
| `rawmate-config` | Layered TOML + `RAWMATE_*` env config; secrets via `key_env`/`token_env` names only |
| `rawmate-models` | Provider adapters: openai-compatible (reference), anthropic, google, ollama, deterministic mock |
| `rawmate-agent-protocol` | `AgentManifest` schema + `EventEnvelope` v0 contract + validation |
| `rawmate-agent-sdk` | `Agent`/`Tool`/`ApprovalGate`/`EventSink` traits |
| `rawmate-runtime` | Bounded tool-loop execution, approval gates, run persistence |
| `rawmate-memory` | Local SQLite store (runs, step logs, event queue, KV) |
| `rawmate-events` | Event validation + sync client |
| `rawmate-directory` | Local directory snapshot index (offline search) |
| `rawmate-tools` / `rawmate-domain` | Built-in tools + shared domain types |
| `rawmate-treg` | Data-provider client (direct or managed-proxy mode) |
| `rawmate-network` | Reference ingest server with scoped `rmt_` tokens |
| `rawmate-workflow` | Durable JSON workflows (retries, timeouts, handoffs, resume) |
| `rawmate-matching` | Deterministic supplier ranking against criteria |

### Tools

| Tool | What it does | Gate |
|---|---|---|
| `directory_search`, `company_profile` | Offline search over a local company snapshot | none |
| `data_catalog_search`, `data_call` | Browse and invoke a catalog of data-provider endpoints | approval |
| `company_enrich`, `company_enrich_batch` | Company + decision-maker enrichment pipeline | approval |
| `send_email` | SMTP outreach | approval |
| `mail_check` | IMAP inbox polling for replies | none |
| `rfq_create`, `quote_submit/list/compare` | Commercial RFQ/quote lifecycle | varies |
| `negotiation_open`, `negotiation_evaluate` | Structured negotiation scoring | varies |
| `emit_event`, `request_approval`, `http_get` | Runtime primitives (`http_get` host-allowlisted) | — |

---

## Quickstart

### From source (Rust ≥ 1.80)

```sh
cargo build --release -p rawmate-cli

cp rawmate.toml.example rawmate.toml   # or: rawmate init
export OPENAI_API_KEY=sk-...           # any provider your config names

rawmate doctor                         # verify config, keys, storage, directory
rawmate run --agent agents/examples/hello-buyer/agent.json \
  "Find me a sustainable packaging supplier in Vietnam"
```

### Prebuilt package (no Rust required)

Download `RawMate-OS-0.1.0-windows-x64.zip` from
[Releases](https://github.com/rawmatecustom/rawmate-os/releases), extract,
then run `install.ps1` (Windows) or `install.sh` (macOS/Linux). The installer
verifies `SHA256SUMS.txt` and runs a clean offline smoke test.

### Fully offline demo

```sh
rawmate demo buy --snapshot data/directory-snapshot.json.gz --json
```

A deterministic mock purchase — discover → shortlist → quote → award behind an
approval gate → order → deliver → return/refund. No API key, no network. Deny
the award with `--decision deny` (exit 2, no order).

### Three ways to drive agents

```sh
rawmate run --agent <manifest> "task"     # CLI, interactive approvals
rawmate ui                                # local web chat (loopback only)
rawmate mcp                               # stdio MCP server for Claude Desktop etc.
```

`rawmate ui` opens a browser chat where you pick an agent, send tasks, and
approve/deny gated actions. `rawmate mcp` exposes the same tools as
`rawmate_*` to any MCP client — approval behavior is controlled by
`[mcp] auto_approve` (`never` default | `paid` | `all`). See
[docs/MCP.md](docs/MCP.md).

---

## Model providers (BYOK)

```toml
# rawmate.toml
[model]
default_provider = "openai-compatible"
default_model = "gpt-4o-mini"

[providers.openai-compatible]
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"   # or Groq, OpenRouter, LM Studio…
key_env = "OPENAI_API_KEY"               # the env var holding your key
```

Adapters exist for OpenAI-compatible endpoints (the reference path),
Anthropic, Google, and Ollama. A `mock` provider gives deterministic offline
runs for demos and CI. **Keys live only in environment variables** — never in
config files, never logged, never sent anywhere but your chosen provider.

## Agents

An agent is a JSON manifest (`schema_version: "0.1.0"`) plus an optional
system prompt. It declares its side (buyer/supplier/shared), model provider,
allowed tools, required permissions/scopes, emitted event types, and which
actions need human approval.

```sh
rawmate agents --dir agents   # list discovered manifests
```

First-party examples in `agents/examples/`: `hello-buyer`, `buyer-discovery`,
`supplier-discovery`, `buyer-sourcing` (full clarify→discover→enrich→outreach→
quote→negotiation loop), `supplier-prospecting`, `company-enricher`, and
mock/demo agents. See [docs/AUTHORING_AGENTS.md](docs/AUTHORING_AGENTS.md).

## Offline-first and event sourcing

Everything persists to local SQLite (`~/.rawmate/rawmate.db`): runs with step
logs, a validated event queue, and KV storage. Agents emit structured event
envelopes (entity, provenance, inferred-vs-observed) that can never fabricate
contacts or mark inference as public fact.

`rawmate sync` optionally mirrors queued events, finished runs, and spend-ledger
KV to a remote endpoint — best-effort, never blocks offline work, and safe to
leave unconfigured.

## Optional: managed data + billing

Paid data-provider endpoints (`data_call`, `company_enrich`) work in two modes:

- **Direct** — your own provider token via `[data_provider] token_env`
  (`RAWMATE_DATA_TOKEN`). You pay the provider directly.
- **Managed** — point `mode = "rawmate"` at the official RawMate platform with
  an `rmt_` API token. The platform bills your wallet per call (with a
  disclosed margin), so you get one bill for data + a hosted event mirror.

Config and env details: [rawmate.toml.example](rawmate.toml.example) and
[.env.example](.env.example).

---

## Design principles

- **BYOK** — RawMate never pays your inference and never sees your keys.
- **Honest capabilities** — tools fail loudly rather than fabricate results;
  example prompts forbid inventing suppliers, prices, or contacts.
- **Approval before consequences** — spend and send actions require explicit
  human approval (CLI prompt, UI button, or MCP `auto_approve` policy).
- **Event integrity** — envelopes validate before persistence; the server
  re-validates everything.
- **Offline-first** — zero-network operation is the default, not a fallback.

## Limits (honest)

- `rawmate mcp` is **stdio-only** — hosted ChatGPT-style connectors are not
  supported yet.
- `rawmate ui` is a **loopback single-user** surface, not a hosted product.
- Anthropic/Google adapters are best-effort; the OpenAI-compatible path is the
  reference implementation.
- No WASM sandbox, vector memory, or streaming UI yet.
- Prebuilt binaries are unsigned — expect SmartScreen/Gatekeeper warnings;
  verify `SHA256SUMS.txt`.
- Linux/macOS packages are not yet published; build from source or contribute
  packaging.

## Repository layout

```
crates/               # 15-crate Rust workspace (see crate map above)
agents/examples/      # first-party agent manifests + system prompts
docs/                 # specs: MCP, authoring, manifest schema, event spec…
packaging/            # portable zip builders + installers
scripts/              # verification and acceptance harnesses
rawmate.toml.example  # starter config
```

## Docs

- [ROADMAP.md](ROADMAP.md) — phase status board
- [docs/MCP.md](docs/MCP.md) — `rawmate mcp` contract and desktop setup
- [docs/AUTHORING_AGENTS.md](docs/AUTHORING_AGENTS.md) — write your own agents
- [docs/MANIFEST_SPEC.md](docs/MANIFEST_SPEC.md) — manifest schema reference
- [docs/SOURCING_E2E.md](docs/SOURCING_E2E.md) — end-to-end sourcing walkthrough
- [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md)
- [AGENTS.md](AGENTS.md) — operational reference for contributors/agents

## License

Apache-2.0 — see [LICENSE](LICENSE).
