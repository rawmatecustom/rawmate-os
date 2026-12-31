# PHASE8_COMMERCIAL.md — Commercial workflows: requirement → RFQ → quotation → negotiation → award

**Status: design + pure-domain implementation.** `commercial.rs` implements
the commercial domain logic (41 tests: quotes, negotiation, awards, visibility,
simulator); tenant tables, HTTP routes, email delivery, and production approvals
are not implemented. This document remains the target design and mock example.
It adds no schema, CLI command, event, or runtime behavior, and it does not
claim production readiness. Any future implementation must reconcile this doc
with the code it changes, not the reverse. The example is prompt-level: the
runtime has no commercial store and no commercial tools.

Design sources of truth: [`docs/EVENT_SPECIFICATION.md`](EVENT_SPECIFICATION.md)
for envelopes and visibility, [`docs/DATA_MODEL.md`](DATA_MODEL.md) §2.5 for the
deleted RFQ/quotation demand tables, [`docs/IMPLEMENTATION_ROADMAP.md`](IMPLEMENTATION_ROADMAP.md)
Phases 8–9, [`AGENTS.md`](../AGENTS.md) for honesty/approval rules, and
[`docs/MANIFEST_SPEC.md`](MANIFEST_SPEC.md) for manifests.

---

## 1. Purpose and scope

Phase 8 gives a buyer-side user a coherent, auditable way to run the pre-award
commercial path: turn a need into a requirement, release an RFQ, collect and
compare supplier quotations, run a bounded negotiation, record price
observations, decide an award, and hand the commercial terms to order and
fulfilment (Phase 9). It covers the buyer-side workflow and the supplier-side
counterparty view; it does not build a supplier portal or a live network.

In scope:

- Requirement draft, revision, completeness, release, withdrawal, expiry.
- RFQ draft, release, response window, close, evaluation, award reference.
- Supplier quotation submission/review/accept/reject/expiry/supersession
  (manual intake or a supplier-side record; no portal).
- Negotiation session with rounds, buyer mandate, approvals, and concluded
  agreed/failed outcomes.
- Price observations derived from quotations, rounds, manual input, or market
  data; read-only and never allowed to overwrite a quotation.
- Award/selection with criteria, approval, a commercial terms package, and a
  purchase-order handoff reference.
- Approvals, audit, visibility scoping, and redaction policy.

Out of scope for this phase: order execution, shipping, inspection, payment,
and reconciliation (Phase 9); tax or legal advice; a supplier portal; live
market-data feeds; automated binding negotiation; cross-tenant aggregation;
and any change to the existing runtime or existing crates/manifests/tests.

**Phase 8 / Phase 9 boundary.** Phase 8 owns the award and the commercial
terms package. Phase 9 owns purchase-order creation and execution. If a
`purchase_orders` table is built in Phase 8 because the roadmap names it, it
is a minimal handoff record (award id, agreed terms, requested delivery,
amount/currency, status `handoff_pending`) and must not become a second order
system. Phase 9 owns the PO lifecycle; the handoff is an insert/handoff
event, not a parallel state machine. This avoids two sources of truth for
price, quantity, and delivery.

---

## 2. Principles

1. **Observed, not invented.** Every price, quantity, date, certification,
   contact, and status must come from a user, a supplier record, a quotation,
   a negotiation round, or an imported document. Model-generated summaries are
   labeled `inferred` and are never stored as confirmed facts or shown as
   public.
2. **Draft is not committed.** An agent output is a draft until a human
   reviews, edits, and approves it. A draft is not a record and is never
   visible to a counterparty.
3. **Explicit states, explicit transitions.** Every entity has named states,
   allowed triggers, actors, guards, and emitted events. An illegal transition
   fails with the current state and the reason; it does not silently skip.
4. **Approvals before side effects.** Release, external message, quotation
   acceptance, award, and PO handoff require a human decision bound to the
   entity, revision, and amount. The requester cannot approve their own
   request; a supplier-side agent cannot approve buyer commitments. Pending
   approvals do not authorize side effects.
5. **Private by default.** Requirements, RFQs, quotations, negotiations,
   price observations, and awards are tenant-private. `shared` requires an
   explicit counterparty scope and, where the event spec requires it, a
   consent reference. `public` requires review and provenance; inferred data
   is never public.
6. **Money and quantity invariants.** Non-negative quantities; money in minor
   units with an explicit currency; totals derived from lines plus
   freight/tax/discount, never from floating point; quote validity dates and
   incoterms explicit; FX explicit when mixed; no silent unit conversion.
7. **Offline-first.** Local storage is the source of truth; `NullSync` is the
   default; no feature may require a live provider or network to record a
   transition. A mock or local tool must work with zero keys.
