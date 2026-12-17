# ENRICHMENT_GATEWAY.md — Phase 4 agent-facing enrichment contract

Design doc for the server-side gateway in `procurement-cursor` (TypeScript)
and the client-side `request_enrichment` tool in `rawmate-tools` (Rust,
built in parallel — this doc is the contract it implements against).

Phase 4 roadmap item: "provider-independent gateway interface over the
existing treg pipeline" (`lib/enrichment/gateway.ts`: `resolveCompany →
findDecisionMakers → findEmails → verifyEmails → normalize`) plus a
machine API so local agents can request enrichment, pay, and poll results.

**Hard boundary:** the Rust side never sees treg credentials, prices in
provider terms, or `treg_usage` internals. It sees job states and
normalized results only. All money movement stays in the existing
`payment_orders`/wallet flow.

---

## 1. Existing surface this builds on (verified)

- `enrichment_jobs` (Supabase): `id uuid`, `user_id`, `company_name`,
  `domain`, `status ∈ pending|complete|partial|failed`,
  `company_profile jsonb`, `decision_makers jsonb`, `stages_completed
  text[]`, `total_cost_micro bigint`, `payment_order_id` (nullable, added
  2026-11), timestamps. RLS: owner-read only.
- `EmailStatus = 'verified' | 'unverified' | 'risky' | 'invalid' | 'unknown'`
  on decision-maker records.
- `treg_usage` ledger: per-call `cost_micro`, `idempotency_key`, `feature`,
  `endpoint_id`. Join to `payment_orders.amount_minor` for margin.
- Existing gates: 48 h per-user+domain job cache, $0.50/job ceiling
  (`ENRICHMENT_JOB_CEILING_USD`), $1 minimum treg balance for paid jobs,
  $2/user/day spend cap.
- Auth conventions (`/api/v1/*`, `lib/apiAuth.ts`): Bearer `rmt_` token,
  `hasScope`/`requireScope`, `checkDailyQuota` → 429 `quota_exceeded` +
  `Retry-After`, `request_id` on responses, errors shaped
  `{ error: <code>, message: <text> }`. Scopes in `API_SCOPES`:
  `directory:read`, `company:read`, `contacts:read`, `enrich:write`,
  `contribute:write`, `events:write`, `procurement:write`, `sales:read`.

---

## 2. `POST /api/v1/enrich/requests`

Creates an enrichment request for one company. Scope: **`enrich:write`**.
Idempotent: safe to retry.

### Request

```jsonc
{
  "company": {
    "name": "Acme Fasteners Inc",        // required
    "domain": "acmefasteners.com",       // required if known; else server resolves
    "website": "https://acmefasteners.com" // optional hint
  },
  "options": {
    "include_decision_makers": true,     // default true
    "max_decision_makers": 5,            // default 5, cap TBD
    "payment_method": "auto"             // "auto" | "wallet" | "checkout"
  },
  "idempotency_key": "agent-scoped-unique"  // required; see §5
}
```

`tenant_id`/`user_id` are stamped from the token server-side — never
trusted from the body (same rule as `/api/v1/events`).

### Response — two shapes

**A. Cache hit or wallet-covered (200):**

```jsonc
{
  "request_id": "req_...",
  "job_id": "uuid",
  "status": "pending",                  // pending|complete|partial|failed
  "cached": true,                       // true if served from 48h cache
  "payment": { "required": false }
}
```

If `payment_method: "wallet"` and balance covers the price, the order is
created and fulfilled synchronously via `purchaseWithWallet` — same
idempotent fulfilment path as the web flow.

**B. Payment required (402):**

```jsonc
{
  "request_id": "req_...",
  "job_id": "uuid",                     // reservation row, status=pending_payment
  "status": "awaiting_payment",
  "payment": {
    "required": true,
    "product": "enrichment_company",    // or "enrichment_bundle" later
    "amount_minor": 500,                // server-authoritative, USD cents
    "currency": "USD",
    "checkout_url": "https://...stripe-checkout...",
    "expires_at": "ISO-8601"
  }
}
```

`checkout_url` is the existing provider checkout (Stripe for USD,
Cashfree for INR — currency picked server-side from token plan/config,
OPEN QUESTION §7). The agent surfaces this URL to the user; **the agent
never collects card data.** After payment, the existing webhook/verify →
`markOrderPaidAndFulfil` path creates/links the `enrichment_jobs` row and
runs the pipeline — no new fulfilment code.

`job_id` is returned in both shapes so the client can poll immediately;
in shape B the job sits at `awaiting_payment` (not `pending`) until paid.

### Errors

| HTTP | `error` | Meaning |
|---|---|---|
| 400 | `invalid_json` / `invalid_request` | malformed body, missing `company.name` |
| 401 | `missing_token` / `invalid_token` | auth |
| 402 | `payment_required` variant | only if client explicitly forbids checkout flow — see OPEN QUESTION |
| 403 | `insufficient_scope` | token lacks `enrich:write` |
| 404 | `company_not_found` | directory resolve failed AND no domain given |
| 409 | `duplicate_request` | same `idempotency_key`, different payload |
| 429 | `quota_exceeded` | daily quota/spend cap; `Retry-After` header |
| 503 | `enrichment_unavailable` | provider down / treg balance too low |

All error bodies include `request_id`. Metered in `api_usage` with
`endpoint = '/api/v1/enrich/requests'`, `units = 1`.

---

## 3. `GET /api/v1/enrich/jobs/{id}`

Scope: **`enrich:write`** for own jobs (the scope that created them);
consider `contacts:read` if we later expose read-only job status —
OPEN QUESTION §7. Ownership enforced server-side: job's `user_id` must
equal token's `userId` (tokens aren't Supabase sessions; check in route
code, same as `/api/v1/events`).

### Response (200)

```jsonc
{
  "job_id": "uuid",
  "status": "complete",               // pending|awaiting_payment|complete|partial|failed
  "company": { "name": "...", "domain": "..." },
  "result": {                          // null until complete/partial
    "company_profile": { /* normalized treg companies.enrich output */ },
    "decision_makers": [
      {
        "name": "...", "title": "...", "linkedin_url": "...",
        "email": "...", "email_status": "verified",
        "confidence": 0.0-1.0, "source": "treg"
      }
    ],
    "stages_completed": ["resolve_company","find_decision_makers","find_emails","verify_emails","normalize"]
  },
  "cost": { "total_micro_usd": 412000 },   // internal cost — see OPEN QUESTION
  "created_at": "...", "updated_at": "...", "completed_at": "..."
}
```

Polling contract: agent polls with backoff (suggest 5 s → 30 s cap,
max ~10 min). `Retry-After` not used here; `status: pending` is a normal
200, not 202-with-header, to keep the client simple.

### Webhook (optional, Phase 4b)

`POST` to a per-installation callback URL registered at request time
(`options.callback_url` + `options.callback_secret` — HMAC-signed body,
same pattern as Cashfree webhook verification). OPEN QUESTION §7: whether
v1 ships webhooks at all — polling is sufficient for the Rust tool loop
which can `delay` between polls inside a workflow.

---

## 4. Provider gateway mapping

`lib/enrichment/gateway.ts` (TS) defines the provider interface; the treg
adapter maps CM-4 stages onto it:

| Gateway stage | treg endpoint today | Notes |
|---|---|---|
| `resolveCompany` | `treg.companies.enrich` | returns profile + LinkedIn URL; also resolves name→domain when `domain` absent |
| `findDecisionMakers` | `blitzapi.people.employee-finder` | needs LinkedIn URL from stage 1; title-filter bug fixed 2026-12-10 |
| `findEmails` | `treg.people.email.find` | routed; free-provider misses expected |
| `verifyEmails` | `treg.people.email.verify` | → `EmailStatus` |
| `normalize` | `saveJob` / response shaping in `enrichment.ts` | produces `company_profile`, `decision_makers[]`, `stages_completed` |

The scraper fallback stays a *provider*, not a stage — gateway picks
provider by config flag per licensing rules (DATA_MODEL §2.2: directory
stays email-free; enrichment is the only PII surface).

---

## 5. Idempotency

- `idempotency_key` (body field, required): unique per `(user_id,
  idempotency_key)`. Same key + same payload → returns the existing
  `job_id`/response (200, `duplicate: true`). Same key + different
  payload → 409 `duplicate_request`. Stored on the reservation row —
  add `idempotency_key text` + unique index to `enrichment_jobs` or a
  thin `enrich_requests` table (OPEN QUESTION §7: new table vs. column).
- Internal pipeline idempotency already exists: treg call idempotency
  keys, `(payment_order_id, company_name)` unique on jobs, atomic status
  transitions. The gateway adds no new non-idempotent writes.
- Job cache: 48 h reuse means a repeat request for the same domain often
  returns `cached: true` with `status: complete` immediately — agents
  should treat that as success, not an error.

---

## 6. Rust client: `request_enrichment` tool

`rawmate-tools` registers `request_enrichment` (built in parallel —
contract below is what it must satisfy):

- **Args:** `{ "company_name": string, "domain"?: string,
  "website"?: string, "max_decision_makers"?: int }`.
- **Auth:** uses the installation's `rmt_` token from config
  (`network.api_base_url` + token env, same as the sync client). Offline /
  unconfigured → tool fails loudly with `network_not_configured`, never
  fabricates.
- **Flow:** POST `/api/v1/enrich/requests` → if `payment.required`,
  returns `{ "status": "awaiting_payment", "checkout_url": ... }` to the
  model **and** calls `request_approval`-equivalent surfacing — the model
  must present the URL to the user; payment is a human action. The tool
  then either (a) returns immediately with instructions to re-call with
  `job_id` after payment, or (b) polls `GET /jobs/{id}` up to a bounded
  `poll_budget_secs` (default ~120 s) then returns `still_pending` +
  `job_id` so a workflow `delay`+retry step can resume later.
- **Manifest gating:** tool only works if manifest declares it in
  `tools` and `enrich:write` in `permissions`. `request_enrichment`
  implies `spend_money` approval semantics — manifest `approvals` should
  list `spend_money`; the tool itself returns the payment URL rather than
  blocking on approval (the human pays on the checkout page).
- **Events:** emits `enrichment.requested` on POST and
  `enrichment.completed|failed` on terminal poll status — already in the
  v0 taxonomy (`EVENT_SPECIFICATION.md` §4). `inferred: false`,
  `visibility: private` (results contain PII — contacts cap at `shared`
  per spec §7; enrichment *results* themselves should not be emitted as
  events at all beyond status).

---

## 7. Open questions

1. **Pricing exposure.** Should the API return `amount_minor`/`currency`
   (transparency, agent can budget) or hide price behind
   `payment.checkout_url`? Web product shows prices publicly; leaning
   toward returning them — but confirm bundle pricing applies or agent
   API is single-company only in v1.
2. **`cost.total_micro_usd` in job response.** Internal cost is
   admin-only today (`treg_usage` RLS). Exposing per-job cost to the
   paying agent leaks margin. Proposal: omit from v1 response; revisit
   if agents need budget telemetry.
3. **Webhook auth.** If webhooks ship: HMAC signature with per-request
   secret, timestamp tolerance, replay window — mirror
   `payments/stripe.ts constructWebhookEvent` conventions. Defer until a
   real consumer needs push.
4. **Refund path.** Existing refunds are Cashfree-only and admin-initiated
   (`/api/payments/refund`). Agent-initiated refund on `failed` job:
   auto-refund-to-wallet already exists for total job failure. Decide:
   agent API gets `POST /api/v1/enrich/jobs/{id}/refund` (scope
   `enrich:write`, only for `failed` within N days) or stays admin-only?
   Leaning admin-only for v1.
5. **Storage shape.** `enrich_requests` reservation table vs. columns on
   `enrichment_jobs` (`idempotency_key`, `status=awaiting_payment`,
   `callback_url`). Reservation rows that never get paid need expiry —
   a sweeper or lazy-expire on read.
6. **Scope split.** `enrich:write` covering create+poll+refund vs. adding
   `enrich:read`. Fewer scopes is simpler; `contacts:read` exists and
   arguably fits "read enrichment results" better. Decide before minting
   docs.
7. **Multi-company bundles via API.** `enrichment_bundle` exists for web.
   Agent API v1 = single company; bundle endpoint later if demand shows.
