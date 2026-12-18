# Phase 4 — Enrichment Gateway (design + mock prototype)

Status: design and mock only. This is not wired into the runtime, not
production-ready, and not a claim that the TREG catalog/pricing is stable. The
current production pipeline is `procurement-cursor/lib/treg/enrichment.ts` and
`lib/treg/client.ts`.

## Current behavior being generalized

The existing orchestrator already has the right building blocks:

- Resolve a domain from a name/domain hint (EXA is best-effort, not required).
- 48-hour cache for complete/partial jobs; a 1-hour pending-job lease prevents
  concurrent paid duplicates.
- Stages: company enrich, employee finder, work-email find, email verify, then
  dedupe/normalize and upsert `enrichment_jobs`.
- Per-job ceiling (`ENRICHMENT_JOB_CEILING_USD`, default 0.50), minimum TREG
  balance (default 1.00), and a per-user daily spend cap (default 2.00).
- SHA-256 idempotency keys (`userId:scope:step`), `X-Treg-Route-Max-Cost`,
  `X-Treg-Cost-Micro`, replay detection, and usage ledger rows.
- User-safe error codes only; balance/team/platform failures are handled
  internally and not forwarded.
- Partial results are cached; a failed paid job should fail/refund rather than
  silently fall back to scraper data.

The gap is that this logic is one orchestrator with inline provider calls. It
does not expose a stable agent-facing contract, a provider abstraction, a
per-agent/tenant margin ledger, or a single redaction/privacy boundary.

## Design

```
agent/client
   │ HTTP/JSON (auth scopes, idempotency key, budget)
   ▼
Enrichment API ──► Orchestrator ──► Provider registry
   │                    │                 ├─ TREG (company/people/email)
   │                    │                 ├─ BlitzAPI (employee finder)
   │                    │                 ├─ EXA (domain resolution)
   │                    │                 └─ mock/fixture provider
   │                    ├─ lease/lock, retry policy, budget check
   │                    ├─ ledger (actual, replay, estimate, margin)
   │                    └─ redaction/privacy boundary
   ▼
job status/result (partial allowed, failed explicit)
```

The gateway is the only place that knows provider endpoints, quotas, retries,
and cost accounting. Agents/tools call the gateway; they do not call providers
or hold tokens.

## Agent-facing API

Async by default, with an optional synchronous mode for small jobs.

```
POST /v1/enrichments
{
  "tenant": "acme",
  "agent_id": "rawmate/buyer-discovery",
  "target": {"name": "Acme", "domain": "acme.com", "linkedin_url": null},
  "stages": ["company", "people", "email_find", "email_verify"],
  "budget_usd": 0.50,
  "idempotency_key": "agent-run-123:company-acme",
  "options": {"include_contacts": true, "country": "US"}
}
```

Responses:

- `202` with `{job_id, status:"queued", idempotency_key, price_estimate_usd}`
- `GET /v1/enrichments/{job_id}` -> status, stages, progress, cost, error
- `GET /v1/enrichments/{job_id}/result` -> normalized profile/contacts (or 409
  if not complete)
- `POST /v1/enrichments/{job_id}/cancel` -> best-effort; queued jobs stop
  before spend, running jobs finish the current stage and stop.

Error codes should be stable and machine-readable:
`invalid_request`, `unauthorized`, `budget_exceeded`, `quota_exceeded`,
`provider_unavailable`, `provider_error`, `conflict` (in-progress/idempotent
replay), `not_found`, `cancelled`, `partial`. Never forward provider balance,
team caps, or raw provider error bodies.

Idempotency: the client supplies a job key. A duplicate returns the original
job/result with `replayed: true` and zero additional charge. Stage keys are
derived from the job key + stage + stable target/person identity so retries
replay rather than double-charge.

## Provider layer

- Capabilities: company profile, employee search, work-email find, email
  verify, domain resolution, normalization, confidence/verification status.
- Routing: explicit stage order, provider waterfall/fallback only where misses
  are free or within budget; no blind multi-provider fan-out.
- Every call: timeout, max cost, idempotency key, stable call id, metadata
  (tenant/agent/feature/job), redacted request logging.
- Normalization: domain/email/phone/LinkedIn canonicalization, dedupe by stable
  keys, confidence and source provenance preserved.
