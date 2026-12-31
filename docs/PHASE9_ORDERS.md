# PHASE9_ORDERS.md — Order & fulfilment design

**Status: design + pure-domain implementation.** `orders.rs` implements the
order/fulfilment domain logic (16 tests: POs, samples, production, shipments,
returns, supplier metrics, simulator, reconciliation); production app, carrier
integration, and logistics services are not implemented. This document remains
the target design and mock example. It adds no schema, CLI command, event, or
runtime behavior, and it does not claim production readiness. Any future
implementation must reconcile this doc with the code it changes, not the reverse.

---

## 1. Purpose and scope

Phase 9 gives a buyer-side user a coherent way to manage the commercial and
physical path from a need to a paid, accepted delivery:

1. **Samples** — request, quote, approve, ship, receive, inspect, and close
   samples (including replacements).
2. **Purchase orders (POs)** — create, submit, acknowledge, amend, fulfil,
   receive, and close POs against suppliers.
3. **Production and shipment tracking** — represent work orders, QC holds,
   partial shipments, dispatch, transit, delivery, and receipt without
   pretending a carrier or ERP is integrated.
4. **Supplier performance** — measure delivery, quality, lead-time, price, and
   responsiveness from observed records, with small-sample honesty.
5. **Approvals** — gate spend, commitments, releases, and write-offs with an
   auditable decision tied to the exact entity and revision.
6. **Reconciliation** — three-way match PO/receipt/invoice, manage variances,
   and block unjustified payment or closure.

Out of scope for this phase: carrier/tracking integrations, accounting/ERP as
the system of record, tax or legal advice, a supplier portal, real-time GPS,
automated negotiation, and any change to the existing runtime. Logistics is
integrated only when a real carrier need exists (the roadmap notes existing
env hooks); until then tracking is a recorded status with a user-provided or
imported reference, not a live feed.

Design sources of truth: [`docs/EVENT_SPECIFICATION.md`](EVENT_SPECIFICATION.md)
for envelopes, [`docs/DATA_MODEL.md`](DATA_MODEL.md) for canonical entities,
and [`ROADMAP.md`](../ROADMAP.md) for phase boundaries.

---

## 2. Principles

- **Observed, not invented.** Every quantity, price, date, defect, and status
  must come from a user, a supplier record, a receipt, a QC result, or an
  imported document. Model-generated summaries are labeled `inferred` and are
  never stored as confirmed facts or shown as public.
- **Explicit states, explicit transitions.** Every entity has named states,
  allowed triggers, actors, guards, and emitted events. An illegal transition
  fails with the current state and the reason; it does not silently skip.
- **Terminal states are terminal** except where a documented exception creates
  a new record (replacement, dispute, credit) with its own audit trail.
- **Money and quantity invariants.** Non-negative quantities; shipped never
  exceeds ordered per line without an approved over-ship; receipts never
  exceed shipments without a documented receipt exception; invoices match
  receipts or an agreed in-transit/accrual term; rounding and FX are explicit.
- **Approvals before side effects.** Spend, commitments, production release,
  and write-offs require a human decision bound to the entity, revision, and
  amount. The requester cannot approve their own request; suppliers cannot
  approve buyer-side spend.
- **Private by default.** Negotiated prices, orders, messages, and supplier
  performance are tenant-private. `shared`/`public` require an explicit policy
  and, for inferred data, human review (see the event spec).
- **Offline-first.** Local storage is the source of truth; network sync is
  optional and must work with `NullSync`. No feature may require a live
  provider or network to record a state transition.
- **Idempotent and replay-safe.** Retries and redelivered events must not
  duplicate receipts, invoices, or transitions. Idempotency keys are stable
  per logical operation, not per HTTP attempt.
- **Small samples are reported honestly.** Missing data is `unknown`, not zero;
  metrics below a minimum sample size are withheld or flagged rather than
  rank-ordering suppliers on noise.

---

## 3. Actors and roles

