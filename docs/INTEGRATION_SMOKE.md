# OS ↔ production integration smoke (offline, no credentials)

`rawmate-os` and `procurement-cursor` are verified together with a deterministic
mock trace: OS `demo buy` (mock purchase) → production order/fulfilment engine,
plus the OS CLI's `server`/`emit`/`sync` against the `POST /api/v1/events`
ingest contract. No Supabase, GitHub, network provider, or paid API is used.

Full matrix, contracts, coverage limits, and file list:
`../../procurement-cursor/docs/INTEGRATION_MATRIX.md` (in the sibling production
repo).

## Run

From the production repo (`procurement-cursor`):

```bash
bash scripts/integration-smoke.sh
```

The script lives in the production repo; if the OS repo is not at the default
sibling path, pass `OS_REPO=/path/to/rawmate-os` (and optionally
`INTEGRATION_PORT` / `INTEGRATION_WORK`).

What it does:

1. Builds `rawmate-cli` and runs `demo buy --snapshot data/directory-snapshot.json.gz --json`
   (fixed clock `2026-12-21T09:00:00Z`, UUIDv5 seeds, integer cents).
2. Asserts the JSON contract: `mode/mock/providers/external_calls`, totals
   (`awarded = order.total`, `net = awarded - refunded`), refund line math
   (`500 × 43 = 21500`), awarded quote == order lines, last timeline event
   `demo.completed` with `net $19985.00`.
3. Starts the OS reference ingest server on a free port, mints an
   `events:write` token, emits `order.created` for the demo order, syncs
   (expects `Synced 1 events.`), replays (expects `Synced 0 events.`),
   then takes the server down, queues a fresh event, and expects sync to
   exit non-zero with `event sync failed` (not a zero-count success).
4. Runs production network API contracts with a fake Supabase client and no
   credentials: `lib/v1EventsRoute.test.ts`,
   `lib/v1NetworkSimulation.test.ts`, `lib/v1AgentValidation.test.ts`.
5. Runs production domain engine contracts in-process (mocked/local):
   `lib/integration/domainEngines.test.ts` (commercial award → order → margin
   ledger, per-line allocation caps), `lib/integration/osDemoToOrder.test.ts`,
   `lib/integration/demoOutput.test.ts`.

Observed: **16 passed, 0 failed**, exit 0, at the pass run and again after
the concurrent auth-contract mock updates. Separate full suites:
`npx vitest run` → the production tree at the pass head had **821 tests /
42 files** before this pass's additions; this pass adds 8 tests (route +4,
domain engines +3, simulator regression +1). The final targeted run of the 11
contract files is **75/75 passed**; the final full-tree run was **53 files /
961 tests passed**, and `tsc --noEmit` is clean. OS: `cargo test --workspace` → **308 passed / 0 failed** (195 original
  crates plus the concurrent `crates/rawmate-domain` crate, which contributes
  98 tests, plus 15 new offline-hardening tests); `--exclude rawmate-domain` →
  **195 passed / 0 failed** (the original gate).

Artifacts: `procurement-cursor/integration-smoke-out/` (`demo.json`,
`server.log`, `emit*.log`, `sync*.log`, `vitest.log`,
`vitest-domain.log`). Override with `INTEGRATION_WORK`, `INTEGRATION_PORT`,
or `OS_REPO`.

## Contracts pinned by the smoke/tests

- **Demo buy**: explicit mock (`mode: "mock"`, `providers: "none"`,
  `external_calls: []`, `llm: null`), deterministic output, exit `0` completed
  / `2` approval denied / `1` tool or IO error. The order object is `created`;
  the delivery object is `delivered`; the return/refund is scripted mock data.
- **Sync envelope**: preserves real `occurred_at`/`observed_at`, installation,
  provenance, visibility, license scope, sharing policy, and consent reference;
  a sync transport failure is an error (events stay queued), not `Ok(0)`.
- **Ingest**: `POST /api/v1/events` with the install token; 401/403/413
  auth/scope/batch-limit behavior; idempotent replay counts duplicates; the
  production route upserts on `idempotency_key` and returns
  `{accepted, duplicates, rejected, request_id}`.
- **Domain**: awarded quote total == order total exactly; line items/SKU/
  quantity/unit price preserved; refund == returned quantity × unit price;
  order ends `refunded`; events include `order.delivered`,
  `return.requested`, `return.refunded`; commercial award is the ranked quote.

## Gaps fixed

- Production `lib/orders/simulator.ts` default shipping plan now creates one
  full-qty fulfilment per line. Previously it shipped only lines 1-2, so a
  4-line OS demo order was marked `refunded` with 20,000 of 20,200 cents
  allocated. `lib/integration/osDemoToOrder.test.ts` now asserts every line is
  in a delivered fulfilment and allocated cents == awarded total; a regression
  test covers the 4-line default.
- New `lib/integration/domainEngines.test.ts` covers commercial award → order
  → margin ledger (order cents vs micro-USD provider cost), INR FX/bundle
  margin, and per-line allocation caps.
- `lib/v1EventsRoute.test.ts` adds OS-shaped `occurred_at`/`observed_at` and
  shared/attributed visibility, inferred-public/public-contact-without-consent
  rejection, the 100-event boundary, and over-limit payload rejection (11 tests
  total).
- `scripts/integration-smoke.sh` splits network API (step 4) and domain engine
  (step 5) contracts; 16 checks pass.

Earlier gaps fixed:

- `rawmate-runtime::sync_events` swallowed transport failures (`Ok(0)`); now
  returns `Err` and the CLI exits non-zero (`sync_contract.rs`).
- `unsynced_events` column mapping / `occurred_at` regression in
  `rawmate-memory`; fixed with `Option<DateTime<Utc>>` and fallbacks, covered
  by `sync_contract.rs`.
- Test bugs: `v1EventsRoute` 401 split (`missing_token` vs `invalid_token`);
  `osDemoToOrder` supplier `responseRate: 1`, `rankQuotes`/`FIXED_NOW` imports.
- Harness: removed invalid `cargo --manifest-path /c/...` usage; demo JSON
  written from the parent shell into the production repo; negative sync queues
  a fresh event after the server goes down; dynamic free port and `exec`'d
  server PID avoid stale servers masking the negative case.

## Not covered / limits

No live Supabase/RLS, production deployment, real network provider/enrichment,
live payments/margin settlement, or concurrent load was exercised; the
production route tests mock Supabase and the OS reference server is a local
mock. This is offline contract/smoke verification, not a live production
readiness claim. See the matrix for the full coverage table and file list.