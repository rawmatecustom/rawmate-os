# PHASE10_INTELLIGENCE.md — Permissioned shared intelligence

**Status: design + pure-domain implementation.** `intelligence.rs` implements
the Phase 10 aggregation/suppression domain (29 tests: epsilon/budget,
idempotency, privacy/conflicts, simulator); production network tables, privacy
review, and serving paths are not implemented. This document remains the target
design and mock example. It adds no schema, CLI command, event, or runtime
behavior, and it does not claim production readiness. Any future implementation
must reconcile this doc with the code it changes, not the reverse. The numbers
used below (thresholds, epsilon values, sample sizes) are illustrative defaults
for discussion, not policy and not universal.

---

## 1. Purpose and scope

Phase 10 would let participating tenants contribute demand, response, and
price-band observations to a shared intelligence layer, then receive only
permissioned aggregates — never raw records and never another tenant's identity
by default.

The commercial problem: a buyer asking for a price or lead time often has only
its own RFQ history, and a supplier often has only its own quotes. Shared
aggregates can give both a market-level benchmark (price bands, response
distributions, demand volume by category/region/period) without exposing the
underlying transactions. That is useful for budgeting, supplier shortlisting,
and negotiation preparation. It is not a marketplace, an auction, a price
oracle, or a substitute for negotiation.

Three data families are in scope for design:

| Family | Example metrics | Why it is sensitive | Default sharing |
|---|---|---|---|
| Demand | quantity by category/spec/region/period; urgency; budget band (not exact budget, if at all) | Reveals a buyer's plans, scale, and timing; a unique large order can identify the buyer even without a supplier name | Private; network aggregation only with explicit tenant opt-in |
| Response | RFQ response time, quote count, acceptance rate, lead time, withdrawal/rejection reasons | Reveals commercial behavior and negotiating posture; partner relationships are confidential | Private by default; `shared` only to an authorized counterparty with a consent reference; network only with opt-in |
| Price band | unit price in minor units, currency, quantity band, incoterm/freight basis, region, period | Trade secrets; price is often the most sensitive commercial attribute a supplier has | Private; network aggregation only with explicit opt-in; publish bands, not exact prices |

Out of scope for this phase:

- A marketplace, auction, procurement bot, automated negotiation, or price
  recommendation that commits anyone to a transaction.
- Real-time feeds. Aggregation is batch/periodic; freshness is a published
  property, not a guarantee.
- Availability, quality, compliance, capacity, or delivery promises. An
  aggregate price band is not a quote, a stock check, or a quality signal.
- Contact data, personal data, or anything requiring a person's consent beyond
  the tenant-level commercial relationship. Contacts are excluded from network
  aggregation by default (see §6.1).
- Training models on tenant data, public price indices, or cross-border data
  transfers without separate legal review.
- Changes to the existing runtime, crates, events, CLI, or tests. This is a
  design document plus a prompt-level mock example.

Design sources of truth: [`docs/EVENT_SPECIFICATION.md`](EVENT_SPECIFICATION.md)
for envelopes and visibility, [`docs/DATA_MODEL.md`](DATA_MODEL.md) for canonical
entities, [`ROADMAP.md`](../ROADMAP.md) for phase status, and
[`SECURITY_AND_PRIVACY.md`](SECURITY_AND_PRIVACY.md) for controls.

---

## 2. Principles

- **Private by default, opt-in per scope.** A tenant's demand, response, and
  price observations are private unless the tenant explicitly opts in to a
  named scope (network aggregate or a specific partner). Opt-in is scoped by
  data family, entity granularity, region, and period where practical, and is
  revocable. An agent or installer must not be able to opt a tenant in.
- **The tenant is the default privacy unit** for commercial data. If a dataset
  involves individuals or contacts, the privacy unit is the person and network
  aggregation is off by default; contacts require a consent reference and a
  separate legal basis.
- **Aggregates, not rows.** Consumers and agents receive releases (values,
  bands, counts, limits). No query returns raw observations, and no release
  includes tenant identifiers by default. A tenant can query its own
  tenant-scoped view of its own data; that is a different scope and must be
  explicit.
- **Minimum aggregation and suppression are disclosure controls, not privacy
  proofs.** Small-cell suppression prevents obvious disclosure but is vulnerable
  to differencing and complementary queries. Differential privacy (DP), where
  used, gives a formal guarantee only under stated adjacency, contribution
  bounds, and composition assumptions. Never label suppression "differential
  privacy" or claim a dataset is anonymous.
- **Small samples are reported honestly.** Below the minimum, return
  `insufficient_data` or `suppressed` with a reason. Missing data is unknown,
  not zero. Do not rank, score, interpolate, or present a composite on noise.
- **Every release is explainable.** Include the bucket, scope, `n` (or a coarse
  bucket), suppression status, epsilon used where DP is used, as-of time,
  methodology/version, and limitations. If those cannot be included, the
  release should not be made.
- **Immutable inputs, derived outputs.** Observations are append-only. Corrections
  and retractions are new events that supersede earlier ones; aggregates
  recompute from the event log. Past releases are not silently rewritten; a
  new release version supersedes them.
- **Idempotent and replay-safe.** Retries and redeliveries must not duplicate
  observations or double-count aggregates. Idempotency keys are stable per
  logical observation, not per HTTP attempt.
- **Audit, budget, and kill switch.** Log who asked what, which release was
  returned, whether it was suppressed, and how much budget was consumed. Enforce
  per-tenant and per-requester limits. Provide a kill switch that stops new
  releases without touching local operation.
