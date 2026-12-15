# Example Agents

| Agent ID | Side | What it demonstrates |
|----------|------|----------------------|
| `rawmate/hello-buyer` | buyer | Minimal agent: echo/uuid tool calling and a `company.discovered` event. |
| `rawmate/buyer-discovery` | buyer | Sourcing-need elicitation with clarifying questions; emits `demand.created` / `company.discovered` (private) from user-stated facts only. |
| `rawmate/supplier-discovery` | supplier | Capability/ICP elicitation with clarifying questions; emits `capability.observed` / `company.discovered` (private) from supplier-stated facts only. |

All examples use only built-in tools (`echo`, `uuid`, `emit_event`,
`request_approval`). Directory and enrichment tools are not yet
available; the agents are instructed to say so honestly rather than
fabricate results.