| Actor | Responsibilities | Constraints |
|---|---|---|
| Buyer / requester | Raise needs, samples, POs; receive and inspect | Cannot approve own spend above their limit |
| Procurement manager | Own PO strategy, amendments, supplier selection | Approves within delegated limit; not self-approval |
| Finance | Invoices, payments, credits, write-offs | Approves payment/write-off within limit; sees commercial terms only as needed |
| Operations / planner | Release work orders, schedule, dispatch, track shipments | Cannot override QC or receipt facts |
| QA / inspector | Sample and production inspection results | Records results; cannot be the sole approver of a supplier-side quality waiver without QA lead |
| Approver (role) | Resolve approval requests within authority | Must differ from requester; decisions bound to revision |
| Supplier (external) | Acknowledge, quote, produce, ship, invoice | Cannot approve buyer-side spend or change PO status unilaterally |
| Admin | Configure thresholds, roles, retention | Cannot silently bypass audit; changes are logged |

Supplier-side agents act on behalf of a supplier but remain bound by the same
approval rules for commitments; an agent never self-approves.

---

## 4. Proposed domain model

This is a conceptual model for a future implementation. No tables or fields
here exist today; the storage engine (local SQLite vs an external ERP) is an
open decision (§12). Names are stable for design discussion only.

### 4.1 PurchaseOrder

- `id`, `number` (human-readable, e.g. `PO-2026-000123`), tenant, buyer org,
  supplier id, `status`, `revision` (integer), currency, incoterm, payment
  terms, requested/confirmed delivery window, created/submitted/closed
  timestamps, cancellation reason, approval ids.
- `lines[]`: line number, item id/description, quantity, UOM, unit price,
  tax rate, ordered/received/shipped/backordered quantities, agreed price
  basis (list/negotiated/contract), line status.
- Totals are derived from lines plus freight/tax/discounts, stored in minor
  units with the currency; never recomputed from floating point.
- Amendments create a new revision; the prior revision is retained and
  superseded. Approvals are bound to a revision.

### 4.2 Sample

- `id`, optional `po_id` (samples may be standalone), purpose
  (qualification/approval/field trial), specification, quantity/UOM, requested
  date, quoted fee/currency, approved fee, status, shipment reference,
  inspection result, replacement link (original sample id), timestamps.
- A replacement is a new sample linked to the failed original; the original
  is not mutated. Sample fee is spend and requires approval per §6.

### 4.3 ProductionWorkOrder

- `id`, `po_id`, line ids, planned quantity, completed quantity, scrap/rework
  quantities, status, QC status, planned/actual start and end, routing/ops
  notes, released-by/approved-by, blocker codes.
- A work order may cover one or more PO lines; partial completion is a
  quantity, not a separate status. Completion cannot exceed planned plus
  approved scrap/overrun.

### 4.4 Shipment

- `id`, `po_id`/line ids, carrier/mode, tracking reference, origin/destination,
  incoterm, shipped quantity and packages, status, dispatch/delivery
  timestamps, proof-of-delivery reference, incident codes (lost/damaged/
  returned), replacement/credit links.
- Multiple shipments per PO/line are allowed; receipts aggregate them.
- A shipment record is not proof of receipt; buyer confirmation is separate.

### 4.5 Inspection / QC

- `id`, subject type (sample/work order/receipt), subject id, result
  (pass/fail/conditional), defect codes/quantities, inspector, timestamp,
  evidence references, follow-up (rework/replacement/scrap).
- Results are observations. A model-assisted summary may be `inferred`, but
  the recorded pass/fail requires a human or validated instrument source.

### 4.6 Invoice and Reconciliation

- `Invoice`: id, supplier id, supplier invoice number, PO id(s), currency,
  amount, tax/freight/lines, received date, status, reconciliation id,
  duplicate check keys.
- `ReconciliationItem`: id, invoice id, PO/line, expected qty/amount, received
  ref, variance amount/quantity/code, status, resolution, approval id,
  evidence refs, age/period.
- Variance codes: quantity short/over, price, freight, tax, duplicate, timing,
  credit note, FX. Resolution codes: accept within tolerance, reject/request
  credit, dispute, write off, escalate.

### 4.7 SupplierPerformance

- Supplier id, period (e.g. rolling 12 months), metric values, sample sizes
  (`n`), data coverage/unknowns, band, flags (critical defect, force majeure,
  data gap), computed-at, methodology/version, data refs.
- Performance is a derived, read-only view; it never directly mutates a PO,
  shipment, or invoice.

### 4.8 Approval

- `id`, action, entity type/id, revision, amount/currency (when applicable),
  requester, approver, decision (pending/approved/denied/expired), rationale,
  evidence refs, created/decided/expiry timestamps, scope (exact entity +
  revision + amount).