- **No anonymity or production-readiness claims.** DP is a technical property
  under assumptions; it is not a legal compliance certificate, an access-control
  mechanism, or a guarantee against a determined adversary with auxiliary data.
  Any public-facing claim needs legal review.
- **Offline-first.** Local runs must work with no network and no broker. Shared
  intelligence is an optional network capability; nothing in the local runtime
  may depend on it to record a state or answer a local request.

---

## 3. Actors, scopes, and trust boundaries

| Actor | Responsibilities | Constraints |
|---|---|---|
| Tenant data owner | Decide whether and what to contribute; opt in/out; revoke; query own data | Cannot be overridden by an agent; consent/legal basis recorded |
| Tenant agent / installation | Submit observations on the tenant's behalf; query allowed scopes | Acts under tenant identity and scopes; cannot opt in or export raw data |
| Broker / operator | Authenticate, scope, dedupe, validate, aggregate, apply DP/suppression, audit | Sees raw data only as needed for aggregation; must minimize retention and access; separate trust role from tenants |
| Consumer agent / analyst | Query releases; render results honestly; request coarser queries | Cannot request raw rows, tenant identifiers, or arbitrary filters that defeat minimum aggregation |
| Reviewer / admin | Review public/attributed promotions, policy changes, budget exceptions | Cannot silently bypass audit; changes logged; segregation of duties |
| Counterparty (partner share) | Receive a `shared` release for a defined relationship | No re-sharing; scope expires; consent reference recorded |

Scope model:

- `tenant:private` — the owning tenant and its authorized agents/service role.
  Never aggregated.
- `tenant:shared` — named counterparties for a specific relationship (for
  example, an RFQ counterpart), with `consent_reference`, scope, and expiry.
  Not network-wide and not re-shareable.
- `network_aggregate` — the tenant opts in to contribute to a defined aggregate
  scope. The tenant receives only releases it is allowed to see; it does not
  receive raw contributions from others.
- `public` — review-gated, licensed, attributed commercial data. This is rare
  for price/demand data and should reuse the existing contribution review
  queue rather than inventing a second pipeline. Inferred data must not be
  public without human review.

Identity and authentication:

- `installation_id` identifies a CLI install; `agent_id` identifies a manifest
  or registry entry; an API token carries scopes such as `intel:read`,
  `intel:contribute`, and `intel:admin`. The server stamps `tenant_id` from the
  authenticated principal and never trusts a client-supplied tenant.
- A partner share is a separate relationship grant, not a broader tenant scope.
- Agent permissions are declarative in the manifest today; any Phase 10
  implementation must enforce scopes server-side. Client-side allowlists are
  UX, not security.

Revocation and erasure:

- Opt-out stops future contributions and new releases that depend on them.
  It does not automatically retract releases already served; those are
  historical outputs. Define a retention/recomputation policy: how long releases
  persist, whether recomputation after erasure is required, and how consumers
  are notified.
- DP releases are not ordinary deletable records in the same way raw rows are:
  deleting the underlying data may not un-publish a released noisy statistic.
  This is a governance decision that must be made before launch, not after an
  erasure request. Document the tension and the chosen policy.

---

## 4. Data model (conceptual)

All names below are illustrative design names, not existing tables. The storage
engine is an open implementation decision; the sketch assumes a relational
store with JSONB for flexible provenance/buckets, as the existing Supabase
Postgres direction does. Money is stored in integer minor units with an ISO 4217
currency code, never as a floating-point number. Periods are explicit
(start/end dates, UTC semantics for timestamps) rather than inferred from
"recent".

### 4.1 Entities

- `intel_tenant` — tenant/org identity, display name, opt-in state per family
  (or a separate opt-in table), consent references, retention policy, status.
  Opt-in must be inspectable and revocable; a boolean alone is too coarse for
  family/scope-specific consent.
- `intel_identity` — installation/agent/partner identity, owning tenant, scopes,
  status, revocation time. An identity can be an installation, an agent, or a
  authorized partner; each has its own scope and audit.
- `intel_observation` — one raw, tenant-scoped observation. Fields include a
  stable observation id, tenant, identity, source event id, idempotency key,
  family (`demand`/`response`/`price_band`), entity type and key (taxonomy id,
  not free text), metric, value or price band, currency, unit, quantity, period
  start/end, geo region, observed time, provenance JSON, visibility, sharing
  scope, consent reference, supersedes link, and creation time. Raw rows are
  private by default and never leave the tenant's store except through an
  explicitly scoped contribution.
- `intel_aggregate` — a derived bucket: bucket key, scope, tenant/record counts,
  statistics (median, quantiles, sum/count where appropriate), epsilon used,
  noise method, methodology version, status (`ok`/`suppressed`/
  `insufficient`), and computation time. Aggregates contain no tenant ids and no
  free-text supplier names.
- `intel_release` — a served result: aggregate or query decision, requester
  identity, scope, serialized result, suppression flag, epsilon used, and time.
  This is the audit artifact for what a consumer actually saw.
- `intel_budget_ledger` — per tenant, family, and period: epsilon limit and
  used, updated atomically. Budget exhaustion suppresses new releases; it does
  not silently increase the limit.
- `intel_query_log` — append-only audit: requester, query shape, result hash,
  decision (`ok`/`suppressed`/`insufficient`/`denied`), reason, epsilon, and
  timestamp. Keep payloads minimal and never log secrets or unnecessary PII.

A taxonomy/entity table (`intel_entity`) should map stable keys to labels,
taxonomy version, and allowed granularity. Free-text categories and supplier
names must not become aggregate keys; they create unreproducible buckets and
can leak identity.

