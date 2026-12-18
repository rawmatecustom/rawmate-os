# Agent SDK and third-party agents

`rawmate-agent-sdk` is the public contract for first-party and third-party
agents. Most agents do not implement the `Agent` trait: they ship a manifest +
system prompt, and the runtime's tool loop drives the model. Implement
`Agent` only for bespoke orchestration, non-LLM logic, or multi-step
pipelines.

The manifest is the language-neutral contract; Rust is the reference
implementation. See `docs/AUTHORING_AGENTS.md` for prompt/tool authoring and
`agents/registry/README.md` for the local registry layout.

## Manifest

Required: `schema_version` (`0.1.0`), `id`, `name`, `version`, and `side`
(`buyer`, `supplier`, or `shared`). Provide either `system_prompt` or
`system_prompt_file` (relative to the manifest). Optional fields include
`developer`, `license`, `model`, `tools`, `permissions`, `events_emitted`,
`approvals`, `inputs`, and `outputs`.

Rules that matter operationally:

- `tools` must resolve to tools the runtime can expose; undeclared tools are
  not available.
- `events_emitted` should be the exact set of event types the agent may emit.
- `approvals` names actions that require an explicit human decision before a
  side effect.
- Keep `id` stable; changing it changes provenance and event identity.
- Do not put secrets, API keys, or customer data in manifests or prompts.

## Tool contract

A tool implements `name`, `description`, `parameters` (JSON Schema), and
`execute(args, ctx)`. `FnTool`/closure tools remove the boilerplate. The model
sees only declared tools and their schemas.

`ToolContext` carries the agent id/version, an `EventSink`, an `ApprovalGate`,
and an optional HTTP client. Tools emit events through the sink; they do not
call the network/central API directly. Use `request_approval` or
`ApprovalRequest` before side effects, and return `ToolError::ApprovalRequired`
when the action itself needs a gate.

Errors are part of the contract:

- `InvalidArgs` — malformed/missing arguments (do not retry blindly).
- `Failed` — execution failure; the runtime decides retryability by error
  class.
- `ApprovalRequired` — the action needs a human decision.

`tool_specs` converts tools to model-facing `ToolSpec` values; keep names,
descriptions, and schemas aligned with what `execute` accepts.

## Event contract

Events are `EventEnvelope` values with schema/version, stable event/idempotency
keys, agent/version, event type, entity, payload, provenance, visibility, and
optional license/consent metadata. `EventEnvelope::validate` enforces:

- non-empty event type and entity type/id;
- payload at most 64 KB;
- inferred events cannot be public;
- public events need a non-private license scope;
- contact/person entities cannot be public without a consent reference.

Emit private events by default. Redact secrets and personal data before
emitting; the runtime does not scrub arbitrary payloads for you. Event
idempotency keys must be stable per logical event so retries dedupe.

## Approvals and testing

Use `AlwaysApprove`/`AlwaysDeny` only in tests/demos; never wire
`AlwaysApprove` to untrusted input. `ApprovalRequest` records the action and
human-readable detail. A denied side effect must stop or fail the step, not
retry automatically unless the workflow explicitly retries that error class.

Test compatibility at the SDK boundary: tool context/spec alignment, error
variants, approval recording, event validation, manifest validation, and sink
ordering. `cargo test -p rawmate-agent-sdk` runs these. Add integration tests
that drive a manifest through the runtime when the agent is more than a
contract example.

## Registry and packaging

The local layout is one directory per agent with `agent.json` plus optional
prompt/assets; see `agents/registry/README.md` and
`agents/registry/example/`. Point the agent loader at that directory (workflow
`--agents-dir`, or the `agents` command's directory option). For distribution,
include the manifest, prompts, dependencies/tool declarations, a license, and
a test/example; keep the manifest version aligned with the prompt/tool
behavior.