- Approvals are immutable once decided; a new request is created for changed
  facts. Pending approvals do not authorize side effects.

---

## 5. State machines

Rules for all machines below:

- A transition is a command with an actor and optional approval id. On success,
  commit the new state and emit the event; on failure, return the current
  state and an error class (`invalid_transition`, `approval_required`,
  `approval_denied`, `guard_failed`, `not_found`).
- Events are emitted after the state is committed (or via an outbox), so an
  event never claims a state that was not persisted.
- Transitions are idempotent: repeating the same logical transition with the
  same idempotency key is a no-op returning the current state, not a duplicate
  event.
- Terminal states (`closed`, `cancelled`, `scrapped`, `lost`, `damaged`,
  `returned`) accept only documented resolution paths that create new records.

### 5.1 Sample

```text
draft ──submit──> submitted ──quote──> quote_received ──approve──> approved
                     │                        │                      │
                     │                        └──reject──> rejected   └──ship──> shipped
                     │                                                              │
                     └──cancel──> cancelled                                    in_transit
                                                                                  │
  quote_received ──expire──> expired                                             received
                                                                                      │
  inspected_pass ──> closed   inspected_fail ──replacement_requested──> shipped
                                                                                      │
                                                              (replacement loop) ──> received
                                                                                      │
                                                                          inspected_pass ──> closed
```

| From | Trigger / actor | To | Guard / approval | Event |
|---|---|---|---|---|
| draft | submit (buyer/ops) | submitted | Spec and quantity present; sample fee approval if over threshold | `sample.requested` |
| submitted | quote (supplier) | quote_received | Quote complete (fee, lead time, terms) | `sample.quoted` |
| quote_received | approve (buyer approver) | approved | Approval bound to sample id/quote/fee | `sample.approved` |
| quote_received | reject (buyer) | rejected | Reason required | `sample.rejected` |
| quote_received | expire (buyer/system) | expired | Quote past expiry | `sample.expired` |
| approved | ship (supplier) | shipped | Approved sample; packing/docs; shipping reference | `sample.shipped` |
| shipped | transit (supplier/system) | in_transit | Tracking/reference available | `sample.in_transit` |
| shipped/in_transit | receive (buyer) | received | Quantity/condition recorded; shortage/damage flagged | `sample.received` |
| received | inspect pass (QA) | inspected_pass | Inspection result recorded | `sample.inspected` |
| received | inspect fail (QA) | inspected_fail | Defects recorded; replacement/credit decision | `sample.inspected` |
| inspected_pass | close (buyer/ops) | closed | No open replacement/credit | `sample.closed` |
| inspected_fail | request replacement (buyer; fee approval if new spend) | replacement_requested | New sample linked; original retained | `sample.replacement_requested` |
| replacement_requested | ship/receive/inspect (supplier/QA) | shipped/received/inspected_pass | Same gates as a new sample | `sample.shipped` / `sample.received` / `sample.inspected` |
| inspected_pass | close replacement | closed | Original retained; replacement closed | `sample.closed` |
| any active before ship | cancel (buyer; supplier before ack where allowed) | cancelled | Reason; any quoted/approved fee handled per policy | `sample.cancelled` |
| inspected_fail | close without replacement (buyer) | closed | Credit/write-off or acceptance rationale recorded | `sample.closed` |

`rejected`, `expired`, and `closed` are terminal for that sample; a new sample
is required for a new attempt.

### 5.2 PurchaseOrder