### 4.2 Schema sketch (illustrative, not executed)

```sql
-- Illustrative only. Not a migration, not run by this repo, not production DDL.
create table intel_tenant (
  tenant_id       text primary key,
  display_name    text not null,
  status          text not null default 'active' check (status in ('active','suspended','closed')),
  retention_days  integer not null default 365 check (retention_days > 0),
  created_at      timestamptz not null default now()
);

-- Family/scope consent lives here or in a child table; a single boolean is
-- intentionally not enough for scoped, revocable opt-in.
create table intel_tenant_opt_in (
  tenant_id      text not null references intel_tenant(tenant_id),
  family         text not null check (family in ('demand','response','price_band')),
  scope          text not null check (scope in ('network_aggregate','partner','public')),
  partner_key    text not null default '',   -- partner id, or '' for non-partner scopes
  consent_ref    text not null,
  granted_at     timestamptz not null default now(),
  revoked_at     timestamptz,
  primary key (tenant_id, family, scope, partner_key)
);

create table intel_identity (
  identity_id  uuid primary key,
  tenant_id    text not null references intel_tenant(tenant_id),
  kind         text not null check (kind in ('installation','agent','partner')),
  label        text,
  scopes       text[] not null default '{}',
  status       text not null default 'active' check (status in ('active','revoked')),
  created_at   timestamptz not null default now(),
  revoked_at   timestamptz
);

create table intel_observation (
  observation_id    uuid primary key,
  tenant_id         text not null references intel_tenant(tenant_id),
  identity_id       uuid not null references intel_identity(identity_id),
  source_event_id   uuid not null unique,
  idempotency_key   text not null,
  family            text not null check (family in ('demand','response','price_band')),
  entity_type       text not null,          -- 'category','spec','geo'
  entity_key        text not null,          -- taxonomy key, not free text
  metric            text not null,          -- 'quantity','lead_time_days','response_minutes','price_minor_units'
  value             numeric,                -- quantities/times; exact decimal where needed
  price_minor_units bigint,                 -- price only; integer minor units
  currency          char(3),
  unit              text,
  quantity          numeric,
  period_start      date not null,
  period_end        date not null,
  geo_region        text,
  observed_at       timestamptz not null,
  provenance        jsonb not null,
  visibility        text not null default 'private'
                    check (visibility in ('private','shared','public')),
  sharing_scope     text not null default 'tenant'
                    check (sharing_scope in ('tenant','shared','network_aggregate')),
  consent_ref       text,
  supersedes_id     uuid references intel_observation(observation_id),
  created_at        timestamptz not null default now(),
  unique (identity_id, idempotency_key),
  check (period_end >= period_start),
  check (sharing_scope <> 'network_aggregate' or consent_ref is not null)
);
create index intel_obs_bucket_idx
  on intel_observation (entity_type, entity_key, geo_region, period_start, period_end, family, metric);
create index intel_obs_tenant_idx on intel_observation (tenant_id, observed_at);

create table intel_aggregate (
  aggregate_id        uuid primary key,
  bucket              jsonb not null,   -- entity/geo/period/currency/metric/price_band
  scope               text not null check (scope in ('network','partner','public')),
  n_tenants           integer not null check (n_tenants >= 0),
  n_records           integer not null check (n_records >= 0),
  stats               jsonb not null,   -- median/quantiles/sum/count after controls
  epsilon_used        numeric not null default 0 check (epsilon_used >= 0),
  noise_method        text check (noise_method in ('none','laplace','gaussian','histogram')),
  methodology_version text not null,
  status              text not null check (status in ('ok','suppressed','insufficient')),
  computed_at         timestamptz not null,
  unique (bucket, scope, methodology_version)
);

create table intel_release (
  release_id        uuid primary key,
  aggregate_id      uuid references intel_aggregate(aggregate_id),
  query_id          text not null,
  requester_identity uuid references intel_identity(identity_id),
  scope             text not null,
  result            jsonb not null,
  suppressed        boolean not null,
  epsilon_used      numeric not null default 0,
  created_at        timestamptz not null
);

create table intel_budget_ledger (
  tenant_id      text not null references intel_tenant(tenant_id),
  family         text not null,
  period_start   date not null,
  period_end     date not null,
  epsilon_limit  numeric not null check (epsilon_limit > 0),
  epsilon_used   numeric not null default 0 check (epsilon_used >= 0),
  updated_at     timestamptz not null default now(),
  primary key (tenant_id, family, period_start, period_end)
);
```

The opt-in/scope check for `network_aggregate` is enforced by a join or trigger
against `intel_tenant_opt_in`, not by a simple table check. The schema is a
discussion aid; any implementation needs constraints, tests, and a migration
plan. `intel_query_log` is intentionally omitted here for brevity but is
required for audit and budget decisions.

---

## 5. Ingestion and dedupe

Pipeline (design only):

1. **Authenticate and scope.** Verify the token/installation/partner identity;
   stamp the tenant from the principal; check the requested family/scope and
   consent.
2. **Validate the envelope and payload.** Reuse the existing event envelope
   rules: required fields, schema version, size cap, provenance, inferred flag,
   visibility, and no secrets. Reject invalid events with a stable reason; do
   not partially index them.
3. **Canonicalize.** Normalize timestamps to UTC ISO-8601, money to integer minor
   units, currency to ISO 4217, units to a controlled vocabulary, numbers to a
   stable decimal representation, and JSON keys to a canonical order. Include
   the schema/key-scheme version in the dedupe key so a schema change does not
   silently collide with old data.
