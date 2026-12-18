# Agent Registry (local example layout)

A registry entry is a directory containing an `agent.json` manifest. The
`example/` directory is a minimal, valid template:

```
agents/registry/
  README.md
  example/
    agent.json
    system_prompt.md
```

Copy `example/` (or an existing `agents/examples/` entry) into the directory
your agent loader scans. Workflow runs use `--agents-dir`; the `agents` command
uses its own directory option. A manifest is resolved relative to its own
directory, so `system_prompt_file` paths stay local.

## Required manifest fields

- `schema_version`: `"0.1.0"` for this runtime.
- `id`, `name`, `version`, `side` (`buyer`, `supplier`, or `shared`).
- `system_prompt` or `system_prompt_file` (use one; file paths are relative to
  the manifest).
- `tools`: tool names the runtime may expose. Do not declare a tool you cannot
  implement or resolve.
- `events_emitted`: event types the agent may emit. Keep the list tight.
- `approvals`: actions that need an explicit human decision.

Optional fields include `developer`, `license`, `model`, `permissions`,
`inputs`, and `outputs`. See `docs/AGENT_SDK.md` and
`docs/AUTHORING_AGENTS.md` for the full contract.

## Third-party checklist

1. Validate the manifest with the CLI/SDK before publishing.
2. Declare only the tools, events, permissions, and approvals the agent needs.
3. Keep secrets out of manifests, prompts, and examples; use the configured
   provider/secret store at runtime.
4. Emit private events by default. Public events need a license scope, inferred
   facts cannot be public, and contact events need consent when public.
5. Include a test or example that shows the tool/event/approval behavior.
6. Version the manifest and prompt together; do not change `id` silently.

## Example

`example/agent.json` is a shared agent that uses `echo`, emits only private
`company.discovered`, and requires approval for `send_message`. It is a
contract/template, not a production integration.