8. **Idempotent and replay-safe.** Retries and redelivered events must not
   duplicate transitions, approvals, or handoffs. Idempotency keys are stable
   per logical operation, not per HTTP attempt.
9. **Small samples are reported honestly.** Missing data is `unknown`, not
   zero; price observations below a minimum sample size are flagged or
   withheld rather than presented as a market price.
10. **Redaction before persistence and before sharing.** Secrets are never
    serialized; commercial internal data is projected away before it reaches
    a counterparty. Redaction is not authorization: visibility, projection,
    and approval are separate controls.

---

## 3. Actors and roles

| Actor | Responsibilities | Constraints |
|---|---|---|
| Buyer / requester | Raise needs, requirements, and RFQs; review drafts; receive quotes; request clarification | Cannot approve their own spend or award above their limit; cannot see other bidders' data |
| Procurement manager | Own requirement/RFQ strategy, supplier shortlist, negotiations, award recommendation | Approves within delegated limit; not self-approval; owns mandate and walk-away |
| Finance | Commercial terms, budget/ceiling checks, payment-adjacent handoff review | Sees commercial terms as needed; approves within limit; cannot approve supplier-side spend on the buyer's behalf |
| Approver (role) | Resolve approval requests within authority | Must differ from requester; decisions bound to revision and amount; cannot amend the entity after deciding |
| Supplier-side user/agent | Draft quotations, respond to RFQs, run authorized negotiation rounds within the supplier's own mandate | Cannot approve buyer commitments or change buyer-side status unilaterally; buyer-side rules still apply to commitments |
| Operations / planner | Receive handoff, plan delivery, flag constraints | Cannot override commercial terms, price, or approval facts |
| Admin | Configure thresholds, roles, retention, redaction policy | Cannot silently bypass audit; changes are logged and reviewed |
| Supplier (external) | Quote, respond, agree within their authority | Cannot approve buyer-side spend or unilaterally change award status |

Supplier-side agents act on behalf of a supplier but remain bound by the same
approval rules for commitments. An agent never self-approves, and a supplier
agent cannot approve a buyer-side award or spend.

---

## 4. Proposed domain model

This is a conceptual model for a future implementation. No tables or fields
here exist today; storage engine (local SQLite vs external ERP/accounting)
is an open decision (§13). Names are stable for design discussion only.

### 4.1 Requirement

- `id`, tenant, buyer org, title, need statement, business context, owner,
  source (`user`/`agent`/import), revision, status, created/updated
  timestamps, cancellation/expiry reason, approval ids.
- Structured scope: commodity/category, specifications, quantity + UOM,
  delivery window, incoterm, payment terms, qualification requirements
  (certifications, country/state preference, capacity/quality needs), and a
  split of **must-haves** vs **nice-to-haves**. Free text is allowed but
  structured fields are preferred for comparison and RFQ publishing.
- Commercial constraint: `budget_minor`, `currency`, `budget_basis`
  (`target`/`ceiling`/`unknown`), and a `budget_share_policy`
  (`private`/`share_band`/`not_shared`). Budget is a buyer constraint, not a
  bid. Publishing any budget band is a policy decision and must be recorded
  with who approved it; when not shared, suppliers see scope and terms only.
- `inferred` flags for model-generated scope or gaps; a draft requirement
  authored by an agent is `inferred: true`, `status: draft`, private.
- Amendments create a new revision; prior revisions are retained and
  superseded. Approvals bind a revision.

### 4.2 RFQ

- `id`, `requirement_id` + `requirement_revision`, title, scope/line items,
  response deadline, channel (`email`/`portal`/`manual`/`import`),
  publication scope (buyer org, authorized supplier list or market), status,
  revision, published_at, closed_at, awarded quotation id, cancellation/
  expiry reason, approval ids.
- Release is a consequential action: it exposes the requirement/RFQ scope
  (and any explicitly published commercial envelope) to suppliers. The
  visibility projection is built at release, not at read time.
- An RFQ is bound to one requirement revision. Re-issuing after withdrawal
  creates a new RFQ/revision; the old one remains terminal and is referenced
  as `supersedes`/`superseded_by`.
- Status: `draft → published → closed → evaluated → awarded`, with
  `cancelled`, `expired`, and `withdrawn` terminals. `published` means
  responses may arrive; `closed` means the response window ended (by time or
  decision); `evaluated` means the buyer has reviewed responses; `awarded`
  references the selected quotation/award.

### 4.3 Quotation

- `id`, `rfq_id`, `supplier_id`, `revision`, status, lines (item/description,
  quantity, UOM, unit price, currency, tax/freight/discount treatment),
  totals in minor units, incoterm, payment terms, lead time, MOQ,
  validity window, submitted_at, source (supplier record/manual/
  supplier-side agent), provenance (`observed` vs `inferred`), evidence refs,
  supersedes/superseded_by.