4. **Dedupe and persist.** Insert with a unique constraint on
   `(identity_id, idempotency_key)` (and ideally `source_event_id`). A duplicate
   returns the existing observation and a duplicate status; it must not create a
   second row or increment counts. Concurrency must be handled atomically
   (unique index/insert-ignore or equivalent), not by a check-then-insert.
5. **Apply sharing policy.** Private observations stay in the tenant store.
   `shared` observations require a valid counterparty grant and consent
   reference. `network_aggregate` observations require an active, unrevoked
   tenant opt-in for that family/scope; otherwise the observation is still
   stored privately but is not contributed.
6. **Schedule aggregation.** Aggregates are periodic or on-demand with a
   defined cutoff. Recompute from immutable observations; do not mutate raw
   rows to "fix" a bucket.
7. **Release.** Apply minimum aggregation, suppression/complement rules, epsilon
   budget, and query consistency checks. Write the release and audit log
   atomically enough that a consumer never sees a partial result.
8. **Audit.** Record the decision and result hash; retain according to policy.
   Do not log raw payloads, secrets, or unnecessary PII.

### 5.1 Idempotency keys

- The producer generates a key per logical observation and reuses it on every
  retry. A key generated per HTTP attempt will duplicate on timeout/retry.
- A suitable key is a UUIDv7 from the producer, or a deterministic hash of a
  semantic tuple: tenant, family, entity type/key, metric, period, observed
  time, value/band, source identity, and a sequence/revision if the source can
  emit the same fact more than once. Include the source identity so two
  legitimate submissions of the same fact are not silently merged unless the
  product explicitly wants cross-source dedupe.
- Server-side dedupe is the authority. Local queues may dedupe first, but a
  redelivered batch must still be safe.
- Duplicate responses should be idempotent and cheap: return the existing
  observation id/status, not a new event or count. Distinguish "duplicate
  submission" from "rejected" in the response.

Example observation (illustrative, no real data):

```json
{
  "family": "price_band",
  "entity_type": "category",
  "entity_key": "cat.fasteners",
  "metric": "price_minor_units",
  "price_minor_units": 125000,
  "currency": "EUR",
  "period_start": "2026-10-01",
  "period_end": "2026-12-31",
  "geo_region": "EU",
  "observed_at": "2026-12-18T09:15:00Z",
  "idempotency_key": "0193a1a2-7c3e-7b51-9a1e-2f6b0c9d4e11",
  "sharing_scope": "network_aggregate",
  "consent_ref": "consent/tenant-x/price_band/2026-12-18"
}
```

### 5.2 Cross-source, semantic, and cross-tenant dedupe

- **Same tenant, same fact, two identities** (CLI + agent, or two integrations):
  decide explicitly whether these are one observation or two. If the source can
  identify the logical fact, use a shared logical key and a `supersedes_id`/
  `duplicate_of` link; if not, treat them as separate contributions and let
  aggregation count both, with a documented duplicate-rate metric. Silent
  merging can hide real changes; silent double-counting can distort aggregates.
- **Same fact from different tenants:** never dedupe across tenants by default.
  Tenants are distinct data subjects in the privacy model; cross-tenant
  matching can leak information and create collusion/inference risks. If a
  shared-supplier price appears in multiple tenant records, those are separate
  observations from different contributors, not duplicate records.
- **Near-duplicates:** only within a defined window and only for display or
  quality metrics, with a `dedupe_cluster_id` and a documented rule. Do not use
  fuzzy matching to delete raw records; corrections are explicit.
- **Corrections/retractions:** a new observation/event with `supersedes_id` or
  a retraction event. Aggregates recompute. A retraction may remove a
  contribution from future aggregates; past releases remain historical and
  must be versioned/notified per policy. Hard deletes follow retention and
  erasure rules.
- **Replay/offline:** the local SQLite queue and the server both need dedupe.
  At-least-once delivery is assumed; the unique key makes effects idempotent.
  Ordering is not required for period buckets, but corrections need timestamps
  and a defined "latest wins by supersedes, not arrival" rule.
- **Poison/unknown schemas:** reject with a reason and a dead-letter path; do
  not guess values. Schema version increments are additive where possible;
  unknown required fields are a rejection under the current contract, with a
  migration plan.

---

## 6. Aggregation and privacy rules

### 6.1 Privacy unit, buckets, and minimum aggregation

- **Privacy unit.** Default: the tenant organization for demand/response/price
  data. For contacts or any person-level data: the person, and no network
  aggregation without explicit consent and legal basis. A tenant with many
  records is still one privacy unit for tenant-level inference; a person with
  many records is one privacy unit for person-level inference. Define which
  threat the control addresses.
- **Aggregation key.** Stable taxonomy keys plus region, period bucket, currency,
  unit/quantity band, and price band/freight basis. Never aggregate across
  incompatible units, currencies, or freight bases. Convert currency only with
  a recorded rate, source, timestamp, and explicit policy, or keep separate
  buckets. Mixed incoterms (e.g., FOB vs CIF) must not be pooled silently.
- **Minimum aggregation.** Illustrative defaults: at least 10 distinct tenants
  **and** 25 observations per cell for an `ok` release. A tenant may contribute
  multiple observations; the tenant count is the primary protection for
  tenant-level inference, and the record count protects against thin cells.
  These numbers are examples, not universal. Sensitive families or small
  markets may require higher `k`; the policy must state the threat model.
- **Primary and secondary suppression.** If a cell is below `k`, suppress the
  value. Primary suppression alone is not enough: publishing a total and all
  but one cell reveals the omitted cell. Use secondary/supplementary
  suppression, or publish only full tables/DP outputs with a consistent query
  set. Document the algorithm and test it against differencing.
