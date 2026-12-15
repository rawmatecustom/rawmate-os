# CURRENT_STATE.md — RawMate repository & production audit

Phase 0 deliverable. Everything below was verified against the working tree on
2026-12-15. Line references are approximate; the tree is dirty (see §0).

---

## 0. Git / release state — READ FIRST

- **The entire product pivot is uncommitted.** `git status` shows ~555 changed
  paths: the 2026-12-05 data-product pivot (deletion of all procurement code),
  the `/us` directory, payments (Stripe + wallet + bundles), the agent
  infrastructure, and `rust/` — all uncommitted on top of `cbcb6c8`.
- `rust/` is **untracked**, its workspace is `license = "UNLICENSED"`.
- Repo is **private**: `github.com/rawmatecustom/Procurement-MVP`. No LICENSE,
  `package.json` has `"private": true` and no license field. README is stale
  (describes the deleted procurement product).
- **`supabase/migrations/20261214_agent_infrastructure.sql` is NOT applied** —
  every `/api/agents*`, `/api/developers/keys`, `/api/v1`, and api_tokens auth
  path fails closed (503 `agent_infrastructure_not_enabled` / 401) in production.
- Local toolchain present: `cargo 1.100.1`, `rustc 1.100.1`.

**Recommendation:** commit the working tree (in reviewable slices) before any
new work. This is the single biggest operational risk right now.

---

## 1. What RawMate is today

A **data + email-enrichment product**, not procurement. The Dec-5 pivot deleted
all RFQ/quote/order/portal code. What remains:

- **Public supplier directory** — global directory (`/suppliers`,
  `/suppliers/[slug]`, `/catalogue/*`, taxonomy pages) + US directory
  (`/us`, `/us/company/[key]`, `/us/v/[vertical](/[state])`).
- **Paid enrichment** — `/enrich` → `EnrichExperience` → SSE
  `POST /api/enrich`, gated on a paid `enrichment_company`/`enrichment_bundle`
  order. Prices: $5 / ₹199 single; bundles 2–25 companies tiered
  ($4.75→$3.70, ₹189→₹149/unit); wallet top-ups $5–$500 / ₹100–₹10,000.
- **Payments** — Cashfree (INR) + Stripe (USD, raw-fetch client, no SDK),
  multi-currency prepaid wallet via `wallet_debit`/`wallet_credit` RPCs.
- **Agent surface (new, partially live)** — hosted persona agents at `/agents`,
  `rmt_` API tokens, `/api/v1` REST, MCP endpoint, `/developers` portal pages.

## 2. Stack & hosting

| Layer | Tech |
|---|---|
| Frontend | Next.js 16 (App Router), React 19, Tailwind, Radix, TS |
| Host | Cloudflare Workers via OpenNext (`wrangler.jsonc`, worker `rawmate`, routes `www.rawmatecustom.com` + apex redirect) |
| Directory DB | Cloudflare D1 `rawmate-directory` (binding `DB`) — two datasets: global `companies*` tables (~667k) and `us_*` tables (613,153 rows seeded 2026-12-09, ~1.37 GB) |
| Snapshot fallback | `DIRECTORY_SNAPSHOT` KV (gzipped JSON, split parts) + bundled `data/directory-snapshot.json.gz`; `NEXT_INC_CACHE_KV` for ISR |
| Control-plane DB | Supabase Postgres — auth, users, payments, wallet, enrichment jobs, agent infra |
| Analytics | Cloudflare Analytics Engine (`rawmate_events`), GA4, GSC |
| Search | D1 FTS5 (BM25) for directory; Supabase pgvector for semantic search |
| Email | nodemailer SMTP (outreach templates remain in `lib/email/`) |

## 3. Directory data architecture (verified)

Two parallel directory datasets, both D1-primary with different fallbacks:

**Global directory** (`lib/directory/`):
- D1 tables: `companies` (id, slug, name, type, location, country/state/city,
  website, phone, email, verified, rating, categories/products JSON + FTS text
  columns), `companies_fts` (FTS5, BM25 weights 10/3/3/2), `filter_counts`,
  `profiles`, `pools`, `meta` (facets blob, chunked), `catalogue_*` (claimed
  suppliers/products/trust/pricing/capabilities).