- A revision is a new quotation record; an accepted or expired quotation is
  not edited. Supersession links the prior revision. A supplier-side agent
  may draft a quotation, but submission and acceptance are human/role-gated
  actions and do not approve buyer commitments.
- Totals include freight, tax, and discounts explicitly; currency and
  minor units are stored, not inferred from formatting. Quote validity is
  checked before acceptance; an expired quote cannot be accepted without a
  documented re-quote.
- Status: `draft → submitted → received → under_review → accepted | rejected |
  expired | superseded | withdrawn`. `accepted` is the buyer selecting this
  quotation; it still requires the award approval for the commercial package.

### 4.4 NegotiationSession and rounds

- `id`, `rfq_id`/`requirement_id`, `supplier_id`, status, mandate
  (buyer authority: price ceiling/floor by line, allowed concessions,
  walk-away, incoterm/payment/lead-time limits), agenda, constraints,
  created/updated, conclusion outcome, approval ids.
- `rounds[]`: `round_no`, `proposed_by`, `proposal` (changes to price,
  incoterm, payment terms, lead time, scope/volume), `rationale`,
  `evidence_refs`, `status` (`proposed`/`approved`/`rejected`/`expired`),
  `created_at`. One proposal per round; a sent proposal is immutable, and a
  change starts a new round.
- Rules: the agent drafts proposals and computes deltas; the buyer approves
  before any counterparty message. A proposal outside the mandate requires
  escalation, not silent adjustment. Supplier responses are recorded as
  observations/quotation updates; the session does not auto-accept. If a
  proposal meets or beats the walk-away, the session may conclude agreed
  only with approval; otherwise it concludes failed and escalates. No
  autonomous binding negotiation with live counterparties in this phase.
- Status: `draft → open → rounds_in_progress → round_proposed → round_agreed
  → rounds_in_progress | concluded_agreed`, with `round_rejected →
  rounds_in_progress | concluded_failed`, and `expired`/`abandoned`
  terminals. `concluded_agreed` is a commercial agreement subject to award
  approval, not an order.

### 4.5 PriceObservation

- `id`, `source` (`quotation`/`negotiation_round`/`market`/`manual`/
  `directory`), optional `supplier_id`, scope (commodity, region, quantity
  band, incoterm, specification), `amount_minor`, `currency`, `basis`
  (`list`/`negotiated`/`indicative`/`observed`), observed_at, valid_until,
  sample size/coverage, confidence, `inferred`, evidence refs, created_by.
- Read-only and derived: an observation never overwrites or edits a
  quotation or a negotiation round. It informs evaluation and market bands.
  Market bands may be anonymized/suppressed; small samples are flagged and
  not ranked as if complete. A new observation supersedes for analysis, not
  for history.

### 4.6 Award, selection, and commercial terms package

- `id`, `rfq_id`, `requirement_id`, `selected_supplier_id`,
  `selected_quotation_id`, criteria (name, weight, observed score, `inferred`
  flag), rationale, amount/currency, terms summary (incoterm, payment,
  delivery window, validity), status (`pending_approval`/`approved`/
  `rejected`), `approval_id`, valid_until, handoff reference (PO draft id,
  Phase 9), created/decided timestamps, evidence refs.
- An award is a decision, not an order. It names the selected supplier and
  the terms package that Phase 9 would carry. A rejected award leads to a
  new award or a re-RFQ; a revoked/replaced approval cannot be reused.
- Evaluation may combine observed quotes with labeled model inference; any
  inferred component is shown separately and never presented as a supplier
  fact. Criteria weights and thresholds are policy, owned by the buyer.

### 4.7 Approval

- `id`, `action`, `entity_type`/`entity_id`/`revision`, `amount_minor`/
  `currency` when applicable, requester, approver, decision
  (`pending`/`approved`/`denied`/`expired`), rationale, evidence refs,
  created/decided/expiry timestamps, scope (exact entity + revision +
  amount/currency).
- Immutable once decided. A new request is created for changed facts.
  Pending approvals never authorize side effects. Approvals are not a
  substitute for state validation or visibility scoping.

---

## 5. State machines

Each transition is an authorized command; emitting the corresponding event
happens after the transition commits (or via an outbox). Illegal transitions
are rejected with current state and reason.

### 5.1 Requirement