- **Coarsening.** Prefer price bands over exact prices; region and period
  buckets; quantity bands; top-coding/outlier caps; round reported statistics
  to a sensible precision. Avoid publishing min/max for small cells; extremes
  can identify a record even when the count is acceptable.
- **Small-sample honesty.** Return `insufficient_data` when the window/family
  has too little data to be meaningful, and `suppressed` when a deliberate
  privacy rule withheld a value. Both mean "no value"; the reason and coarse
  counts (if policy allows) help the user understand. Never show zero for
  missing data, never interpolate, and never rank suppliers or options on a
  suppressed cell. If `n` itself is below the disclosure threshold, return a
  bucket such as `<10` rather than the exact count, or omit `n` entirely.
- **Coverage and representativeness.** Aggregates describe contributing
  tenants, not the whole market. Participation is self-selected; report
  coverage/unknowns and avoid language like "market price" unless the
  methodology justifies it. A large buyer's unique demand can still be
  identifiable from a cell even with many tenants if its contribution dominates;
  consider contribution caps and outlier suppression, and treat demand as
  more sensitive than a generic price band.

### 6.2 Differential privacy (where used)

Differential privacy is a formal property: a mechanism is approximately
`(ε, δ)`-differentially private if changing one individual's/tenant's
contribution cannot change the output distribution much (bounded by `ε`, with
`δ` a small failure probability for approximate DP). Pure `ε`-DP is the
stronger case. Roughly, lower `ε` means stronger protection — less influence
of one contribution on the output — at greater utility cost; `δ` is the small
probability that the formal guarantee fails. The definition depends on the
adjacency relation (what counts as one contribution) and the privacy unit, so
both must be specified.

Practical rules:

- **Bound contributions before choosing noise.** If one tenant can contribute
  many records or large values, sensitivity is unbounded and Laplace/Gaussian
  noise calibrated to "one record" is wrong. Cap each tenant's contribution per
  cell (for example, at most one count per tenant per cell, or a documented
  cap `C`), clip values to a range, and state the resulting sensitivity. Without
  caps, the noise scale is not defensible.
- **Count.** For a count with per-tenant cap `C` and sensitivity `Δ = C`,
  Laplace noise with scale `Δ/ε` (or a Gaussian for approximate DP) is a
  starting point. If each tenant contributes at most one record per cell,
  `Δ = 1`. For sums, sensitivity follows from the cap and the clipped value
  range; for means, a noisy ratio needs care (report sum and count with noise,
  or use a conservative bound, rather than dividing two noisy numbers and
  presenting the result as exact).
- **Median/quantiles.** A practical approach is a DP histogram over predefined
  price/quantity bins: cap per-tenant per-bin contributions, add calibrated
  noise to bin counts, compute a noisy cumulative distribution, and select a
  median bin. Release the bin, not an exact value. This preserves utility
  better than naively noisy percentiles.
- **Budget and composition.** Allocate epsilon per tenant, family, period, and
  release; keep a ledger. Sequential composition adds epsilon (approximately,
  for pure DP); advanced composition/`(ε, δ)` may be used where appropriate;
  parallel composition applies to disjoint partitions under the right
  assumptions. Exhausted budget means suppress or decline, not "spend more".
  Repeated queries can erode privacy even when each looks small; query budgets
  and consistency rules are part of the mechanism, not an afterthought.
- **Noise generation.** Use a CSPRNG/DRBG with a non-recoverable seed. A fixed
  seed is acceptable only for a deterministic mock/test fixture; it must be
  labeled non-production and never used for real releases.
- **What DP does not do.** It does not protect the aggregator's access to raw
  data (a release-only guarantee; secure aggregation or a trusted curator is
  needed for stronger trust assumptions), prevent false data from being
  included, stop inference from auxiliary information, or make a small,
  high-sensitivity cell safe by itself. It is not access control, not fraud
  prevention, and not a legal anonymity claim.
- **Practical stance.** Start with minimum aggregation, coarse buckets,
  suppression/complement rules, audit, and a clear opt-in model. Add DP only
  where the threat model, utility target, and legal/privacy review justify it,
  with a documented epsilon, sensitivity analysis, composition ledger, and
  independent review. Do not present suppression as DP, and do not present any
  epsilon as universally "safe".

### 6.3 Release rules, query budgeting, and differencing

- Every release passes: authentication/scope, consent/opt-in, minimum
  aggregation, suppression/complement, epsilon budget, freshness/methodology
  version, and response-shape checks.
- Query budgets: per requester identity and per tenant/contributor, with rate
  limits and a maximum number of overlapping/nested queries. A cached release
  can be served repeatedly as the same output; caching is not new noise, but
  every request is still logged and subject to policy.
- Prevent differencing: block or budget queries whose results could be
  subtracted to isolate a suppressed cell; enforce consistent bucket sets;
  prefer precomputed stable releases over ad-hoc slices; and treat
  "give me the total minus this category" as a query that must pass the same
  minimum-aggregation check on the implied cell.
- No raw/tenant-level queries through the agent interface. A tenant may query
  its own tenant-scoped data through a separate, explicit scope; that is not
  the network aggregate and must not be mixed into a shared release.
- Response shape: value or band, `n` or coarse bucket, suppression flag/reason,
  epsilon used, as-of, methodology/version, privacy unit, and limitations.
  Omit tenant identifiers, exact supplier names, and finer timestamps than the
  bucket unless a licensed/attributed scope explicitly allows them.
- Caching/freshness: define TTL and recompute policy. Stale data is labeled
  stale; a release is not reinterpreted silently when methodology changes.
