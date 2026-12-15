# DATA_MODEL.md — Canonical model vs what exists

Phase 0 deliverable. Maps the spec's Part-8 canonical model onto the real
stores, identifies what's missing, and recommends where each entity lives.
**Core principle: do not duplicate the directory.** D1 stays the read model for
company discovery; Supabase Postgres holds transactional/agent-network data.

---

## 1. Store inventory (verified)

| Store | Contents | Access pattern |
|---|---|---|
| **D1 `rawmate-directory`** | Global directory (`companies`, `companies_fts`, `filter_counts`, `profiles`, `pools`, `meta`, `catalogue_*`) ~667k rows; US directory (`us_companies`, `us_companies_fts`, `us_filter_counts`, `us_profiles`, `us_pools`, `us_meta`) 613,153 rows | Read-only at runtime; rebuilt offline via seed scripts |
| **KV `DIRECTORY_SNAPSHOT`** | Gzipped global-directory snapshot (fallback + local dev) | Read-only |
| **Supabase Postgres** | Auth (`auth.users`), `users` (role), payments (`payment_orders`, `payment_transactions`, `payment_webhook_events`, `payment_refunds`), wallet (`wallets`, `wallet_transactions` + RPCs), `enrichment_jobs`, `treg_usage`, `notifications`, embeddings (`product_embeddings`, `supplier_icp_embeddings`, listing embeddings — pgvector), and the pending agent-infra tables | RLS + service-role writes |
| **Local files (`storage/`, `data/`)** | 13.18M-row US source dataset, 639k page payloads, seed SQL, snapshots | Offline pipeline only, never deployed |

---

## 2. Entity mapping

### 2.1 Company identity — MOSTLY EXISTS (as read model)

| Spec entity | Today | Gap |
|---|---|---|
| `companies` | `us_companies` (US, rich) + `companies` (global) — name, domain/website, city/state/country, vertical/type, description, sources[], tier | Two heterogeneous tables; no single canonical ID across them. `us_companies.key` vs `companies.id/slug` — overlap un-reconciled. |
| `company_domains` | `us_companies.domain` (single) + `website` | No domain→company alias table; dedupe by domain is implicit |
| `company_locations` | city/state/country columns only | No multi-location/branch model |
| `company_industries` | `vertical` / `categories[]` / `naics[]` | NAICS only on US rows; no industry taxonomy table |
| `company_sources` | `sources[]` JSON array on us_companies; `source` string on companies | Provenance is a label list, not per-field provenance |
| `company_verifications` | `verified` boolean + `rating*` on global; nothing on US | No verification records/events |
| `company_aliases` / relationships | none | Parent/subsidiary/branch unsupported |

**Recommendation:** the directory tables ARE the company read model. Add a thin
canonical layer in Postgres **only for entities agents create or correct**
(contributions, claims, verified overlays) that references directory keys —
not a duplicate 613k-row copy. A `company_identities` table mapping
`(source, source_key) → canonical_key` is the cheap first step when US+global
overlap matters.

### 2.2 People & contacts — PARTIAL, embedded in jobs

| Spec entity | Today | Gap |
|---|---|---|
| `people` | `enrichment_jobs.decision_makers` JSONB (name, title, linkedin, email, status, confidence, score) | Not queryable relationally; per-job copies, no person entity |
| `contact_points` | same JSONB (email + status, phone) | No verification history table; `EmailStatus` enum exists in code |
| `contact_permissions` / suppression | **nothing** | Needed before any outbound agent ships (CAN-SPAM/GDPR) |
| `contact_sources` | `source` string per DM | No per-field provenance |

**Recommendation:** Phase 3 adds `people`, `contact_points`,
`contact_verifications`, `contact_suppressions` in Postgres, populated lazily
from enrichment results (upsert on job completion). Directory stays email-free
per the contact-data policy; enrichment remains the only PII surface.

### 2.3 Products — WEAK

| Spec entity | Today | Gap |
|---|---|---|
| `products` | string arrays on directory rows; `catalogue_products` (claimed suppliers only, with payload JSON); `product_embeddings` | No canonical product entity; no specs/variants/brands/synonyms tables |
| `product_specifications` | inside catalogue payload JSON | Unstructured |

**Recommendation:** `products` + `product_specifications` + `product_synonyms`
in Postgres, seeded from catalogue products and contributions. Matching engine
(Phase 7) needs this; don't build it before then.