| From | To | Trigger / actor | Guard / approval | Event |
|---|---|---|---|---|
| draft | specified | requester/agent completes scope | completeness check; draft stays private | `requirement.specified` |
| specified | released | procurement manager | `release_requirement` approval; budget-share policy check | `requirement.released` |
| released | awarded | buyer/approver | approved award linked; amount/revision match | `requirement.awarded` |
| released | withdrawn | requester/manager | reason recorded | `requirement.withdrawn` |
| released | expired | system/reviewer | no RFQ by policy date | `requirement.expired` |
| specified | withdrawn | requester/manager | reason recorded | `requirement.withdrawn` |

Terminal: `awarded`, `withdrawn`, `expired`. A terminal requirement does not
silently mutate; a new need is a new requirement.

### 5.2 RFQ

| From | To | Trigger / actor | Guard / approval | Event |
|---|---|---|---|---|
| draft | published | procurement manager | `publish_rfq` approval; visibility projection built; deadline set | `rfq.published` |
| published | closed | buyer/system | response deadline or manual close | `rfq.closed` |
| closed | evaluated | buyer/approver | responses reviewed; evaluation recorded | `rfq.evaluated` |
| evaluated | awarded | buyer/approver | `award_supplier` approval; selected quotation valid | `rfq.awarded` |
| published/closed | cancelled/expired/withdrawn | buyer/manager | reason recorded | `rfq.cancelled`/`rfq.expired`/`rfq.withdrawn` |

Terminal: `awarded`, `cancelled`, `expired`, `withdrawn`. Closing before the
deadline is allowed but is a recorded decision, not a silent expiry.

### 5.3 Quotation

| From | To | Trigger / actor | Guard / approval | Event |
|---|---|---|---|---|
| draft | submitted | supplier-side user/agent or manual intake | supplier authorization; no buyer approval needed to receive | `quotation.submitted` |
| submitted | received | buyer/system | intake complete; supplier id and revision present | `quotation.received` |
| received | under_review | buyer | review started; validity checked | `quotation.reviewed` |
| under_review | accepted | buyer/approver | `accept_quotation`/award approval; quote valid; revision current | `quotation.accepted` |
| under_review | rejected/expired/superseded/withdrawn | buyer/system | reason or validity/revision rule | matching event |

Terminal: `accepted`, `rejected`, `expired`, `superseded`, `withdrawn`.
`accepted` is not final award; award approval still applies. Superseded
points to the newer revision; expired cannot be accepted without a re-quote.

### 5.4 Negotiation session

| From | To | Trigger / actor | Guard / approval | Event |
|---|---|---|---|---|
| draft | open | buyer/approver | agenda and mandate recorded | `negotiation.session_opened` |
| open | rounds_in_progress | buyer/agent | first proposal drafted | `negotiation.round_proposed` |
| rounds_in_progress | round_proposed | buyer/agent | one proposal; mandate check | `negotiation.round_proposed` |
| round_proposed | round_agreed | buyer/approver | approval; within mandate; counterparty response recorded | `negotiation.round_agreed` |
| round_proposed | round_rejected | buyer/approver | denial/escalation; reason | `negotiation.round_rejected` |
| round_agreed | rounds_in_progress | buyer/agent | next round required | `negotiation.round_proposed` |
| round_rejected | concluded_failed | buyer/approver | no viable path / walk-away | `negotiation.concluded_failed` |
| open/rounds_in_progress | expired/abandoned | buyer/system | reason | matching event |

Terminal: `concluded_agreed`, `concluded_failed`, `expired`, `abandoned`.
`round_proposed` is a draft gate: nothing is sent to the supplier until the
proposal is approved. A supplier reply is an observation, not an automatic
session transition. A new session is created for new facts; old sessions
remain terminal and auditable.

### 5.5 PriceObservation

No lifecycle. Observations are append-only records; analysis may select or
supersede the current view, but history is retained. Missing coverage is
`unknown`, not zero. Inferred observations are never used as sole basis for
an award without a labeled human review.

---

## 6. Approvals

Illustrative defaults (tenant policy wins; these are not production policy):

| Action | Illustrative policy | Approver | Notes |
|---|---|---|---|
| `release_requirement` | Any requirement with a published budget envelope or external supplier exposure | Procurement manager | Budget-share policy checked; draft is private |
| `publish_rfq` | Any RFQ release to suppliers | Procurement manager | Projection built; supplier list authorized |
| `negotiate_outside_mandate` | Any proposal beyond price/terms/lead-time authority | Procurement manager; finance if spend/terms material | Escalation, not silent adjustment |
| `contact_supplier` / external commercial message | Any message to a supplier or counterparty | Procurement manager or delegated buyer | Suppression/consent checks; never sent without approval |
| `accept_quotation` / `award_supplier` | Any award, or above a dollar threshold | Procurement manager; finance for spend above limit | Bound to RFQ/requirement revision, quotation, amount/currency |
| `create_po_handoff` | Award approved and terms package complete | Procurement/finance per Phase 9 | Handoff only; Phase 9 owns execution |