- Kill switch and incident response: stop new releases, preserve audit, notify
  affected tenants/consumers per policy, and review whether a release must be
  withdrawn.

### 6.4 Price-band specifics

- Store price in integer minor units plus currency; report bands in the same
  currency. Never mix currencies without a recorded FX rate and disclosure.
- Define the price basis (unit, quantity band, incoterm/freight basis, tax
  treatment) as part of the bucket. A price without its basis is not comparable.
- Publish bands and medians with counts; avoid exact min/max and rare-value
  buckets. If a band is narrow enough to match one contributor's known price,
  widen it or suppress.
- Price history is period-bucketing. Do not reconstruct a tenant's price
  trajectory from aggregate releases; limit overlapping period queries and
  apply budget/consistency rules.
- A price band is not an offer, quote, or forecast. It does not establish
  market-clearing price, availability, or quality.

### 6.5 Invariants

1. Private observations never enter a network aggregate without an active,
   scoped, revocable opt-in/consent.
2. No API/agent response returns raw observations or tenant identifiers by
   default.
3. Every cell meeting a release passes minimum aggregation and suppression
   checks, including complementary checks.
4. Epsilon ledger is authoritative; budget exhaustion suppresses rather than
   raises limits.
5. Aggregates are derived from immutable observations; corrections are new
   events/supersedes links.
6. Ingestion is idempotent under retry/redelivery/concurrency; duplicates do
   not double-count.
7. Every release carries provenance, scope, `n`/bucket, epsilon where used,
   as-of, methodology/version, and limitations.
8. Missing data is unknown, not zero; small samples are not ranked or scored.
9. Audit is append-only and contains no secrets or unnecessary PII.
10. A kill switch can stop new releases without breaking local/offline operation.
11. No claim of anonymity, production readiness, or legal compliance without a
    separate review.

---

## 7. Agent-facing query protocol

Design (no tools exist today):

- `intel.query` — read-only, scoped. Takes a query object (below), returns a
  release envelope or a suppression/insufficient/denied response. It must not
  accept a raw-row flag, a tenant-id return flag, or an "include exact values"
  override.
- `intel.coverage` — returns what buckets/periods exist and their coarse
  status, without values, so an agent can choose a viable query. Coverage
  counts themselves must respect minimum disclosure.
- `intel.policy` / `intel.contribute` — for a tenant agent: check its opt-in
  scope and submit observations. Contribution is tenant-scoped and private by
  default; network contribution requires the tenant's opt-in, not the agent's.
  A consumer agent cannot contribute on someone else's behalf without the
  tenant's authorization.

Query object sketch:

```json
{
  "query_id": "q-20261218-0001",
  "scope": "network_aggregate",
  "family": "price_band",
  "metric": "price_band",
  "entity_type": "category",
  "entity_key": "cat.fasteners",
  "geo_region": "EU",
  "period": { "start": "2026-10-01", "end": "2026-12-31" },
  "filters": { "currency": "EUR" },
  "constraints": {
    "min_tenants": 10,
    "min_records": 25,
    "max_precision": "band",
    "epsilon_budget": 0.5
  }
}
```

Response envelope sketch:

```json
{
  "query_id": "q-20261218-0001",
  "status": "ok",
  "scope": "network_aggregate",
  "bucket": {
    "entity_type": "category",
    "entity_key": "cat.fasteners",
    "geo_region": "EU",
    "period": "2026-Q4",
    "currency": "EUR"
  },
  "result": {
    "median_band": { "low_minor_units": 120000, "high_minor_units": 130000, "currency": "EUR" },
    "iqr_band": { "low_minor_units": 110000, "high_minor_units": 150000, "currency": "EUR" }
  },
  "n_tenants": 14,
  "n_records": 132,
  "suppressed": false,
  "epsilon_used": 0.35,
  "as_of": "2026-12-18T09:00:00Z",
  "methodology_version": "p10-agg-0.1",
  "privacy": { "unit": "tenant", "mechanism": "min_aggregation+suppression", "noise": "none" },
  "limitations": [
    "Contributing tenants only; not market-wide.",
    "A band is not a quote, offer, or forecast.",
    "No supplier identities."
  ]
}
```

Suppressed response sketch:

```json
{
  "query_id": "q-20261218-0002",
  "status": "suppressed",
  "reason": "n_tenants_below_min",
  "thresholds": { "min_tenants": 10, "min_records": 25 },
  "n_tenants_bucket": "<10",
  "n_records_bucket": "25-49",
  "value": null,
  "epsilon_used": 0,
  "as_of": "2026-12-18T09:00:00Z",
  "methodology_version": "p10-agg-0.1",
  "limitations": [
    "No value released to protect contributing tenants.",
    "A coarser query or longer window may still be insufficient."
  ]
}
```

Agent behavior rules:

- Render only what the release contains. If `status` is not `ok`, say it was
  suppressed/insufficient and why; do not guess a value or infer one from a
  neighboring cell.
- Do not rank suppliers, assert a market price, or present a band as a quote.
  Aggregates have no supplier identities and no contractual force.
- If the user asks for raw/tenant-level data, refuse through the aggregate
  interface; explain the separate tenant-scoped path if the user owns the data.
  Do not satisfy a raw-data request by widening a bucket or subtracting cells.
- If a query fails (`budget_exhausted`, `scope_denied`, `stale`, `invalid_query`),
  report the error class and a legitimate next step (coarser bucket, different
  period, authorized scope), not a workaround.
- Cache only within policy and label freshness. Do not let a cached response
  leak across scopes/tenants.