| From | Trigger / actor | To | Guard / approval | Event |
|---|---|---|---|---|
| draft | submit (buyer) | submitted | Lines/terms valid; PO approval if over threshold/new supplier | `po.submitted` |
| submitted | acknowledge (supplier) | acknowledged | Ack includes lead time, partial availability, terms | `po.acknowledged` |
| submitted | reject (supplier/buyer) | cancelled | Reason; any draft spend not committed | `po.cancelled` |
| submitted | cancel (buyer) | cancelled | Reason; before acknowledgement | `po.cancelled` |
| acknowledged | start fulfilment (ops/supplier) | in_fulfilment | Production released or first shipment created | `po.in_fulfilment` |
| in_fulfilment | partial receipt (buyer/ops) | partially_received | Received qty < ordered on at least one line | `po.partially_received` |
| partially_received | full receipt/acceptance (buyer) | received | All lines received/accepted; exceptions documented | `po.received` |
| in_fulfilment | hold (ops/quality/buyer) | on_hold | Blocker code; expected resolution | `po.on_hold` |
| on_hold | resume (ops/buyer) | in_fulfilment | Blocker cleared | `po.in_fulfilment` |
| on_hold | cancel (buyer; approval if committed) | cancelled | Reason; commitments/credits handled | `po.cancelled` |
| received | dispute (buyer/finance) | disputed | Variance/quality/invoice issue with evidence | `po.disputed` |
| disputed | resolve (buyer/finance/procurement) | received or closed | Resolution recorded; credits/write-offs approved | `po.received` / `po.closed` |
| received | close (buyer/finance) | closed | No open receipt, inspection, or reconciliation variance unless an approved exception exists | `po.closed` |
| any active | amend (buyer; supplier acceptance) | new revision | Changes within policy or approved; prior revision superseded | `po.amended` |

`cancelled` and `closed` are terminal. A disputed PO is not closed until the
dispute and any related invoice/reconciliation items are resolved or explicitly
carried with approval. Partial receipt does not close the PO.

### 5.3 ProductionWorkOrder

| From | Trigger / actor | To | Guard / approval | Event |
|---|---|---|---|---|
| planned | release (ops/planner; PO acknowledged + qty approval if required) | released | PO acknowledged; quantity/routing valid | `production.released` |
| released | start (ops/supplier) | in_progress | Material/routing ready; actual start recorded | `production.started` |
| in_progress | batch complete (ops/supplier) | qc_pending | Completed qty recorded; scrap separated | `production.qc_pending` |
| qc_pending | QC pass (QA) | released | QC result pass/conditional per rule | `production.qc_released` |
| qc_pending | QC fail (QA) | qc_hold | Defect codes/containment; no shipment | `production.qc_hold` |
| qc_hold | rework/re-inspect (ops/QA) | in_progress or qc_pending | Rework plan approved; re-test recorded | `production.rework` / `production.qc_pending` |
| qc_hold | reject/scrap (QA + finance if cost) | scrapped | Reason; scrap quantity; no shipment | `production.rejected` |
| released | complete (ops/supplier) | completed | All planned/approved qty completed; QC released | `production.completed` |
| in_progress/qc_pending | hold (ops/quality) | on_hold | Blocker code | `production.on_hold` |
| on_hold | resume | previous state | Blocker cleared | `production.resumed` (or specific event) |
| any active before completion | cancel (ops/buyer; approval if committed) | cancelled | Reason; committed cost/scrap handled | `production.cancelled` |

`completed`, `scrapped`, and `cancelled` are terminal. No shipment may draw
from a work order unless its quantity is `released` (QC-passed), or an
approved documented exception exists. Partial completion is tracked as
quantity; `completed` means the work order's scope is complete, not that all
quantity shipped.

### 5.4 Shipment

| From | Trigger / actor | To | Guard / approval | Event |
|---|---|---|---|---|
| created | create (ops/supplier) | created | PO/line refs; quantities; carrier/reference | `shipment.created` |
| created | pack (ops/supplier) | packed | Packing list/labels; packages | `shipment.packed` |
| packed | dispatch (ops/supplier) | dispatched | Work order QC-released for the qty; carrier handoff; docs | `shipment.dispatched` |
| dispatched | in transit (carrier/system) | in_transit | Tracking updates/proof | `shipment.in_transit` |
| in_transit | deliver (carrier) | delivered | Delivery evidence/proof; exception codes if any | `shipment.delivered` |
| delivered | confirm receipt (buyer) | confirmed | Received qty/condition; shortages/damages recorded | `shipment.confirmed` |
| confirmed | close (buyer/ops) | closed | No open variance/replacement; reconciliation status as applicable | `shipment.closed` |
| dispatched/packed | cancel before handoff (ops/buyer) | cancelled | Reason; carrier/API cancellation if available | `shipment.cancelled` |
| delivered/confirmed | incident (buyer/ops) | lost/damaged/returned | Evidence; replacement/credit links | `shipment.lost` / `shipment.damaged` / `shipment.returned` |
| any active | resolve incident (buyer/supplier/ops) | confirmed or closed | Replacement/credit/refund recorded; receipt updated | `shipment.confirmed` / `shipment.closed` |