Rules:

1. Approvals are bound to entity, revision, amount/currency, and action.
   Amendments void prior approvals; a changed fact requires a new request.
2. The requester cannot approve their own request. A supplier-side agent
   cannot approve buyer commitments. Approver role must differ from
   requester where the policy requires it.
3. Pending approvals do not authorize side effects. `approved: false` from
   `request_approval` is a hard stop; do not work around it by changing
   quantities, dates, entities, or scope.
4. Non-interactive `--yes` denies approvals in the existing runtime, so
   automated runs must stop at a gate rather than assume consent.
5. Decisions are immutable once recorded; audit includes actor, scope,
   rationale, evidence, and timestamps. Expiry is explicit, not indefinite.

The manifest `approvals` array is declarative only. The runtime does not
auto-gate by name; an agent must call `request_approval` before the gated
action (see [`docs/MANIFEST_SPEC.md`](MANIFEST_SPEC.md)).

---

## 7. Agent drafting vs human approval

| Step | Agent does | Human does | System gate |
|---|---|---|---|
| Requirement | Draft scope, questions, gaps, assumptions; label `inferred` | Review/edit; supply missing facts; decide release | Draft private; release approval |
| RFQ | Draft scope/lines/deadline; build supplier list and projection | Review; authorize supplier list; publish | `publish_rfq`; projection before publish |
| Quotation intake | Normalize/summarize; flag missing terms; compare | Verify supplier/revision/validity; decide accept/reject | Validity and revision checks; acceptance approval |
| Negotiation | Draft agenda, counter-proposals, deltas, walk-away analysis | Review mandate; approve each round/message; escalate exceptions | Approval before counterparty message; no auto-send |
| Award | Build criteria/scores (labeled inferred); recommend | Choose supplier; approve terms; reject/re-RFQ | `award_supplier` bound to revision/amount |
| Handoff | Prepare terms summary/handoff record | Confirm Phase 9 handoff | `create_po_handoff`; Phase 9 owns execution |

Hard boundaries:

- The agent drafts, analyzes, and recommends. It does not commit, approve,
  accept, award, contact a supplier, or create a PO.
- Draft metadata: `author: agent`, `status: draft`, private, `inferred: true`
  for model-generated content. User edits create a new revision with the
  human as author/provenance; the draft is never silently promoted.
- Supplier-side agents draft within the supplier's own mandate but cannot
  accept buyer commitments or change buyer-side status. Buyer-side rules
  still bind commitments.
- No autonomous negotiation with live counterparties in this phase. The agent
  may simulate or prepare rounds for human review; a mock/simulation is not
  a supplier response.
- Tool contract: call `request_approval` before any gated action; treat
  `approved: false` as a hard stop. Use only manifest-allowed tools. The
  runtime has no commercial write tools today, so the example demonstrates
  vocabulary and gates, not execution.
- If facts are missing, ask up to three targeted questions instead of
  inventing values. State assumptions explicitly. Unknown is a valid state.

---

## 8. Events and envelope boundaries

Events use the existing envelope
(see [`docs/EVENT_SPECIFICATION.md`](EVENT_SPECIFICATION.md)): `event_id`,
`idempotency_key`, tenant/installation, `agent_id`/`agent_version`,
`event_type`, `entity` (type/id), timestamps, `payload`, `provenance`,
`visibility`, `sharing_policy`, `consent_reference`, and `license_scope`.
The runtime validates that inferred events cannot be public, public events
carry an appropriate license scope, contact/person entities cap at `shared`,
and payloads stay under the 64 KB limit. Commercial data is private by
default.

Namespaces: `requirement.*`, `rfq.*`, `quotation.*`, `negotiation.*`,
`price_observation.*`, `award.*`, `approval.*`.