- Log the query and result decision for audit; never log secrets or unnecessary
  PII.
- Error classes: `ok`, `suppressed`, `insufficient_data`, `budget_exhausted`,
  `scope_denied`, `not_found`, `stale`, `invalid_query`.

---

## 8. Worked mock example (synthetic data only)

The following is a design illustration with fabricated numbers. It is not real
market data and must not be presented as such.

| Bucket | Family / metric | Tenants | Records | Status | Result |
|---|---|---:|---:|---|---|
| `cat.fasteners` / EU / Q4 2026 / EUR | price_band | 14 | 132 | ok | median band EUR 1,200–1,300; IQR EUR 1,100–1,500 |
| `cat.packaging_film` / EU / Q4 2026 | demand_qty | 12 | 88 | ok | median 5,000 units; IQR 3,000–9,000 |
| `cat.machined_brackets` / US / Q4 2026 | response_minutes | 6 | 40 | suppressed | no value; `n_tenants < 10` |
| `cat.machined_brackets` / EU / Q4 2026 / USD | price_band | 11 | 18 | insufficient_data | no value; `n_records < 25` |

Query 1 (industrial fasteners, EU, price band) returns the first `ok` envelope
above: 14 tenants, 132 records, median EUR 1,200–1,300, epsilon used 0.35 of
an illustrative 0.50 per-tenant/family/period budget.

Query 2 (machined brackets, US, response time) returns the suppressed envelope
above: no value, `n_tenants_bucket: "<10"`, epsilon used 0. A correct agent
response is:

> For industrial fasteners in the EU in Q4 2026, the mock aggregate shows a
> median price band of EUR 1,200–1,300 (IQR EUR 1,100–1,500), from 14
> contributing tenants and 132 observations. That is a participating-tenant
> band, not a quote and not market-wide. For machined brackets in the US, the
> query was suppressed because fewer than 10 tenants contributed, so no value
> is released. I can't rank suppliers or give a price from that. A coarser
> query (all regions or a longer window) may still be insufficient.

What the agent must not say: "the market price is EUR 1,250", "supplier X is
the cheapest", "six suppliers responded" as a meaningful count, or anything
about the identity of contributors. It also must not turn the suppressed cell
into a zero or a guess.

Aggregation pseudocode (illustrative):

```text
for each bucket (entity, geo, period, currency, metric, price_band):
    rows = observations matching bucket and contributing opt-in
    n_tenants = distinct tenant_id
    n_records = count(rows)
    if n_tenants < MIN_TENANTS or n_records < MIN_RECORDS:
        status = "suppressed" or "insufficient_data" per policy
        stats = null
        continue
    # Optional DP path: cap per-tenant contributions, clip values,
    # calibrate noise to sensitivity, add, round, and re-check status.
    # Never release a cell that was suppressed before noise.
    stats = compute_median_quantiles(rows)  # or DP histogram path
    status = "ok"
```

The pseudocode is intentionally not a full implementation: it omits DP
calibration, secondary suppression, budget ledger updates, and audit. Those are
required before any real release.

---

## 9. Mock prototype (agent example)

`agents/examples/phase10-intelligence/` contains a self-contained prompt-level
example:

- `agent.json` — manifest for `rawmate/phase10-intelligence`, buyer side, mock
  provider, only built-in tools (`echo`, `uuid`), no permissions, no emitted
  events. It declares an `intel_result` output shape.
- `system_prompt.md` — the mock broker fixture (synthetic cells, including one
  suppressed and one insufficient), the query/response format, and hard rules:
  label data MOCK, never invent, never return raw/tenant-level data, never rank
  on suppressed cells, and state limitations.

Run with the offline mock provider (zero keys), e.g. a `rawmate.toml` containing:

```toml
[model]
default_provider = "mock"
default_model = "mock-1"

[providers.mock]
kind = "mock"
```

```sh
rawmate run --agent agents/examples/phase10-intelligence/agent.json \
  "Using the mock fixture, answer: what price bands are available for industrial fasteners in the EU in Q4 2026, and why can't you give machined brackets in the US?"
```

What it demonstrates: the distinction between an aggregate release and a
suppressed/insufficient result; the need to report `n`/scope/methodology and
limitations; refusal of raw/tenant-level data; and the fact that a price band
is not a quote. With the `mock` provider the runtime may simply echo the
prompt; this is a prompt-level mock, not a generated answer or a live broker.
It does not demonstrate real aggregation, DP calibration, dedupe, authorization
enforcement, persistence, or production readiness. Do not treat its output as
business data.

---

## 10. Threats, failure modes, and limitations

