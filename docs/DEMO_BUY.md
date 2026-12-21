# `rawmate demo buy` — deterministic, offline mock purchase

`rawmate demo buy` walks a buyer through one realistic purchase using only local
data and the existing directory, approval, and event-emission tools:

discover suppliers from the directory snapshot → shortlist → create quotes →
award a supplier behind an approval gate → create an order → deliver it →
process one return/refund.

It is **explicitly a mock**. Supplier records are real rows from the local
snapshot; the quotation, award, order, delivery, return, and refund are scripted
mock objects. No LLM, `http_get` tool, Supabase sync, network provider, or paid
API is used, and no external service is contacted.

- Command: `rawmate demo buy` (nested under `rawmate demo`)
- Mode: scripted, deterministic, offline
- Exit codes: `0` completed, `2` approval denied/aborted, `1` tool/IO/config error

## Quick start

The snapshot is `data/directory-snapshot.json.gz` (30,418 companies, generated
2026-12-15T17:45:28Z; local, gitignored build artifact). Pass it explicitly or
configure `[directory] snapshot_path` / `RAWMATE_DIRECTORY_SNAPSHOT`.

```sh
# Human timeline (exit 0 when the mock purchase completes)
cargo run -p rawmate-cli -- demo buy --snapshot data/directory-snapshot.json.gz

# Machine-readable JSON on stdout (tracing/logging stays on stderr)
cargo run -p rawmate-cli -- demo buy --snapshot data/directory-snapshot.json.gz --json

# Deny the award gate: exit 2, no order/delivery/refund
cargo run -p rawmate-cli -- demo buy --snapshot data/directory-snapshot.json.gz \
  --decision deny --json

# Use the real interactive CLI gate (prompts on stdin; y/N)
cargo run -p rawmate-cli -- demo buy --snapshot data/directory-snapshot.json.gz \
  --decision prompt
```

A prebuilt binary works the same: `target/debug/rawmate demo buy ...`.

`--decision approve|deny` scripts the single human decision so CI runs are
deterministic. `--decision prompt` uses the real `CliApprovalGate` and reads one
line from stdin (`y`/`yes` approves; anything else, EOF, or timeout denies).

## What happens, step by step

| Step | Tool / mechanism | Result |
| --- | --- | --- |
| 1. Discover | `directory_search` (`hotel soap toiletries`, limit 50) | All matching companies from the snapshot; the demo reports how many matches the tool returned |
| 2. Shortlist | In-process filter | Suppliers only (`company_type = supplier`), first 3 by the directory tool's deterministic score/name order |
| 3. Profiles | `company_profile` per shortlisted id | Full stored record used for quotes (name, country, verified, website) |
| 4. Quotes | Scripted pricing + `emit_event` (`quote.created`) | One mock quote per supplier: 4 SKUs, 36,000 units, integer cents, mock lead time |
| 5. Award | Scripted rule: lowest total among **verified** suppliers (ties by name) + `emit_event` (`award.pending_approval`, `award.approved`/`award.rejected`) | Award object, only after the gate |
| 6. Approval gate | `request_approval` tool → `ApprovalGate` | One gate: award above the illustrative $10,000 threshold; `approval.requested`, then `approval.approved` or `approval.denied` |
| 7. Order | `emit_event` (`order.created`) | Mock order with the approved quote, supplier, total, line items, approval/award ids |
| 8. Delivery | `emit_event` (`order.delivered`) | Mock delivery after the quote's lead time, carrier/tracking labeled mock |
| 9. Return/refund | `emit_event` (`return.requested`, `refund.processed`) | One mock return (500 units of the first SKU, damaged in transit) and a refund at the awarded unit price |

Every emitted event is private, marked `inferred: true`, and carries
`"mock": true` plus a `mock_reason` in its payload. Business IDs are UUIDv5
values derived from stable seeds, so repeated runs produce the same IDs.

## Output

Human timeline (real snapshot, `--decision approve`):

```text
rawmate demo buy — MOCK scripted workflow (offline; no LLM, http_get, Supabase sync, or paid APIs)
snapshot: data/directory-snapshot.json.gz — 30418 companies (version 1, generated 2026-12-15T17:45:28.499Z)
scenario: hotel-toiletries-400rooms-12mo — Guest toiletries for 400 rooms / 12 months (36000 units, mock requisition)

 1  2026-12-21T09:00:00Z  demo.started             ok       mock purchase started (fixed clock; no external calls)
 2  2026-12-21T09:00:05Z  directory.search         ok       directory_search "hotel soap toiletries" -> 50 matches; shortlisted 3 suppliers
 3  2026-12-21T09:00:10Z  supplier.profile         ok       company_profile bec21895-... -> Anil Soap Industries (IN)
 ...
 8  2026-12-21T09:00:40Z  quote.created            ok       mock quote 84f99b40-... from Old Factory Soap for $20200.00 (lead time 19 days)
 9  2026-12-21T09:01:00Z  award.pending_approval   pending  award 58f66691-... prepared for Old Factory Soap at $20200.00; buyer approval required (threshold $10000.00)
10  2026-12-21T09:01:01Z  approval.requested       pending  approval 757e3aba-... requested for award.supplier $20200.00 (gate: scripted:approve)
11  2026-12-21T09:02:00Z  approval.approved        ok       approval 757e3aba-... approved (gate: scripted:approve); award 58f66691-... proceeds
12  2026-12-21T09:02:30Z  order.created            ok       mock order 50e0d2af-... created for Old Factory Soap at $20200.00
13  2027-01-09T09:02:30Z  order.delivered          ok       mock delivery 0e6df747-... delivered ... (tracking MOCK-0E6DF747-3)
14  2027-01-11T09:02:30Z  return.requested         ok       mock return 5d7cfbd9-... / RMA MOCK-R-5D7CFBD9 requested: 500 x Hotel soap 100 mL (damaged in transit)
15  2027-01-12T09:02:30Z  refund.processed         ok       mock refund 3457afcc-... processed for $215.00 (RMA MOCK-R-5D7CFBD9, order 50e0d2af-...)
16  2027-01-12T09:07:30Z  demo.completed           ok       mock purchase complete: awarded $20200.00, refunded $215.00, net $19985.00

status: completed — award 58f66691-... approved, order 50e0d2af-... created and delivered, refund 3457afcc-... processed (exit 0)
totals: awarded $20200.00 | refunded $215.00 | net $19985.00
note: only company records come from the snapshot; quotes, award, order, delivery, return, and refund are mock data.
```