### 2.4 Suppliers — EXISTS as directory rows

`supplier_*` spec entities map onto directory rows + `catalogue_*` tables +
future contributions (`moq`, `capacity`, `certifications` as field_paths).
`supplier_products`/`supplier_capabilities` ≈ catalogue join tables already.
Keep supplier attributes as contribution fields until volume justifies columns.

### 2.5 Demand intelligence — DOES NOT EXIST (deleted in pivot)

`demand_records`, `demand_products`, RFQs, quotations — all deleted 2026-12-05.
Rebuild in Phase 8 as new tenant-scoped tables with `inferred` flag
(see EVENT_SPECIFICATION §4). **Never** store model hypotheses as confirmed
demand.

### 2.6 Commercial intelligence — DOES NOT EXIST

Same as demand — rebuild Phase 8/9. Existing payments tables are billing
events, not commercial workflow records; keep them separate.

---

## 3. Agent-network tables (pending migration — verified)

`supabase/migrations/20261214_agent_infrastructure.sql` (UNAPPLIED):

- `agents` — registry: archetype, side, capabilities JSONB, config, status,
  last_seen_at. **Missing vs spec:** no manifest URI/hash, no permissions
  field distinct from capabilities, no `developer`/`license` fields (custom
  agents need these for the ecosystem).
- `api_tokens` — rmt_ tokens: scopes[], plan, daily_quota, agent_id FK,
  expiry/revocation.
- `api_usage` — append-only metering (token/user/agent, endpoint, units,
  status, request_id).
- `agent_runs` — hosted runner telemetry (input/output/steps/tokens/cost).
- `intelligence_contributions` + `contribution_events` — pending-review
  write path with dedupe_key, license_scope, confidence, evidence.

### Proposed additions (Phase 2–3 migrations)

```sql
installations        -- id, user_id/tenant_id, name, platform, pubkey?,
                     --   last_seen_at, revoked_at, created_at
                     --   (install tokens = scoped api_tokens with
                     --    agent_id NULL + installation_id; or separate
                     --    install_tokens table — decide in Phase 2)
network_events       -- canonical event store (EVENT_SPECIFICATION §2):
                     --   event_id uuid, idempotency_key, tenant_id,
                     --   installation_id, agent_id, event_type,
                     --   entity_type/entity_id, schema_version,
                     --   payload jsonb, provenance jsonb,
                     --   visibility, license_scope, consent_reference,
                     --   occurred_at, created_at
                     --   UNIQUE(installation_id, idempotency_key)
                     --   INDEX(tenant_id, created_at), (entity_type, entity_id)
events_dlq           -- rejected/poison events for replay (or reuse
                     --   contribution_events pattern)
people / contact_points / contact_verifications / contact_suppressions
product_intelligence -- products, product_specifications, product_synonyms
company_identities   -- (source, source_key) → canonical_key mapping
demand_records ...   -- Phase 8, tenant-scoped
```

RLS pattern stays: owner-read via `auth.uid()`, all agent/network writes via
service role after token auth (tokens aren't Supabase sessions — enforcement
is in route code, same as `/api/v1` today).

---

## 4. Key design decisions to confirm

1. **Postgres vs D1 for canonical entities.** Spec floats PostgreSQL +
   pgvector. Reality: directory reads are D1; transactional/agent data is
   already Supabase Postgres. **Proposal: stay on Supabase Postgres** — it IS
   the existing backend, pgvector already enabled (embeddings live there).
   No new database. Document as the Phase-0 answer to "is PostgreSQL
   necessary": yes for agent-network data, and it's already provisioned.
2. **Events vs contributions.** Two options: (a) `network_events` canonical +
   contributions as review projection; (b) extend `intelligence_contributions`
   into the event store. Recommend (a) — contributions have review workflow
   semantics that don't fit high-volume telemetry.
3. **US vs global directory unification.** `/api/v1` currently reads global
   `companies`; hosted agent tools read `us_companies`. Agents need ONE search
   surface. Proposal: v1 API searches both (merged ranking) or exposes
   `dataset=us|global` param — decide before Phase 6.
4. **Tenant model.** `tenant_id` = `users.id` today. Multi-user companies/orgs
   aren't modeled — fine for Phase 2; revisit when teams arrive.