| Event | Entity | Visibility | Notes |
|---|---|---|---|
| `requirement.drafted`/`requirement.specified` | requirement | private | Draft/progress; never public |
| `requirement.released` | requirement | private (shared only with authorized recipients if policy) | Requires release approval; exposes scope per projection |
| `requirement.withdrawn`/`requirement.expired` | requirement | private | Terminal reason |
| `rfq.drafted`/`rfq.published` | rfq | private; shared only to authorized suppliers under explicit scope | Release is consequential |
| `rfq.closed`/`rfq.evaluated` | rfq | private | Buyer activity |
| `rfq.awarded` | rfq | private | References award/quotation |
| `rfq.cancelled`/`rfq.expired`/`rfq.withdrawn` | rfq | private | Terminal reason |
| `quotation.drafted`/`quotation.submitted`/`quotation.received` | quotation | private | Supplier-side draft is private until submitted |
| `quotation.reviewed` | quotation | private | Buyer review; may include comparison only internally |
| `quotation.accepted`/`quotation.rejected` | quotation | private | Acceptance requires approval; rejected reason |
| `quotation.expired`/`quotation.superseded`/`quotation.withdrawn` | quotation | private | Validity/revision rule; supersession link |
| `negotiation.session_opened` | negotiation_session | private | Mandate/agenda internal |
| `negotiation.round_proposed`/`negotiation.round_rejected` | negotiation_session | private | Draft gate; no send before approval |
| `negotiation.round_agreed`/`negotiation.concluded_agreed` | negotiation_session | private | Subject to award approval |
| `negotiation.concluded_failed`/`negotiation.expired`/`negotiation.abandoned` | negotiation_session | private | Reason/escalation |
| `price_observation.recorded` | price_observation | private | Source/basis/sample/inferred; never overwrites quote |
| `award.pending_approval`/`award.approved`/`award.rejected` | award | private | Bound to revision/amount; approval id |
| `award.handoff_requested` | award | private | Phase 9 handoff reference only |
| `approval.requested`/`approval.approved`/`approval.denied` | approval | private | Actor/scope/rationale; no secrets |

Payload conventions: include entity type/id/revision, from/to state, actor/
role, approval id when gated, amount/currency in minor units, quantity/UOM,
validity dates, reason/blocker code, and evidence refs. Never include secrets,
other bidders' quotes, internal budget/margin/cost in a shared view, or
model guesses stated as facts. `inferred` is true only for model hypotheses;
inferred events are never public.

**Command vs fact.** State transitions are authorized commands against the
store; events are facts emitted after commit (or via an outbox). An event is
not a command and does not authorize anything. Idempotency keys are stable
per logical transition/operation, so retries do not duplicate state changes.
At-least-once delivery may redeliver; consumers dedupe on `event_id`/
idempotency key. Payload size is capped; large documents are referenced by
artifact id, not embedded.

**Boundary summary:**

- Internal/tenant boundary: all commercial records and full negotiation
  detail live private in the tenant.
- Counterparty boundary: a shared projection built for one authorized
  supplier/relationship, with an explicit field allowlist, sharing policy,
  and consent reference where required. No cross-supplier or cross-bidder
  data.
- Public/network boundary: only review-gated, attributed, non-inferred
  aggregate or published information; commercial awards and negotiated
  prices are not public by default.

---

## 9. Redaction and visibility

Redaction has three boundaries; all three must hold before data leaves the
tenant or is displayed.

1. **Emission/persistence.** Apply the existing secret scrubber
   (`rawmate_config::redact_secrets`) to event payload and provenance before
   persistence, as the CLI/memory paths already do; extend its use, never
   bypass it. It masks `rmt_`/token-shaped values and replaces secret-named
   env values. Credentials live only in env vars named by `key_env`/
   `token_env`; never in manifests, prompts, logs, or event payloads. Note:
   this scrubber is a secret-shaped filter, not a general PII or
   commercial-data classifier — Phase 8 needs explicit field-level policy
   on top of it.
2. **Sharing projection.** Build an explicit allowlist projection for the
   counterparty. Include only scope, quantities/UOM, specifications, commercial
   terms, validity, and deadlines they need. Omit buyer budget/margin/cost,
   internal notes, other bidders' quotes, and personal contact data unless
   the scenario authorizes sharing and consent is recorded. Unlisted fields
   are omitted; do not rely on regex filtering or a mutable copy. Validate
   the projection before send.
3. **Display/audit/logs.** Redact before logging, storing, or exporting.
   Audit records retain ids, hashes, actor, scope, and decision facts, not
   secrets. Retention and export policies apply to both records and events.

| Data class | Storage | Counterparty/shared view | Handling |
|---|---|---|---|
| Credentials/API keys/tokens | Never in events/logs/manifests | Never | Env vars via `key_env` only; scrub before persistence |
| Payment/bank data | Separate system (Phase 9/fintech) | Never | Do not include in commercial events |
| Buyer budget/margin/cost | Private tenant | Omitted unless explicitly approved | `budget_share_policy`; projection allowlist |
| Internal negotiation notes/scoring | Private tenant | Omitted | Keep in internal record; share only agreed terms |
| Supplier contact PII | Private/consented | Only with consent/reference | Contact entities cap at `shared`; public needs consent |
| Other bidders' quotes | Private | Never | Per-supplier projection; no cross-bidder aggregation |
| Prices/quantities/terms | Private/shared per scope | Included only in the relevant projection | Minor units, currency, validity; no guessed values |
| Model summaries/inferences | Private, labeled `inferred` | Never public; only with review if ever shared | Keep separate from observed facts |

