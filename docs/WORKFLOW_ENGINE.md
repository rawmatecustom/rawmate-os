# WORKFLOW_ENGINE.md — Phase 5 workflow engine design

Design doc for `crates/rawmate-workflow` and its integration with
`rawmate-runtime`. Target end-state; an implementation is in progress —
divergences from this doc should be reconciled in the doc, not silently.

A **workflow** is a deterministic, resumable orchestration of agent runs and
tool calls declared in a JSON/YAML document. It exists because the
single-prompt tool loop (`run_prompt_agent`) cannot express multi-stage
processes like "search → research each candidate → verify contacts →
request enrichment → synthesize" with explicit retries, timeouts, approvals,
and pause/resume across process restarts.

Non-goals for v1: no distributed workers, no cross-machine handoff, no
workflow marketplace, no arbitrary user code — steps are declarative and
invoke only registered tools or agent manifests.

---

## 1. Manifest format

Workflows are JSON documents (YAML accepted later via the same serde
model). `schema_version` is required and must equal `"0.1.0"`; unknown
versions are rejected, same convention as agent manifests
(`MANIFEST_SPEC.md`).

```jsonc
{
  "schema_version": "0.1.0",
  "id": "rawmate/buyer-discovery-v1",
  "name": "Buyer Discovery Workflow",
  "description": "...",
  "version": "0.1.0",
  "inputs": {
    "message": { "type": "string", "description": "User's sourcing request" }
  },
  "steps": [ /* see §2 */ ],
  "on_failure": "fail"   // "fail" | "continue" — default "fail"
}
```

### Step kinds

Every step has: `id` (unique within the workflow), `kind`, optional
`name`, `timeout_secs` (default 300, 0 = no timeout), `on_error`
(`"fail"` | `"retry"` | `"skip"`), and `outputs` mapping.

| kind | Purpose | Required fields |
|---|---|---|
| `agent_run` | Run an agent manifest (prompt agent or SDK agent) as a bounded sub-run | `agent` (manifest path or registered id), `input` (template) |
| `tool_call` | Invoke one registered tool directly (no model) | `tool`, `args` (template) |
| `delay` | Sleep | `duration_secs` |
| `condition` | Branch on a template expression | `when` (expression), `then`/`else` step-id lists or inline steps |
| `join` | Wait for named parallel branches | `wait_for` (step-id list) |
| `handoff` | Pause the workflow and hand control to a human or another agent; resume via CLI/API | `prompt`, `resume_as` ("user_input" \| agent id) |

`parallel` is not a step kind — it is expressed by giving multiple steps the
same `after` dependency, or by a `parallel` block containing child steps
(simplest v1 choice: **a `parallel` step kind** that runs children
concurrently and collects results — see OPEN QUESTION §7).

### Retries

```jsonc
{ "id": "s2", "kind": "tool_call", "tool": "directory_search",
  "args": { "query": "{{inputs.message}}" },
  "retry": { "max_attempts": 3, "backoff_ms": [500, 2000, 8000],
             "retry_on": ["timeout", "rate_limited", "transient"] } }
```