`lost`, `damaged`, and `returned` are terminal for that shipment until a
replacement shipment or credit creates new records. Receipt quantities roll up
to PO lines; a partial shipment leaves the PO `partially_received` until the
remaining quantity is received or closed by approved exception.

### 5.5 Reconciliation

| From | Trigger / actor | To | Guard / approval | Event |
|---|---|---|---|---|
| — | invoice received (buyer/finance) | invoice_received | Supplier invoice/PO refs; duplicate check | `reconciliation.invoice_received` |
| invoice_received | match (finance/ops) | matched | PO price/qty, receipt/shipment qty, amount/tax/freight within tolerance | `reconciliation.matched` |
| invoice_received | match with variance | variance_found | Any tolerance breach, missing receipt, or duplicate | `reconciliation.variance_found` |
| invoice_received | duplicate detected | duplicate_rejected | Supplier invoice no + amount/date/PO match | `reconciliation.duplicate_rejected` |
| matched | close (finance) | closed | No open variance; payment proposal separate | `reconciliation.closed` |
| variance_found | review (finance/procurement) | resolution_pending | Evidence; proposed resolution | `reconciliation.variance_review` (see §9) |
| resolution_pending | accept variance (authorized approver) | resolved_matched | Tolerance/approval; rationale | `reconciliation.resolved` |
| resolution_pending | request credit/reject | resolved_credit | Credit note/refund reference | `reconciliation.resolved` |
| resolution_pending | dispute/escalate | disputed | Escalation owner/date | `reconciliation.disputed` |
| resolution_pending | write off (finance + procurement approval) | resolved_write_off | Approval; reason; period treatment | `reconciliation.resolved` |
| resolved_* | close (finance) | closed | No open sub-items; payment status separate | `reconciliation.closed` |
| disputed | resolve (buyer/finance/supplier) | resolved_matched/credit/write_off | Resolution and approval; then close | `reconciliation.resolved` / `reconciliation.closed` |

Matching is line-level and can be partial; the roll-up is what blocks payment
or PO closure. No invoice may be matched before the corresponding receipt
unless the PO/terms expressly allow in-transit or accrual recognition. A
variance is not resolved by silence; it needs a resolution code, owner, and
(usually) approval. Period close locks reconciliation items; corrections are
new entries with references, not mutations.

Illustrative tolerances (tenant-configurable, not universal): quantity
exact or approved over-ship; price within 0.5% or a fixed minor-unit floor;
freight/tax per PO terms; FX at a recorded rate with source/time. Tolerance
must not hide a price increase, duplicate, or critical quality issue.

---

## 6. Approvals

### 6.1 Matrix (illustrative defaults; tenant configuration wins)

| Action | Typical trigger | Approver | Notes |
|---|---|---|---|
| Sample fee/spend | Any fee > $250, or strategic/field-trial sample > $1,000 | Buyer/procurement manager | Quote required; approval bound to sample and fee |
| PO submission | > $10k, new supplier, non-standard terms, or sole source | Procurement manager; finance if > $50k | Approval before `po.submitted`; supplier acceptance after |
| PO amendment | Price increase > 5%, qty ±10%, new terms, or any post-submission change | Procurement manager | Supplier acceptance; prior approvals void; new revision |
| Production release | > $25k committed, non-routine routing, or expedite | Ops manager + buyer | Before `production.released`; QC still required |
| Shipment dispatch | Usually none per shipment under an acknowledged PO; > $50k, new lane, or expedited | Ops manager | Release-to-shipment gate; dispatch still requires QC-released qty |
| Invoice payment | > $25k, new supplier, unresolved variance, or disputed PO | Finance | Reconciliation closed/approved first; payment is a separate action |
| Write-off/credit | > $500, any suspected fraud/duplicate, or period-close impact | Finance + procurement | Resolution record; reason and evidence required |
| Supplier suspension/termination | Critical defect, repeated misses, or compliance issue | Procurement + executive | Contract/legal process; performance data as evidence |

Thresholds are examples, not policy. Currency, tax, and regulatory rules vary.

### 6.2 Rules

- **Segregation of duties:** requester ≠ approver; a supplier-side user cannot
  approve buyer-side spend. Delegation must be explicit and logged.
- **Binding scope:** an approval covers one action on one entity at one revision
  for one amount. Any change to facts (price, qty, terms, date) creates a new
  approval request; old approvals are voided, not extended.