| Threat / failure | Why it matters | Mitigation | Residual risk |
|---|---|---|---|
| Small-cell disclosure / differencing | Publishing one cell or a total lets a user subtract it | Minimum `k`, primary+secondary suppression, query budgets/consistency, precomputed releases | Differencing across time/versions or auxiliary data; residual risk |
| Membership inference | A contributor knows their own data and tests inclusion | DP with bounded contributions, k-aggregation, query limits | DP assumptions/budget; strong auxiliary data; epsilon choice |
| Reconstruction | Many releases combine to recover raw values | Budget ledger, consistent releases, DP, limiting overlapping slices | Not fully solvable; requires governance and review |
| Malicious/falsified contributions | Inflated demand, fake prices, sybil tenants | Validation, caps, anomaly review, reputation/contracts, audit | DP does not make data true; bad data can still bias aggregates |
| Collusion | Two tenants query jointly to isolate a third | Privacy unit, k, query budgets, trusted aggregation/secure aggregation where needed | Complex; may require stronger trust assumptions |
| Coverage bias | Participating tenants are not representative | Report coverage/unknowns; avoid "market" language; pilot evaluation | Cannot fix non-participation; sampling bias remains |
| Data-quality errors | Units, currencies, freight bases, time skew, revisions | Canonicalization, schema checks, basis in bucket, correction/supersede | Garbage in; metrics may be wrong despite valid privacy controls |
| Budget exhaustion | Too many queries/releases suppress utility | Budget ledger, rate limits, caching, prioritized queries | Legitimate queries may be denied; UX tradeoff |
| Schema/taxonomy drift | Old buckets don't reconcile; free text leaks identity | Versioned schemas/taxonomy, migrations, stable keys, reject unknown | Migration complexity; historical comparability |
| Legal/privacy gaps | Consent, purpose limitation, retention, cross-border, erasure | Legal review, DPIA, scoped consent, retention/erasure policy, audit | Jurisdiction-specific; not legal advice |
| Operational/stale | Partial outages, stale aggregates, cache leaks | Freshness labels, fail closed, scope-checked caches, kill switch | Availability vs privacy tradeoff |

Honest limitations of this design: epsilon and `k` are policy/risk choices, not
technical constants; suppression is not a formal privacy guarantee; DP does not
protect data the aggregator can see; aggregates can be stale or biased; and no
scheme eliminates a determined adversary with rich auxiliary information. The
design should be piloted and reviewed, not deployed on assertion.

---

## 11. Governance, rollout, and acceptance (not started)

Suggested sequence, each a separate reviewable increment with tests; none changes
the existing runtime until explicitly approved:

- **10a — Schema, taxonomy, consent/scope model, private ingestion + dedupe.**
  No aggregation or network sharing. Validate idempotency, rejection, retention,
  and audit.
- **10b — Aggregate computation + minimum aggregation/suppression + audit.**
  No DP initially; synthetic and consented fixtures; suppression/differencing
  tests.
- **10c — Optional DP path:** sensitivity/caps, noise calibration, budget ledger,
  composition, independent review; utility vs leakage evaluation.
- **10d — Agent query protocol:** scoped read-only tools, coverage, error
  classes, caching/rate limits, audit, red-team tests for raw leakage.
- **10e — Governance/legal review, consented pilot, public claims review.**

Acceptance for any real implementation includes: duplicate/retry/concurrent
ingestion tests; suppression and complementary-suppression tests; budget ledger
and exhaustion tests; scope/consent denial tests; query response schema tests;
a red-team check that no raw/tenant identifier leaks; offline operation; DP
noise calibration tests (with fixed mock seeds only); differential testing of
the protected path against a naive aggregate; methodology/version and
as-of behavior; revocation/erasure tests; and a documented privacy/legal review.
A pilot should measure query success, utility error versus a naive aggregate,
suppression rate, budget exhaustion, incidents, and consent coverage. Phase 10
is not production-ready until those gates pass, a rollout/backup plan exists,
and the claims in any user-facing material are reviewed.

---

## 12. Open questions

1. Privacy unit and legal basis: tenant organization vs person; how demand
   data from a unique buyer is protected; who is the data controller/processor
   in the network.
2. Who operates the broker, and what trust/access model separates aggregation
   from raw storage? Secure aggregation vs trusted curator vs local aggregation?
3. Is DP required from the start, or is minimum aggregation + suppression the
   pilot? Who approves epsilon, and how is composition/budget governed?
4. Taxonomy ownership and granularity: who maintains category/spec/region keys,
   and how are new entities/versioned without breaking historical aggregates?
5. Price basis and bands: which incoterms/quantity bands/currencies are in
   scope; who defines bands; how are outliers and freight/tax treated?
6. Retention and erasure: how long raw observations and releases persist; what
   happens on erasure/revocation; can a DP release be withdrawn or recomputed?
7. Attribution/licensing: when, if ever, is supplier/tenant attribution
   permitted; how does it interact with the contribution review queue?
8. Query economics: who pays for computation/noise/bandwidth; rate limits; how
   to avoid free-riding or budget laundering.
9. Agent behavior: should aggregates feed matching/ranking? If so, what
   fairness/manipulation review is required, and how is a band kept distinct
   from a quote?
10. Cross-border/data residency and sector-specific rules; what legal review is
    required before any public or partner-shared release?
11. Supplier-side participation: will suppliers contribute price data, and what
    incentives/contracts are needed? Does demand aggregation reveal buyer
    identities in thin cells?
12. How to evaluate success: utility, leakage/incidents, suppression rate,
    coverage, and user trust; what would make the pilot fail?

---

## 13. Relationships

- [`docs/EVENT_SPECIFICATION.md`](EVENT_SPECIFICATION.md) — envelope, visibility,
  inferred/public rules, ingestion contract. Phase 10 contributions should reuse
  these rather than invent a second event path.
- [`docs/DATA_MODEL.md`](DATA_MODEL.md) — canonical entities; demand/response/
  price data are new tenant-scoped records, not a duplicate of the directory.
- [`SECURITY_AND_PRIVACY.md`](SECURITY_AND_PRIVACY.md) — controls and pre-launch
  checklist; privacy/legal review must reconcile with this doc.
- [`ROADMAP.md`](../ROADMAP.md) — Phase 10 is listed as not started; this doc
  does not change that status.
- [`docs/PHASE9_ORDERS.md`](PHASE9_ORDERS.md) — the prior design-only phase doc;
  same pattern: target design + mock example, no runtime changes.
- [`agents/examples/`](../agents/examples/) — the mock prototype lives alongside
  the existing example agents.