Redaction is not authorization. Visibility (private/shared/public), projection
(allowlist), approval, and authorization are separate controls; passing one
does not imply another. If a field is uncertain, omit it and ask rather than
guess.

---

## 10. Invariants and guardrails

1. State changes only through authorized commands; illegal transitions fail
   with current state and reason.
2. Quantities are non-negative; money is minor units with explicit currency;
   totals reconcile to lines plus freight/tax/discount; no floating-point
   money or silent unit/FX conversion.
3. Quotations have validity windows; expired quotes cannot be accepted
   without a documented re-quote. Revisions supersede; accepted quotes are
   not edited.
4. Approvals bind entity, revision, amount/currency, and action; amendments
   void them; pending approvals never authorize; decisions are immutable;
   no self-approval; supplier-side agents cannot approve buyer commitments.
5. Terminal states are terminal except where a documented exception creates
   a new record (new requirement, re-RFQ, new negotiation session, new
   award) with its own audit trail.
6. Commercial data are private by default; inferred data are never public;
   shared data use an explicit projection and scope; public requires review.
7. Every transition/emission is idempotent; retries and redelivery do not
   duplicate receipts, approvals, awards, or handoffs.
8. No cross-supplier leakage: a counterparty never sees another bidder's
   quote, the buyer's full budget/margin, or internal evaluation notes.
9. Offline operation works with local storage and `NullSync`; no network or
   live-provider dependency for recording a transition.
10. Price observations use observed data; missing data is `unknown`, and
    small samples are flagged/withheld rather than ranked as complete.
11. No fabrication: supplier names, prices, certifications, contacts, and
    buying intent come from records or users. Agents say `unknown` rather
    than inventing.
12. Audit records are immutable and include actor, scope, rationale, and
    evidence; secrets are never serialized; redaction is tested and fail
    closed for unknown/conflicting projections.

---

## 11. Suggested implementation sequence

Each step is a separate, reviewable increment with tests; none changes the
existing runtime until explicitly approved.

- **8a — Domain and state machines:** pure domain types/transitions for
  requirement, RFQ, quotation, negotiation session, award, and approval;
  tests for legal/illegal transitions, terminal states, revisions voiding
  approvals, money/quantity invariants, and idempotency. No CLI/UI.
- **8b — Requirement and RFQ:** create/revise/release/close/evaluate/award
  reference; draft vs commit; visibility projection at release; supplier
  list authorization; audit. Offline local storage; events to the existing
  sink.
- **8c — Quotation and price observations:** intake/revision/supersession,
  validity checks, review/accept/reject, derived price observations with
  sample/inferred handling; no writes to quotations from observations.
- **8d — Negotiation, award, and approvals:** sessions/rounds, mandate
  checks, approval gating bound to entity/revision/amount, award decision,
  handoff record, immutable audit; denial/expiry paths.
- **8e — Integration, CLI, and tests:** CLI commands/views (if approved),
  redaction/visibility tests, offline tests, denied-approval and retry tests,
  manifest validation, e2e mock flow. Outreach email integration with
  approval/suppression is a later increment, not assumed here.
- **Cross-cutting:** authorization/roles, audit, retention, sync
  compatibility, documentation updates, and a rollout/backup plan.

Acceptance for each step includes: illegal transition tests, approval
allow/deny/expiry tests, duplicate/retry tests, visibility-projection tests,
redaction tests (including the secret scrubber plus field-level policy),
offline tests, and a documented event/state check. Phase 8 is not
production-ready until those gates pass and a rollout/backup plan exists.

---

## 12. Mock example

`agents/examples/commercial-workflow/` contains a minimal, self-contained
agent manifest and prompt that illustrate the requirement → RFQ → quotation
→ negotiation → award flow and its approval gates. It is a prompt-level
mock, not an executable state machine: the runtime has no commercial store
or tools, and the mock model is deterministic and may simply echo.

Files:

- `agent.json` — manifest (`rawmate/commercial-workflow`, buyer side, `mock`
  provider, `echo`/`emit_event`/`request_approval` tools, private events
  only, declarative approval names).
- `system_prompt.md` — the scenario, draft-vs-commit rules, approval gates,
  redaction rules, reference state flow, and output format.

Run with the offline mock provider (zero keys), e.g. a `rawmate.toml`
containing:

```toml
[model]
default_provider = "mock"
default_model = "mock-1"

[providers.mock]
kind = "mock"

[runtime]
max_tool_rounds = 6
run_timeout_secs = 300
db_path = "rawmate.db"
```

```sh
rawmate run --agent agents/examples/commercial-workflow/agent.json \
  "Draft a requirement and RFQ for 500 machined brackets, then compare two quotations and prepare one negotiation round; award is out of scope for this run."
```