- **No side effects on pending:** a pending approval does not authorize the
  action. The action command must carry the approval id and re-check the bound
  facts at execution.
- **Denial is final for that attempt:** the flow stops with
  `approval_denied`; no silent workaround or retry with different facts.
  Re-submission creates a new request.
- **Expiry:** approvals expire (e.g. 14 days) or when facts change. Expired
  approvals fail closed.
- **Non-interactive mode:** the existing CLI `--yes` denies all approvals. Any
  automated approval must come from an explicit policy/approval service with
  audit, not from treating `--yes` as consent.
- **Audit:** approver identity, rationale, evidence refs, timestamp, bound
  scope, and decision are recorded. Approval events are private; do not put
  secrets or unnecessary PII in payloads.

---

## 7. Supplier performance

### 7.1 Metrics (proposed)

All metrics are computed from observed records over an explicit window
(default rolling 12 months), with `n` and coverage shown.

| Metric | Formula / definition | Min sample (illustrative) | Direction |
|---|---|---|---|
| On-time delivery (OTD) | Delivered on/before the acknowledged due date ÷ delivered lines/shipments; partial lines counted by quantity or line per policy | 10 deliveries | Higher |
| Quality / defect rate | 1 − (defective qty ÷ received qty), or first-pass yield from QC; critical defects reported separately | 20 units or 5 lots | Higher (lower defects) |
| Lead-time adherence | 1 − |actual lead time − agreed lead time| ÷ agreed lead time, and/or % within the agreed window; median also reported | 5 orders | Higher |
| Quote/price accuracy | 1 − |final price − quoted price| ÷ quoted price for matched POs; negotiated vs list labeled | 5 POs | Higher |
| Responsiveness | Median first response/quote turnaround time; separate buyer-side and supplier-side where known | 5 quotes | Lower |
| Documentation compliance | Shipments/invoices with complete required docs/certs ÷ total | 10 items | Higher |

Composite score: configurable weighted average of available components, with
weights and methodology versioned. Show components and `n`; never present a
composite when key components are missing or below minimum sample. Critical
defects (safety/regulatory/fraud) override the composite and set a flag.

### 7.2 Bands and consequences

- **Preferred:** composite ≥ 90, no critical defect, minimum sample met.
- **Approved:** composite ≥ 75, no unresolved critical issue.
- **Attention:** 60–74, or one component below its threshold → corrective
  action request (CAR), targeted review, possible allocation preference.
- **Conditional:** < 60, critical defect, or repeated misses → restricted
  allocation, escalation, documented improvement plan.

Bands influence workflow (allocation, CARs, review cadence), not automatic
contract termination. Termination/legal action requires a human decision and
contractual process. Performance data are private by default; aggregation to a
network or public ranking requires the Phase 10 privacy review and explicit
policy.

### 7.3 Small samples and anomalies

- Below minimum `n`: report `insufficient_data`, not a score or rank.
- Force majeure/disruptions: show a separate flag/denominator note; do not
  silently punish or erase. Review whether the window should be adjusted by a
  documented method.
- New suppliers: limited history means "new/insufficient data" and manual
  onboarding controls, not a low score.
- Model-generated summaries are `inferred` and never the source of a band or a
  supplier-facing accusation. Human review precedes any supplier-facing
  performance notice.
- Recompute on new events; keep methodology/version and data refs for
  reproducibility.

---

## 8. Reconciliation

**Three-way match:** PO (price, quantity, terms) ↔ receipt/shipment (quantity,
condition, dates) ↔ invoice (amount, tax, freight, references). Match at line
level; allow partial receipts/invoices; roll up to the PO/invoice.

Variance handling:

1. Receive invoice; validate references and run duplicate checks
   (supplier invoice no + amount/date/PO).
2. Match to PO lines and receipts/shipments. Identify variance code and amount.
3. If within tolerance and policy, accept with rationale; otherwise open
   `variance_found` and route to finance/procurement.
4. Resolve: accept variance (approval), request credit/reject, dispute/escalate,
   or write off (approval). Record evidence, owner, and date.
5. Close the reconciliation; payment is a separate finance action gated by
   approvals and open-item checks.

Rules:

- No payment for an unmatched invoice above the configured threshold; no
  silent manual override without approval and audit.