- Fallback: KV snapshot → bundled `data/directory-snapshot.json.gz` →
  `DirectoryIndex` in-memory. `getDirectoryDb()` returns null without binding
  (dev/build/tests) with a 60 s failure cooldown (`noteD1Failure`).

**US directory** (`lib/usDirectory/`, `db/d1/us-suppliers-schema.sql`):
- `us_companies` (key, name, website/domain, city/state, entity_type,
  business_type, vertical, description, emails/phones/products/categories/naics
  JSON, tier 1|2, is_product_seller, sources), `us_companies_fts`,
  `us_filter_counts` (exact totals per vertical×state×tier), `us_profiles`,
  `us_pools`, `us_meta`.
- **D1-only — no snapshot fallback.** `/us` routes are `force-dynamic`.
- Quality gates live in the seed: `unknown`/`other` verticals excluded from
  facets; vertical×state profiles only at ≥10 entries; sitemap announces only
  tier-2 company pages (423,483 URLs across `usdir-1..10.xml`).
- Source data: `storage/us-suppliers/` — 13.18M suppliers (6 SOS registries +
  SAM.gov), 639k rich page payloads, 232k deep site-data records. LLM
  name-cleaner and domain-guessing jobs were running locally (state per
  STATUS.md; not re-verified).

**Sitemaps**: `lib/sitemap/build.ts` + `usSeed.ts` (parses `data/d1-us/*.sql`
to announce exactly the gated routes). 17 children, ~400k+ URLs total — flagged
in the 2026-12-15 audit as a possible contributor to Google's refusal to index.

## 4. Enrichment pipeline (verified)

`lib/treg/enrichment.ts` — 4-endpoint waterfall via `lib/treg/client.ts`:

1. `treg.companies.enrich` → profile + LinkedIn URL
2. `blitzapi.people.employee-finder` → decision-makers (needs LinkedIn URL)
3. `treg.people.email.find` → work emails (routed; misses free)
4. `treg.people.email.verify` → deliverability

Controls: 48 h job cache, $0.50/job ceiling (`ENRICHMENT_JOB_CEILING_USD`),
$1 min treg balance for paid jobs, $2/user/day spend cap
(`TREG_USER_DAILY_SPEND_CAP_USD`), `treg_usage` ledger per call, idempotency
keys, scraper fallback (disabled for paid jobs). Every call carries
`X-Treg-Meta` customer/feature/workspace attribution.

**Known-fixed bug worth remembering:** employee-finder rejected snake_case
title filters — every paid job before 2026-12-10 returned zero decision-makers.

## 5. Payments & billing (verified)

- `lib/payments/paymentService.ts` orchestrates: `createPaymentOrder` →
  provider checkout (Cashfree INR / Stripe USD) or wallet debit → webhook or
  `/api/payments/verify` → `markOrderPaidAndFulfil` (atomic, idempotent) →
  `fulfilEnrichment` (1 `enrichment_jobs` row per company for bundles) →
  async pipeline → receipt email.
- Idempotency: webhook `idempotency_key` unique, `cf_payment_id` unique,
  `(payment_order_id, company_name)` unique on jobs, atomic status transitions,
  treg call idempotency keys.
- Wallet: `wallets` (user×currency) + `wallet_transactions` ledger via RPCs;
  auto-refund to wallet on total job failure.
- Refunds: Cashfree-only, admin-initiated (`/api/payments/refund`).
- Tables: `payment_orders`, `payment_transactions`, `payment_webhook_events`,
  `payment_refunds`, `wallets`, `wallet_transactions`, `enrichment_jobs`,
  `treg_usage` — all Supabase, RLS'd.

## 6. Agent infrastructure (built, NOT deployed-enabled)

Built 2026-12-14/15, migration pending:

- **DB (migration pending):** `agents`, `api_tokens`, `api_usage`,
  `agent_runs`, `intelligence_contributions`, `contribution_events` — RLS
  owner-read, service-role writes.
- **Archetypes** (`lib/agents/archetypes.ts`): 11 personas — buyer:
  discovery/enrichment/research (live) + outreach/negotiation/procurement
  (`pending_workflow`); supplier mirror: discovery/enrichment/catalogue (live)
  + outreach/negotiation (pending). Each declares scopes + capabilities.