Retryable error classes: `timeout`, `rate_limited`, `transient` (5xx,
network). Non-retryable: `validation`, `tool_not_declared`,
`approval_denied`, `payment_required` (surface to caller, don't retry).
Default: no retry. Attempt count is part of step state (§4) so resume never
re-runs an attempt that already succeeded.

### Cancellation & timeouts

- `timeout_secs` per step and optional `timeout_secs` at workflow top level.
- Cancellation is cooperative: the runtime sets a `CancelToken` (tokio
  `CancellationToken`) checked between steps, between model rounds inside an
  `agent_run`, and inside `delay`. In-flight HTTP/model calls are aborted,
  not awaited.
- `rawmate workflow cancel <run-id>` sets status `cancelled`; a running
  engine observes the token at the next checkpoint. Hard-kill of the process
  mid-step leaves the run `running`; on restart it is **resumed** (§4), not
  marked failed — unless `stale_after_secs` elapses, then `interrupted`.

### Approvals inside workflows

A step may declare `requires_approval: { "action": "spend_money",
"detail_template": "..." }`. Before executing, the engine calls the same
`ApprovalGate` used by `request_approval` (CLI prompt or `--yes` deny-all).
Denied approval fails the step with `approval_denied` (non-retryable) and
emits `tool.call.completed` with `status: denied` — never silently skips.

---

## 2. Data flow between steps

Steps communicate through a typed **context** — a JSON object scoped to the
run. `{{path}}` templates resolve against `inputs`, `steps.<id>.output`,
and `vars`:

```jsonc
{ "args": { "query": "{{inputs.message}}", "limit": 10 } }
```

Template syntax is deliberately minimal: `{{a.b.c}}` dotted lookup, `{{#each}}`
is NOT supported in v1 (use `condition`/`agent_run` to decompose). Missing
keys resolve to `null` and are validation errors at step start unless the
field is marked optional — fail fast, never pass `"{{typo}}"` to a tool.

`agent_run` output is the sub-run's final assistant message **plus** a
`structured` field when the manifest declares `outputs` and the model
produced parseable JSON (same convention as today — see
`run_prompt_agent` in `rawmate-runtime`).

---

## 3. Referencing agents

- `agent` accepts: (a) a path to an `agent.json` manifest, (b) a manifest
  `id` discovered via `load_manifest_dir`, (c) a built-in archetype name
  once the registry lands (Phase 11).
- The sub-run inherits the workflow run's `Memory`, `EventSink`, and
  `ApprovalGate` — so events emitted inside `agent_run` steps are attributed
  to the workflow's `agent_id` with `provenance.source` noting the step.
- The sub-agent's `tools` allowlist still applies; a workflow cannot grant a
  tool the manifest doesn't declare.
- Recursion is forbidden: an `agent_run` step may not reference a workflow
  that (transitively) references itself. Depth cap: 8 nested `agent_run`
  levels.

---

## 4. Persistent state & resume

New tables in `rawmate-memory` (same SQLite file, same `rusqlite` bundled
approach):

```sql
CREATE TABLE IF NOT EXISTS workflow_runs (
    id TEXT PRIMARY KEY,               -- uuidv7
    workflow_id TEXT NOT NULL,
    workflow_version TEXT,
    status TEXT NOT NULL,              -- queued|running|waiting_approval|
                                       -- |waiting_handoff|completed|failed|
                                       -- |cancelled|interrupted
    input TEXT NOT NULL DEFAULT '{}',
    context TEXT NOT NULL DEFAULT '{}',-- accumulated step outputs/vars
    current_step TEXT,
    error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    started_at TEXT,
    finished_at TEXT
);
CREATE TABLE IF NOT EXISTS workflow_step_runs (
    run_id TEXT NOT NULL REFERENCES workflow_runs(id),
    step_id TEXT NOT NULL,
    attempt INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL,              -- pending|running|completed|failed|
                                       -- |skipped|denied
    output TEXT,
    error TEXT,
    started_at TEXT,
    finished_at TEXT,
    PRIMARY KEY (run_id, step_id, attempt)
);
```

**Resume semantics (the important part):**

- State is written **before** a step starts (`running`) and **after** it
  finishes (`completed`/`failed`/`skipped`), inside one SQLite transaction.
- On `rawmate workflow resume <run-id>` or automatic resume at CLI start:
  load `workflow_runs` + all `workflow_step_runs`; steps with a `completed`
  attempt are not re-executed — their stored `output` is replayed into
  context. Steps with `running` status at crash time are treated as
  `interrupted` and retried from attempt N+1 (their side effects may have
  partially happened — this is why `emit_event`/`submit_contribution`
  idempotency keys include the step id + attempt).
- `waiting_approval` / `waiting_handoff` runs resume by re-prompting the
  gate; a `delay` step persists its deadline so resume doesn't restart the
  sleep.
- Non-determinism warning: `agent_run` steps are **not** replayed
  byte-identically — the model may answer differently on resume of a
  *failed* attempt. Completed steps are always replayed from storage.
  Document this; do not pretend workflows are replayable.

Events: emit `agent.run.started|completed|failed` for the workflow run
itself (entity_type `workflow`), and `tool.call.completed` per step.
Workflows appear in `rawmate runs` alongside chat runs via the shared
`runs` table (`kind = 'workflow'`).

---

## 5. Runtime integration

```
rawmate run --agent agents/examples/buyer-discovery/agent.json "find HVAC…"
    └─ AgentRuntime::run_prompt (unchanged — single-shot tool loop)

rawmate workflow run workflows/buyer-discovery.json --input message="find HVAC…"
    └─ WorkflowEngine::run
         ├─ loads manifest, validates, creates workflow_runs row
         ├─ topological step scheduler (sequential unless parallel/join)
         ├─ agent_run → AgentRuntime::run_prompt_agent (sub-run, kind='agent')
         ├─ tool_call → ToolRegistry::call (ToolContext carries run_id,
         │              step_id, attempt for idempotency)
         ├─ delay/handoff/condition/join → engine-internal
         └─ persists every transition; emits events via run's EventSink
```

`WorkflowEngine` lives in `rawmate-workflow` and depends on
`rawmate-agent-sdk` traits (`Agent`, `Tool`, `ApprovalGate`, `EventSink`),
`rawmate-memory`, `rawmate-agent-protocol`. `rawmate-runtime` gains a thin
`run_workflow` entry that wires the engine to the same registry/config —
the engine must not duplicate manifest loading or provider resolution
(`AgentRuntime::model_for`/`tools_for` are reused).

`rawmate-cli` additions (implemented; JSON on stdout, run store under
`~/.rawmate/workflows` or `--store DIR`):

```
rawmate workflow validate <file>
rawmate workflow run <file> [--input k=v ...] [--store DIR]
rawmate workflow status <run-id> --store DIR
rawmate workflow resume <run-id> [--input k=v ...] --store DIR
rawmate workflow cancel <run-id> --store DIR
```

Exit codes for `workflow run`/`resume`: 0 when the run completed or is paused
at a handoff, 2 when it failed, 1 on usage/manifest/store errors. Outputs are
JSON: `status`, `outputs` per step, and on failure `failed_step` +
`error_class`; a paused run also carries `pause` (step, prompt, `resume_as`)
and a ready-to-use `resume_command`. `resume` sends `--input` values through
as strings, since they become the handoff step's output and templates
interpolate them into tool args. Runs live in the JSON store, not the SQLite
`runs` table, so `rawmate runs` does not list them.

`agent_run` steps are executed through the CLI's `AgentRunner`
(`crates/rawmate-cli/src/agent_runner.rs`): it resolves the agent by manifest
path or registered id under `--agents-dir` (default `agents`), checks that the
agent's provider is configured, and runs the manifest through
`rawmate_runtime`'s prompt loop with the same tool registry, memory store and
approval gate as the workflow. The step output is a stable projection
(`answer`, `steps`, `model`, `provider`) — the sub-run id and token counters
are omitted so repeated runs produce the same JSON. A missing agent fails the
step with `agent_not_found`; an unconfigured provider fails with `validation`
and a clear message. The CLI never fabricates an agent output, and sub-runs
are persisted in the same SQLite memory DB (visible to `rawmate runs`).

Steps with `requires_approval` are gated by an interactive prompt showing the
action and the (template-resolved) detail; `--yes` denies all approvals
instead of prompting. A denied step records `denied`, fails the run with
`approval_denied`, and is not retried even if the step's retry policy lists
`approval_denied` (the denial short-circuits the engine's retry loop).

`rawmate matching rank` (implemented alongside the engine) uses the same
snapshot resolution as `rawmate directory` (`--snapshot`, else
`[directory] snapshot_path` / `RAWMATE_DIRECTORY_SNAPSHOT`), parses criteria
with `rawmate_matching::parse_criteria_json`, and ranks with
`DirectoryIndex::rank_all`. `--limit/--offset` slice that full ranking;
`--all` returns every row. JSON output includes `score`, `excluded`,
`exclusion_reasons`, per-criterion evidence, and `eligible_total`/`total` so
pagination is unambiguous.

---

## 6. Example: buyer-discovery decomposed

Today `rawmate/buyer-discovery` is one prompt + tool loop. The workflow
version makes each stage explicit and resumable:

```jsonc
{
  "schema_version": "0.1.0",
  "id": "rawmate/buyer-discovery-flow",
  "name": "Buyer Discovery Flow",
  "version": "0.1.0",
  "inputs": {
    "message": { "type": "string" }
  },
  "steps": [
    {
      "id": "clarify",
      "kind": "agent_run",
      "agent": "rawmate/buyer-discovery",
      "input": { "message": "{{inputs.message}}\n\nAsk clarifying questions if the request lacks product, quantity, or delivery location. If complete, reply with a one-line structured summary." },
      "timeout_secs": 300
    },
    {
      "id": "search",
      "kind": "tool_call",
      "tool": "directory_search",
      "args": { "query": "{{steps.clarify.output.structured.product}}", "country": "{{steps.clarify.output.structured.country}}", "limit": 10 },
      "retry": { "max_attempts": 3, "backoff_ms": [500, 2000, 8000], "retry_on": ["timeout", "transient"] }
    },
    {
      "id": "enrich-top3",
      "kind": "agent_run",
      "agent": "rawmate/company-research",
      "input": { "companies": "{{steps.search.output.results[0..3]}}", "task": "Summarize capabilities and fit; do not invent contact details." },
      "timeout_secs": 600,
      "requires_approval": { "action": "spend_money", "detail_template": "May request paid enrichment for shortlisted companies" }
    },
    {
      "id": "handoff-to-user",
      "kind": "handoff",
      "prompt": "Shortlist ready — approve outreach or request changes?",
      "resume_as": "user_input"
    },
    {
      "id": "emit-demand",
      "kind": "agent_run",
      "agent": "rawmate/buyer-discovery",
      "input": { "message": "Emit demand.created and company.discovered events for the approved shortlist only." }
    }
  ],
  "on_failure": "fail"
}
```

Note `results[0..3]` slicing — OPEN QUESTION §7: either implement a minimal
slice syntax or require the clarifying agent to emit a bounded list.

---

## 7. Open questions

1. **Parallel semantics.** Is `parallel` a step kind with child steps, or
   implicit via shared `after` deps? Implicit deps are more general but
   harder to validate; a `parallel` block is easier to resume (children are
   just steps). Leaning: `parallel` block.
2. **Slice/index syntax in templates** (`results[0..3]`). Options: minimal
   JMESPath-like subset, or constrain to whole-value passing + let
   `agent_run` sub-prompts bound the data. Cost of a template engine vs.
   prompt-side bounding.
3. **Workflow-in-workflow.** Allow `kind: workflow` step (composition) or
   only `agent_run`? Composition is powerful but multiplies resume
   complexity; defer to v2 unless a real need appears.
4. **Where workflows live.** `workflows/` top-level dir vs. inside agent
   manifest dirs? `load_manifest_dir` currently loads every `*.json` with
   `schema_version` — a workflow file dropped in `agents/` would be parsed
   as a (failing) manifest. Needs a distinct `workflow_schema_version` key
   or a separate scan dir.
5. **Handoff transport.** v1 = CLI prompt only. Remote handoff (approve
   from phone/web) needs an API — Phase 8+ concern, but the state model
   (`waiting_handoff`) should not preclude it.
6. **Cost accounting.** Sub-runs share the parent run row or get their own
   `runs` rows? Own rows give better telemetry but complicate
   `workflow_runs.context` assembly. Proposal: own rows, `parent_run_id`
   column on `runs`.

---

## 8. v1 implementation notes (reconciliation)

Implemented in `crates/rawmate-workflow` (crate version 0.1.0). This section
records the choices taken so the implementation is not silently divergent.

1. **Parallel semantics (§7.1).** `parallel` is a step kind with inline child
   steps (`"steps": [...]`). Children may not declare `after`; they run
   concurrently in-task and their outputs are collected into a JSON object
   keyed by child id. `wait_for`/`join` are rejected at validation time.
2. **Slice/index syntax (§7.2).** Implemented as a minimal path syntax:
   `{{steps.x.output.items[0..3]}}` (half-open slice) and `{{...[0]}}`
   (index) anywhere in a path. A whole-string `{{...}}` preserves the JSON
   type (arrays/objects/numbers); inside a larger string it interpolates.
3. **Workflow-in-workflow (§7.3).** Not supported in v1; `agent_run` is the
   only composition mechanism.
4. **Workflow location (§7.4).** The engine takes a parsed manifest; directory
   loading is a CLI concern. `load_manifest_dir` semantics are unchanged, so
   workflows should live outside `agents/` or get a separate scan.
5. **Handoff transport (§7.5).** v1 pause/resume is in-process: a `handoff`
   step pauses the run with status `waiting_handoff` and a `PauseInfo`
   (step id, prompt, resume_as). `engine.resume(run_id, Some(input))` records
   the handoff step completed with that input and continues. No CLI prompt is
   built yet; the CLI can call `resume` with user input. Nested handoffs are
   rejected.
6. **Cost accounting (§7.6).** Not implemented; the engine keeps one run row
   and step attempts, no sub-run rows.
7. **Timeouts.** Per-step `timeout_secs` (default 300, 0 = none) and a
   workflow-level `timeout_secs` (or engine default). A workflow timeout
   finishes the run as `failed` with `error_class = timeout` and records the
   current step as failed; it does not mark the run `cancelled`.
8. **Skipped branches.** When a condition does not take a branch, the untaken
   children are recorded as `skipped` attempts with a `transient`-class error
   (`step '<id>' not taken by condition '<id>'`) and a null output. They are
   not retried and do not fail the run.
9. **Retries.** `retry_on` defaults to the transient classes
   (`timeout`, `rate_limited`, `transient`). `validation`,
   `tool_not_declared`, `approval_denied`, and `payment_required` are
   non-retryable and fail the step immediately. Backoff uses the configured
   `backoff_ms` list (replicating the last entry) or exponential 500ms *
   2^(n-1).
10. **Persistence/resume.** `RunStore` trait with an in-memory implementation
    and an atomic JSON-file store (temp file + rename; corrupt file is a
    store error). Every attempt is recorded. `resume` replays completed
    steps and re-executes from the first incomplete step; conditions
    re-evaluate their branch on resume. A handoff resume supplies the handoff
    step output.
11. **Concurrency/Send.** Parallel branches are polled in-task with
    `FuturesUnordered`; consequently a run future is not `Send` and must not
    be `tokio::spawn`ed on a multi-thread runtime (await it directly or use a
    current-thread runtime). This is a v1 limitation, not a documented
    requirement.