- Credits/refunds are recorded against the original invoice/PO; period-correct
  treatment is explicit. Do not mutate a closed period.
- FX: record rate, source, and timestamp; convert consistently for tolerance
  and reporting; disclose rounding.
- Quantity reconciliation uses receipts, not dispatch, unless the PO expressly
  uses in-transit/accrual terms. Over-receipts and short-receipts are variances,
  not automatic adjustments.
- Duplicate detection considers supplier invoice number, amount, date, and PO;
  near-duplicates require review.
- Metrics: match rate, variance count/value, open-item age, dispute rate,
  resolution time, duplicate rate. Report unknowns separately.

---

## 9. Events and integration

Events use the existing envelope (see [`docs/EVENT_SPECIFICATION.md`](EVENT_SPECIFICATION.md)):
`event_type`, `entity_type`/`entity_id`, `payload`, `provenance`,
`visibility`, `idempotency_key`, timestamps. Proposed types (private by default
for commercial data):

- **Sample:** `sample.requested`, `sample.quoted`, `sample.approved`,
  `sample.rejected`, `sample.expired`, `sample.shipped`,
  `sample.in_transit`, `sample.received`, `sample.inspected`,
  `sample.replacement_requested`, `sample.closed`, `sample.cancelled`.
- **PO:** `po.submitted`, `po.acknowledged`, `po.rejected`,
  `po.in_fulfilment`, `po.partially_received`, `po.received`, `po.on_hold`,
  `po.resumed`, `po.disputed`, `po.amended`, `po.closed`, `po.cancelled`.
- **Production:** `production.released`, `production.started`,
  `production.qc_pending`, `production.qc_released`, `production.qc_hold`,
  `production.rework`, `production.rejected`, `production.completed`,
  `production.on_hold`, `production.resumed`, `production.cancelled`.
- **Shipment:** `shipment.created`, `shipment.packed`, `shipment.dispatched`,
  `shipment.in_transit`, `shipment.delivered`, `shipment.confirmed`,
  `shipment.closed`, `shipment.cancelled`, `shipment.lost`,
  `shipment.damaged`, `shipment.returned`.
- **Reconciliation:** `reconciliation.invoice_received`,
  `reconciliation.matched`, `reconciliation.variance_found`,
  `reconciliation.variance_review`, `reconciliation.resolved`,
  `reconciliation.disputed`, `reconciliation.closed`,
  `reconciliation.duplicate_rejected`.
- **Approval:** `approval.requested`, `approval.approved`, `approval.denied`,
  `approval.expired`.
- **Performance:** `supplier.performance.updated` (private; derived, with
  methodology and `n`).

Payload conventions: include `from`/`to` state, entity id/revision, actor/role,
approval id when applicable, quantity/amount/currency, reason/blocker code,
and evidence refs. Never include secrets. `inferred` is true only for model
hypotheses; inferred events are never `public`. Commands and state changes are
authorized operations; events are facts emitted after commit (or via an
outbox). Idempotency keys are stable per logical transition/operation, so
retries do not duplicate effects. Existing sync/network behavior is unchanged;
this design does not add server endpoints.

---

## 10. Invariants and guardrails

1. State changes only through authorized commands; illegal transitions are
   rejected with current state and reason.
2. Quantities are non-negative; shipped/received totals reconcile to ordered
   quantity or an approved over/under-ship exception.
3. Invoice amounts reconcile to PO/receipt lines or a documented in-transit/
   accrual term; rounding and FX are explicit.
4. Approvals are bound to entity, revision, amount, and action; amendments
   void them; pending approvals never authorize side effects.
5. Terminal states require a documented resolution/new record; no silent
   mutation.
6. Commercial data are private by default; inferred data are never public.
7. Every transition/emission is idempotent; retries and redelivery do not
   duplicate receipts, invoices, or state changes.
8. Reconciliation blocks unjustified payment/closure; open variances and
   disputed items are visible until resolved or approved for carry-forward.
9. Offline operation works with local storage and `NullSync`; no network or
   live-provider dependency for recording transitions.
10. Metrics use observed data; missing data is unknown, and small samples are
    not ranked or scored as if complete.
11. No fabrication: supplier names, prices, certifications, contacts, and
    buying intent come from records or users. Agents say "unknown" rather than
    inventing.
12. Audit records are immutable and include actor, scope, rationale, and
    evidence; secrets are never serialized.