- **Runner** (`lib/agents/runner.ts`): hosted tool-loop, max 6 rounds, persists
  `agent_runs` (status, steps, tokens). Uses **platform LLM keys**
  (GROQ/OPENCODE via `lib/agents/llm.ts`) — RawMate pays inference.
- **Tools** (`lib/agents/tools.ts`): `search_directory`, `get_company` (D1
  reads, emails as counts only), `get_archetype_info`, `submit_contribution`.
- **API:** `GET/POST /api/agents`, `GET/PATCH/DELETE /api/agents/[id]`,
  `POST/GET /api/agents/[id]/keys` (scope-clamped mint), `POST/GET
  /api/agents/[id]/runs`, `GET /api/agents/runs/[runId]`,
  `GET /api/agents/archetypes`.
- **`/agents` page**: 1,818-line persona catalog + chat UI. **Not linked in
  SiteHeader/SiteFooter** — reachable only by direct URL.
- **REST v1**: `GET /api/v1` index, `GET /api/v1/companies` (directory:read,
  metered), `GET /api/v1/companies/[slug]` — reads the *global* directory via
  `getExternalListings`, not the US D1 set.
- **MCP** (`app/api/mcp/route.ts`): JSON-RPC; accepts api_tokens (scope-gated
  per tool: search_directory→directory:read, get_company→company:read,
  submit_intelligence_contribution→contribute:write) + legacy mcp_tokens +
  MCP_API_KEY; meters `api_usage`; codes -32004/-32005.
- **Developers**: `/developers` + `/developers/quickstart` pages (built
  2026-12-15, pending deploy); key CRUD at `/api/developers/keys`.

## 7. Auth

Supabase Auth (email/password + magic link). `users` table carries `role`
(buyer/supplier/admin — enum still procurement-flavored). Session clients:
`lib/supabase/server.ts` (RLS), `service.ts` (service-role). `middleware.ts`
present. `/api/auth/set-session` exists.

## 8. Tests & CI

- Vitest: ~1,284 tests / 89 files (per STATUS.md; unverified this session).
- Playwright e2e config present. CI (`.github/workflows/ci.yml`): lint, tsc,
  vitest, `npm run build` on push/PR to main/develop. **No Rust job yet.**
- `rust/` workspace: `rawmate-core` (pricing rules port, tested) +
  `rawmate-web` (Axum+Maud preview on :3001, JSON pricing endpoints). Explicitly
  NOT production-connected; migration ledger in `rust/RUST_REBUILD.md`.

## 9. Known production issues (from STATUS.md, 2026-12-15 audit)

- Google has effectively dropped the site: clicks 553→10, impressions
  152k→1.8k; only `/` indexed; `/us`, `/enrich`, everything else "URL is
  unknown to Google". ~400k-URL sitemap suspected contributor.
- GA4 inflated by bot traffic (~2.4M req/4d on Cloudflare; headless Chrome
  fleet; ShapBot/Reflectionbot/AhrefsBot etc.). AI crawlers found the site;
  Googlebot ~70 req/day mostly robots.txt.
- Recommended-not-done: GSC manual actions check, sitemap resubmit, WAF rules,
  GA4 bot filtering.

## 10. What exists vs what the spec needs — gap summary

| Spec need | Status |
|---|---|
| Local Rust agent runtime + CLI + BYOK | **Nothing** — biggest build |
| Agent manifest contract | Partial: TS `AgentArchetype` is the seed concept |
| Installations/tenant identity | Missing (`installations` table, install tokens) |
| Universal event network | Missing (`network_events`, `/api/v1/events`, `events:write` scope) |
| Canonical data model (people/products/demand as first-class) | Missing — contacts live inside `enrichment_jobs` JSON; products are string arrays; demand/RFQ deleted |
| Matching engine | Primitive only (`us_pools` similar-supplier cards) |
| Enrichment gateway/provider abstraction | Exists in TS, hardcoded to treg endpoints — needs adapter interface |
| Commercial workflows (RFQ→quote→order) | Deleted Dec-5; `pending_workflow` archetypes stubbed |
| OSS repo + license + SDK + examples | Not started |
| Hosted agent billing | Unmetered LLM spend today |
