# EVENT_SPECIFICATION.md — Universal Event Network (v0 draft)

Phase 0 deliverable. Defines the event envelope every agent (local or hosted)
can emit, the visibility model, and how it maps onto what exists today.

---

## 1. Design constraints from the spec (Part 9)

Every event carries: `event_id`, `tenant_id`, `installation_id`, `agent_id`,
`event_type`, `entity_type`, `entity_id`, `schema_version`, `structured_payload`,
`source`, `provenance`, `visibility`, `sharing_policy`, `consent_reference`,
`created_at`, `idempotency_key`.

Non-negotiables:
- Login is not consent. Visibility is per-event, declared by the emitter and
  enforceable server-side.
- Private commercial data (negotiated prices, private messages, orders) never
  leaves the tenant boundary.
- Model hypotheses are labeled as such; never stored as confirmed intent.
- Idempotent ingestion: `idempotency_key` dedupes retries.

## 2. Event envelope (proposed wire format)

```jsonc
{
  "schema_version": "0.1.0",
  "event_id": "uuidv7",
  "idempotency_key": "agent-scoped unique string",
  "tenant_id": "rawmate user/tenant id (assigned at install auth)",
  "installation_id": "uuid — one per `rawmate` CLI install",
  "agent_id": "manifest id or registry id",
  "agent_version": "semver",
  "event_type": "supplier.discovered",          // dotted namespace, §4
  "entity": { "type": "company", "id": "domain|slug|key" },
  "occurred_at": "ISO-8601",
  "observed_at": "ISO-8601",
  "payload": { /* event-type-specific, schema-validated */ },
  "provenance": {
    "source": "agent_name/1.2.0",
    "method": "directory_search|web_observation|user_input|inference",
    "evidence_refs": ["url-or-artifact-id"],
    "confidence": 0.0-1.0,          // null when not applicable
    "inferred": false               // MUST be true for model-generated claims
  },
  "visibility": "private|shared|public",
  "sharing_policy": "tenant|network_aggregate|public",
  "consent_reference": "optional pointer to user consent record",
  "license_scope": "private|attributed|public"   // aligns w/ contributions today
}
```

Validation rules:
- `inferred: true` events cannot carry `visibility: public` unless a human
  review step promotes them (ties into existing contribution review queue).
- `visibility: private` events are stored tenant-scoped only; never aggregated.
- `public` requires `license_scope` in {attributed, public} and provenance.
- Size cap payload (proposal: 64 KB) to keep ingestion cheap on Workers.

## 3. Visibility classes → enforcement

| Class | Stored | Readable by | Aggregation |
|---|---|---|---|
| `private` | tenant-scoped rows only | tenant owner + service role | never |
| `shared` | tenant + authorized counterparties (e.g. RFQ counterparty) | scoped per relationship | only with consent_reference |
| `public` | network-wide, review-gated | anyone (API/MCP/directory) | yes, with provenance |

Existing precedent: `intelligence_contributions.license_scope`
(private|attributed|public) + `status: pending` review — the contribution queue
**is** the human-review gate for public promotion. Reuse it rather than inventing
a second review pipeline.

## 4. Event taxonomy v0 (namespace → examples)

Discovery & research:
- `company.discovered`, `company.profile.updated`, `company.verified`
- `product.discovered`, `product.specification.created`, `product.classified`
- `contact.discovered`, `contact.verified`, `contact.suppressed` (opt-out!)
- `supplier.discovered`, `supplier.capability.observed`, `buyer.discovered`
- `demand.created`, `demand.updated`, `demand.expired` — `inferred` flag
  distinguishes real requirements from model hypotheses

Commercial workflow (Phase 8+, tenant-private by default):
- `rfq.created`, `rfq.sent`, `rfq.response.received`
- `quotation.received`, `quotation.counter_offer`, `negotiation.accepted`
- `order.created`, `shipment.dispatched`, `shipment.delivered`, `reorder.created`

Platform/ops:
- `agent.run.started|completed|failed`, `tool.call.completed`,
  `enrichment.requested|completed|failed`, `contribution.submitted|accepted|rejected`

The last group overlaps `agent_runs`/`api_usage` ledgers — those stay as
operational telemetry; business events get the canonical `events` table.

## 5. Mapping to existing tables

| Concept | Exists today | Gap |
|---|---|---|
| Identity/authorship | `api_tokens` (token→user, agent_id), `agents` | need `installations` table (spec: installation_id) |
| Metering | `api_usage` (endpoint/method/status/units) | keep for API calls; events get own table |
| Contributions | `intelligence_contributions` + `contribution_events` | closest existing thing to events — **decision needed**: extend it into the universal event store, or keep separate and link via entity_key |
| Agent runs | `agent_runs` (input/output/steps/tokens) | hosted-side telemetry only; local runs emit events instead |
| Demand/RFQ/quotes | deleted in Dec-5 pivot | rebuild in Phase 8 with tenant isolation from day one |

**Recommendation:** create `network_events` as the canonical event table
(append-only, partitioned by month later if volume demands), and treat
`intelligence_contributions` as the *review queue projection* for events whose
visibility is `public`/`attributed`. One write path (`POST /api/v1/events`),
two read projections (review queue, aggregated intelligence).

## 6. Ingestion endpoint contract (Phase 3)

`POST /api/v1/events` — Bearer `rmt_` token, scope `events:write` (new scope to
add to `API_SCOPES`):
- Accepts single event or batch (≤100).
- Server re-validates envelope, stamps `tenant_id`/`installation_id` from token
  (never trusts client-supplied tenant), enforces visibility policy per scope.
- Returns per-event `{event_id, status: accepted|duplicate|rejected, reason}`.
- Idempotent on `(installation_id, idempotency_key)` unique index.
- Rate-limited per token; metered in `api_usage` with `units = event count`.

Local runtime buffers events in SQLite when offline and syncs with backoff;
`idempotency_key` makes replay safe.

## 7. What NOT to do

- Do not stream every local tool call to central — only declared
  `events_emitted` types cross the boundary.
- Do not let agents self-declare `public` visibility for contact/personal data —
  contact events cap at `shared` unless the contact's own consent exists
  (`consent_reference` required).
- Do not store model chain-of-thought or prompts containing user secrets in
  events; payload schemas are allowlisted per event type.
