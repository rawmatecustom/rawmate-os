# Agent Manifest Spec — schema_version "0.1.0"

Reference for the agent manifest format enforced by
`AgentManifest::parse` / `AgentManifest::validate` in
`crates/rawmate-agent-protocol/src/lib.rs`. JSON document, UTF-8.

## Validation rules (exactly what the code enforces)

`AgentManifest::parse(json)`:

1. Deserializes the JSON into `AgentManifest`. Any serde failure (malformed
   JSON, wrong types, missing *required* struct fields) returns
   `ManifestError::MissingField("valid JSON")`.
2. Runs `validate()`:
   - `schema_version` must equal `"0.1.0"` exactly → else
     `ManifestError::UnsupportedVersion`
   - `id`, `name`, `version` must be present and non-empty after `trim()` →
     else `ManifestError::MissingField(<field>)`
   - `side` must be exactly `"buyer"`, `"supplier"`, or `"shared"` → else
     `ManifestError::BadSide`

Note: `schema_version`, `id`, `name`, `version`, `side` have **no serde
defaults**, so they are also required at deserialization. All other fields
default when absent.

## Fields

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `schema_version` | string | yes | — | Must be `"0.1.0"`. Versioned so old runtimes reject unknown schemas. |
| `id` | string | yes | — | Stable agent id, e.g. `"rawmate/hello-buyer"`. Used for runs, events, provenance. |
| `name` | string | yes | — | Human-readable display name. |
| `description` | string | no | `""` | Free text. |
| `version` | string | yes | — | Agent version, e.g. `"0.1.0"`. Recorded on runs/events. |
| `developer` | string | no | `""` | Author/org. |
| `license` | string | no | `""` | SPDX-ish string. |
| `side` | string | yes | — | `"buyer"` \| `"supplier"` \| `"shared"`. Which side of the market the agent represents. |
| `system_prompt` | string \| null | no | `null` | Inline system prompt text. |
| `system_prompt_file` | string \| null | no | `null` | Prompt file path **relative to the manifest's directory**. When set, the runtime reads the file; it takes precedence over `system_prompt` (`load_manifest_file` in `rawmate-runtime`). |
| `model` | object \| null | no | `null` | `{ "provider": string, "model": string? }`. `provider` names a `[providers.<name>]` block in `rawmate.toml`; `model` optionally overrides the model id and the runtime applies it when building the provider (`AgentRuntime::model_for`). When `model` is absent, `model.default_provider` from config is used. |
| `tools` | string[] | no | `[]` | Tool-name allowlist resolved against the runtime registry. **Empty = all registered tools.** Calls to undeclared tools are rejected (`tool_not_declared`); unknown names are never exposed to the model. |
| `permissions` | string[] | no | `[]` | API scopes the agent needs when connected to the RawMate central network. Declarative in Phase 1. |
| `events_emitted` | string[] | no | `[]` | Event types the agent is allowed to emit. Runtime-enforced per run: `ManifestEventSink` rejects any other type; empty means unrestricted (same convention as `tools`). |
| `approvals` | string[] | no | `[]` | Action names requiring human approval (e.g. `send_message`, `spend_money`). Manifest entries are informational — the runtime does not auto-gate by name; agents must call the `request_approval` tool before the consequential action. |
| `inputs` | object | no | `{}` | `BTreeMap<String, Value>` — free-form descriptors of expected inputs (convention: `{ "<name>": { "type": ..., "description": ... } }`). Not schema-validated. |
| `outputs` | object | no | `{}` | Same shape as `inputs`, for declared outputs. Not schema-validated. |

## Example

```json
{
  "schema_version": "0.1.0",
  "id": "rawmate/hello-buyer",
  "name": "Hello Buyer",
  "description": "Minimal example agent.",
  "version": "0.1.0",
  "developer": "RawMate",
  "license": "Apache-2.0",
  "side": "buyer",
  "system_prompt_file": "system_prompt.md",
  "model": { "provider": "openai-compatible" },
  "tools": ["echo", "uuid", "emit_event", "request_approval"],
  "permissions": [],
  "events_emitted": ["agent.run.completed", "company.discovered"],
  "approvals": ["send_message", "spend_money"],
  "inputs": { "message": { "type": "string", "description": "The user's request" } },
  "outputs": { "answer": { "type": "string" } }
}
```

Canonical example: `agents/examples/hello-buyer/agent.json`.

## Discovery behavior

`load_manifest_dir` (`crates/rawmate-runtime/src/lib.rs`) recursively scans a
directory for `*.json` files:

- Files that parse and validate are loaded as manifests.
- Files containing `"schema_version"` that fail validation abort the load with
  an error (a broken manifest is surfaced, not silently skipped).
- Other JSON files (no `schema_version` key) are ignored.

`load_manifest_file` additionally resolves `system_prompt_file` relative to the
manifest's parent directory; a missing/unreadable prompt file is an error.

## Versioning

`MANIFEST_SCHEMA_VERSION` is `"0.1.0"`. Bump the constant and add migration
handling when the schema changes; manifests with any other `schema_version`
are rejected outright.
