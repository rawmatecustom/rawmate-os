# Example Agents

| Agent ID | Side | What it demonstrates |
|----------|------|----------------------|
| `rawmate/hello-buyer` | buyer | Minimal agent: echo/uuid tool calling and a `company.discovered` event. |
| `rawmate/buyer-discovery` | buyer | Sourcing-need elicitation with clarifying questions; emits `demand.created` / `company.discovered` (private) from user-stated facts only. |
| `rawmate/supplier-discovery` | supplier | Capability/ICP elicitation with clarifying questions; emits `capability.observed` / `company.discovered` (private) from supplier-stated facts only. |
| `rawmate/demand-analyst` | buyer | Turns a vague purchasing need into a structured demand brief; emits `demand.created` (private, `inferred` when the brief is a model interpretation) grounded in directory data. |
| `rawmate/supplier-outreach-drafter` | supplier | Drafts outreach/quote-response messages for human review only — never sends; approvals-gated, private events only. |
| `rawmate/orders-fulfilment` | buyer | Mock Phase 9 sample-to-invoice state-flow walkthrough with approval gates; prompt-level only, no persistence or enforcement (see `docs/PHASE9_ORDERS.md`). |
| `rawmate/commercial-workflow` | buyer | Mock Phase 8 requirement → RFQ → quotation → negotiation → award flow with approval/redaction gates; prompt-level only (see `docs/PHASE8_COMMERCIAL.md`). |
| `rawmate/phase10-intelligence` | buyer | Mock Phase 10 permissioned aggregate query with suppression/insufficient-data handling; prompt-level only (see `docs/PHASE10_INTELLIGENCE.md`). |

`hello-buyer` uses only built-in tools (`echo`, `uuid`, `emit_event`,
`request_approval`). The discovery/analyst/drafter examples also use
`directory_search` and `company_profile`, which read the local directory
snapshot (`[directory] snapshot_path` or `RAWMATE_DIRECTORY_SNAPSHOT`) and
fail honestly when none is configured — the prompts instruct agents to say
so rather than fabricate results.

For the SDK/tool/event/approval contract and the local registry layout, see
`docs/AGENT_SDK.md` and `agents/registry/README.md`.