A denied run stops after `approval.denied` / `award.rejected` / `demo.aborted`,
prints `status: approval_denied`, and exits `2` with no order, delivery, or
refund in the report.

The JSON report includes: `snapshot` (path, company count, version, generated
at), `discovery` (query, matches, shortlist size, supplier records), `quotes`
(line items, totals, lead times, verified flags), `award`, `approval` (id,
action, decision, gate, amount, threshold, detail, timestamps), `order`,
`delivery`, `return` (id/RMA/order), `refund` (id, amount, items, method),
`totals` (awarded/refunded/net in cents and display strings), `timeline`,
`status`, and `exit_code`. It also declares `mode: "mock"`, `mock: true`,
`providers: "none"`, `external_calls: []`, and the registered tools
(`directory_search`, `company_profile`, `request_approval`, `emit_event`).

Determinism notes: the printed timeline uses a fixed clock
(`2026-12-21T09:00:00Z`), IDs are UUIDv5 from stable seeds, and pricing is
integer cents from a deterministic FNV-1a supplier factor. The underlying
event records' `observed_at` is wall-clock time (audit honesty), so compare the
printed/JSON report, not raw event rows, for byte-level reproducibility.
`repeat_runs_are_deterministic` asserts two full runs produce identical JSON.

## Approval gate semantics

- The gate is the same `ApprovalGate` trait used by agents/workflows; the demo
  calls it through the real `request_approval` tool, so tool validation and the
  gate contract are exercised.
- `--decision approve` / `--decision deny` script the decision (CI/determinism).
- `--decision prompt` shows the action and full detail on stderr and reads one
  line from stdin; fail-closed (anything but `y`/`yes`, EOF, or timeout denies).
- A denial is a legitimate workflow outcome: the run exits `2`, the award is
  rejected, and no order/delivery/refund is created. It is not retried with
  changed quantities, suppliers, or scope.

## Tests

Unit tests in `crates/rawmate-cli/src/demo.rs` (6 tests):

- award prefers the lowest verified quote and falls back when none is verified
- UUIDv5 IDs are deterministic and distinct per seed
- supplier factor is deterministic and within the intended 9.40%–10.299% band
- refund math uses the awarded unit price
- money formatting

Integration tests in `crates/rawmate-cli/tests/demo_buy.rs` (6 tests):

1. `approve_run_completes_the_mock_purchase` — fixture snapshot with 3 suppliers
   (one unverified) + a buyer + an unrelated packer; asserts 3 supplier quotes,
   verified-lowest award, approval before order, consistent order/delivery/
   refund/500-unit refund amount, reconciled totals, full timeline, exit 0.
2. `deny_run_stops_before_order_and_exits_nonzero` — exit 2, denied/rejected,
   null order/delivery/refund, no `order.created`/`refund.processed`.
3. `repeat_runs_are_deterministic` — two full runs in clean temp HOMEs produce
   identical JSON.
4. `prompt_gate_accepts_stdin_yes` — real interactive gate approves via stdin.
5. `prompt_gate_denies_on_stdin_no` — real interactive gate denies via stdin.
6. `real_snapshot_smoke` — uses the real 30,418-company snapshot when present
   (skips in clean checkouts because the snapshot is gitignored).

Run:

```sh
cargo test -p rawmate-cli --test demo_buy
cargo test --workspace
```

## What is covered / not covered

Covered (mock, but using the real tools and code paths):

- Snapshot loading and search/shortlist filtering from the real
  `data/directory-snapshot.json.gz` (30,418 companies in the checked-in local
  fixture; 3 suppliers shortlisted for the demo query).
- Single-company profile lookups for every shortlisted supplier.
- Quote creation, deterministic mock pricing, lead times, and event emission.
- Award selection rule (lowest verified quote), approval gating, approval
  events, denial/abort path, order/delivery/return/refund objects and totals.
- Exit codes, JSON/human output, determinism, and the interactive gate.

Not covered (by design for this mock):

- No RFQ/requirement/negotiation state machine, revisions, or supplier outreach.
- No real supplier quotations, price agreements, contracts, or legal terms.
- No inventory, warehouse, carrier, shipping, customs, tax, freight, or duty
  processing; delivery is a timestamped mock event.
- No payment/capture/refund processor; the refund is a mock event at the
  awarded unit price (no fees, taxes, or partial-line rules beyond one SKU).
- No durable business-object store: orders/awards/quotes/refunds exist as
  private events in the local SQLite queue, not as transactional records. The
  event queue is the only persistence.
- No multi-supplier split awards, cancellations, amendments, or re-quotes.
- No authentication/authorization beyond the single approval gate, no audit
  signing, and no network sync (events stay local).

To make this a real purchase flow, replace the scripted quote generator with a
real RFQ/quotation tool, replace the order/delivery/refund emitters with real
ERP/3PL/payment adapters, keep the approval gate bound to the award revision
and amount, and add state-machine and persistence tests. Keep every commercial
event private and mark inferred/mock provenance until a human approves.