Verified with the real CLI (`target/debug/rawmate`) and the mock provider:
the manifest parses/validates, the run starts, and the runtime returns the
mock answer without a key. The exact output is the mock provider's echo; it
is not a business record.

Reference flow the example illustrates:

| Stage | From → To | Trigger / actor | Approval | Event |
|---|---|---|---|---|
| Requirement | draft → specified → released | requester/agent drafts; procurement manager releases | `release_requirement` | `requirement.specified`, `requirement.released` |
| RFQ | draft → published → closed | procurement manager publishes; buyer closes | `publish_rfq` | `rfq.published`, `rfq.closed` |
| Quotation | submitted → received → under_review → accepted | supplier/agent submits; buyer reviews/accepts | `accept_quotation` (and award approval) | `quotation.received`, `quotation.accepted` |
| Negotiation | open → round_proposed → round_agreed | agent drafts; buyer approves the round | `negotiate_outside_mandate` if applicable | `negotiation.round_proposed`, `negotiation.round_agreed` |
| Award | pending_approval → approved | buyer/approver selects and approves | `award_supplier` | `award.pending_approval`, `award.approved` |
| Handoff | award → handoff requested (Phase 9) | procurement/finance | `create_po_handoff` | `award.handoff_requested` |

What it demonstrates: the vocabulary of states/triggers/approvals, draft vs
commit, the need to ask for missing facts, private event emission, redaction
of internal data from a counterparty view, and a table-style output showing
`from → to`, trigger, approval, and event. What it does not demonstrate:
persistence, authorization enforcement, state-machine rejection, approval
expiry, negotiation arithmetic, supplier/market data, or a real award. Do
not treat its output as a business record.

---

## 13. Open questions

1. System of record: local SQLite, external ERP/accounting, or hybrid? Which
   entity is authoritative for price, quantity, validity, and delivery?
2. Budget publication policy: publish a band, a ceiling, or no budget at
   all? Who owns the policy, and how is supplier exposure logged?
3. Mandate/delegation model: how are buyer authority limits represented,
   inherited, and audited across roles and tenants? What is the
   self-approval rule for delegated managers?
4. Counterparty channels and suppression: which channels are allowed, how
   are opt-outs/consents stored, and how does the future outreach integration
   enforce them? Is email the only channel or is a portal required later?
5. Negotiation automation boundary: what may an agent draft/simulate vs
   propose to a counterparty? Who may approve outside-mandate moves, and how
   are walk-aways and concessions recorded?
6. Price observation provenance: how are market/manual observations
   attributed, deduplicated, and aggregated? What minimum sample and
   confidence rules apply, and can any cross-tenant aggregation be allowed
   without a privacy review?
7. PO handoff reconciliation: how does the Phase 8 handoff record map to the
   Phase 9 PO without a second source of truth? Who resolves amount/date/
   quantity mismatches?
8. Retention/export/audit: how long are requirements, quotes, negotiation
   rounds, and approvals retained; what can a tenant export; how are legal/
   tax holds handled? Currency/FX policy when suppliers quote in other
   currencies.
9. Multi-party RFQ visibility: how are bidder lists, quote comparisons, and
   evaluation notes scoped so no supplier sees another's data? What happens
   when a supplier is added/removed after publication?
10. Approval integration: how do Phase 8 approvals interact with the
    workflow engine and CLI `--yes`? What non-interactive approval authority,
    if any, is permissible, and how is expiry enforced in offline runs?

---

## 14. Relationships

- [`docs/EVENT_SPECIFICATION.md`](EVENT_SPECIFICATION.md) — envelope, visibility,
  inferred/public, contact caps, and 64 KB payload limit used by every event.
- [`docs/DATA_MODEL.md`](DATA_MODEL.md) — canonical entity direction; §2.5
  records that RFQs/quotations were deleted and are rebuilt in Phase 8 as
  new tenant-scoped tables with `inferred` flags.
- [`docs/IMPLEMENTATION_ROADMAP.md`](IMPLEMENTATION_ROADMAP.md) — Phase 8
  commercial tables and the Phase 9 split; Phase 9 owns POs/execution.
- [`ROADMAP.md`](../ROADMAP.md) — phase status board (Phase 8 design + mock example, not implemented).
- [`AGENTS.md`](../AGENTS.md) — manifest, approvals, honesty, offline, and
  event-integrity rules the example follows.
- [`docs/MANIFEST_SPEC.md`](MANIFEST_SPEC.md) — manifest fields and the
  declarative-only nature of `approvals`.
- [`docs/PHASE9_ORDERS.md`](PHASE9_ORDERS.md) — order/fulfilment lifecycle
  and the Phase 8/9 boundary; this doc deliberately does not redefine PO
  state machines.