- Providers are swappable behind a trait/interface; TREG/BlitzAPI/EXA are
  implementations, not assumptions in the orchestrator.

## Retry and idempotency

- Retry only transient classes: network/5xx/timeout/rate-limit with backoff and
  jitter. Do not retry validation, quota/balance, auth, or permanent provider
  errors.
- Use the same stage idempotency key on retry; a replay charges zero and returns
  the original result.
- A pending job lease prevents concurrent paid duplicates; expiry/reconciliation
  handles crashed workers.
- If a stage succeeds but a later stage fails, keep the result `partial` with
  completed stages and spend; do not discard paid data.
- On retry exhaustion or budget/quota failure, mark the job terminal (`partial`
  if any paid work succeeded, otherwise `failed`), record the reason, and
  reconcile/refund according to provider policy.
- Idempotency keys must survive retries and process restarts; store them with
  the job/ledger.

## Cost and margin ledger

Ledger rows per provider call/job:

```
job_id, tenant, agent_id, stage, provider, endpoint, call_id,
idempotency_key, attempt, estimate_micro_usd, actual_micro_usd,
replayed (bool), status, created_at
```

Formulas/controls:

- actual spend = sum of non-replayed `actual_micro_usd` for the job;
- estimate = sum of catalog estimates for planned stages;
- margin = job price - actual spend - platform overhead (storage/egress/labor
  allocation);
- replay rows show zero actual charge but retain the original cost for audit;
- caps: per-job budget, per-tenant daily/monthly, per-agent rate/cost, minimum
  balance before paid work;
- alerts/holds when margin is negative, spend exceeds forecast, replay rate is
  abnormal, or a provider's price changes;
- refunds/credits recorded explicitly; partial jobs show spend and recovered
  value separately.

The ledger must be append-only-ish (corrections as new rows) and must not leak
provider secrets or raw error bodies.

## Redaction and privacy

- Scrub secrets/tokens/API keys from provider responses, prompts, logs, ledger
  metadata, and API responses before persistence/serialization.
- Apply the existing event/contact rules: private by default; inferred facts
  cannot be public; public contacts require consent/license; contact visibility
  caps.
- Return only fields the agent/tenant is authorized to see; do not include raw
  provider payloads or other tenants' data.
- Keep audit metadata (who/what/when/which provider/cost) without secrets.

## Failure behavior

- `invalid_request`: no spend; fix request.
- `budget_exceeded`/`quota_exceeded`: stop before further spend; partial if
  prior stages succeeded; no blind retry.
- `provider_unavailable`/timeout: retry with backoff within stage/job budget;
  if exhausted, partial/failed with reason.
- Provider 5xx after charge: reconcile/call provider with the same idempotency
  key; never issue a duplicate paid call.
- Cancelled: no new stages; completed stages remain; result marked cancelled
  only if no paid work, otherwise partial/cancelled with spend.
- Worker crash: lease expiry/reconciliation; idempotent replay; ledger is the
  source of truth for spend.

## Mock prototype

`scripts/enrichment_mock.py` is a stdlib-only demonstration of the contract:

- baseline complete job with cost/margin;
- idempotent replay with zero additional charge;
- a transient email-verification failure that retries and succeeds;
- a quota failure after company/people work that yields `partial`;
- secret redaction in the returned result.

Run:

```
python3 scripts/enrichment_mock.py
```

It exits nonzero if an assertion fails. It does not call TREG/BlitzAPI/EXA and
does not modify the runtime.

## Acceptance for a real implementation

1. Agent/tool call reaches the gateway without provider credentials.
2. Duplicate job key returns the original result and zero new spend.
3. Transient stage retry succeeds once and charges once (replay semantics).
4. Partial/failed statuses, spend, stages, and reasons are persisted.
5. Ledger margin/caps work; negative margin alerts.
6. Secrets are absent from responses/logs/ledger; contact/inferred rules hold.
7. Crash/replay reconciliation leaves spend correct.

## Non-goals/limitations

- No provider pricing/guarantee claims; TREG catalog and quotas can change.
- Mock uses fixture data and fixed costs; it is not a benchmark.
- The gateway does not decide sales/legal/compliance policy beyond the stated
  privacy/consent rules.
- Not wired into workflows/runtime in this phase; no production migration.