---

## 11. Suggested implementation sequence (not started)

Each step is a separate, reviewable increment with tests; none changes the
existing runtime until explicitly approved.

- **9a — Domain and state machines:** pure domain types/transitions and tests
  for legal/illegal transitions, terminal states, idempotency, quantity/money
  invariants. No CLI/UI.
- **9b — POs and samples:** create/submit/acknowledge/amend/close, sample
  quote/approve/ship/receive/inspect, approval binding and denial. Offline
  local storage; events to the existing sink.
- **9c — Production and shipments:** work orders, QC holds, partial completion,
  dispatch/transit/delivery/receipt, incidents and replacements.
- **9d — Reconciliation:** three-way matching, variances, credits/write-offs,
  duplicate detection, payment gating (payment itself may remain a separate
  system).
- **9e — Supplier performance and reporting:** metrics, bands, small-sample
  handling, audit/report views; no automatic termination.
- **Cross-cutting:** authorization/roles, audit, retention, sync compatibility,
  documentation updates, and e2e tests for offline and denied-approval paths.

Acceptance for each step includes: illegal transition tests, approval
allow/deny/expiry tests, duplicate/retry tests, partial-quantity tests, money
rounding/FX tests, offline test, and a documented event/state check. Phase 9
is not production-ready until those gates pass and a rollout/backup plan
exists.

---

## 12. Mock example

`agents/examples/orders-fulfilment/` contains a minimal, self-contained agent
manifest and prompt that illustrate the sample → PO → production → shipment →
invoice reconciliation flow and its approval gates. It is a prompt-level
mock, not an executable state machine: the runtime has no order store, and the
mock model is deterministic and may simply echo.

Files:

- `agent.json` — manifest (`rawmate/orders-fulfilment`, buyer side, `mock`
  provider, `echo`/`emit_event`/`request_approval` tools, private events only).
- `system_prompt.md` — the scenario, rules (no fabrication, approvals before
  spend/commit, unknown over guessed), and the state-flow output format.

Run with the offline mock provider (zero keys), e.g. a `rawmate.toml` containing:

```toml
[model]
default_provider = "mock"
default_model = "mock-1"

[providers.mock]
kind = "mock"
```

```sh
rawmate run --agent agents/examples/orders-fulfilment/agent.json \
  "Walk a sample-to-invoice state flow for a machined bracket with one missing quantity and one price variance."
```

What it demonstrates: the vocabulary of states/triggers/approvals, the
requirement to ask for missing facts, private event emission, and a
table-style output showing `from → to`, trigger, approval, and event. What it
does not demonstrate: persistence, authorization enforcement, state-machine
rejection, reconciliation arithmetic, or real supplier/carrier data. Do not
treat its output as a business record.

---

## 13. Open questions

1. System of record: local SQLite, external ERP/accounting, or hybrid? Which
   entity is authoritative for quantity, price, and receipt?
2. Is the PO buyer-issued only, or must the design support supplier-issued
   purchase orders/requisitions in both directions?
3. Which samples are standalone vs linked to a future PO; what is the sample
   fee/expense policy?
4. Tolerance defaults by commodity/currency, and who owns policy changes?
5. Carrier/tracking data format and proof-of-delivery standards; what happens
   on lost/damaged/returned at line level?
6. Performance window, weights, band ownership, and the governance for
   supplier-facing notices and disputes.
7. Dispute/escalation SLAs, contract terms, and legal/tax handling; retention
   and privacy for pricing and contacts.
8. How approvals interact with existing workflow approvals and CLI `--yes`;
   what non-interactive approval authority is permissible.

---

## 14. Relationships

- [`docs/EVENT_SPECIFICATION.md`](EVENT_SPECIFICATION.md) — envelope and
  visibility rules used by every event above.
- [`docs/DATA_MODEL.md`](DATA_MODEL.md) — canonical entity direction; Phase 9
  adds transactional order/fulfilment entities rather than duplicating the
  directory.
- [`docs/IMPLEMENTATION_ROADMAP.md`](IMPLEMENTATION_ROADMAP.md) — Phase 9
  scope and the "integrate logistics only when needed" note.
- [`ROADMAP.md`](../ROADMAP.md) — phase status board (still not started).
- [`AGENTS.md`](../AGENTS.md) — agent manifest, approvals, and honesty rules
  that the example follows.
