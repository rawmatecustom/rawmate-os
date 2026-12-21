# SECURITY_AND_PRIVACY.md — Phase 0 audit + target controls

Phase 0 deliverable. Two halves: (A) what security/privacy controls exist today,
(B) the target control set for the agent network and the gaps to close.

---

## A. Current state (verified in code)

### AuthN/AuthZ
- Supabase Auth (email/password + magic link via `/auth/callback`); session via
  `@supabase/ssr` cookies; `lib/supabase/server.ts` (user client, RLS-respecting)
  and `lib/supabase/service.ts` (service-role, bypasses RLS — used only in API
  routes after explicit auth checks).
- Agent auth: `rmt_` tokens in `api_tokens` — SHA-256 hashed at rest
  (`lib/mcpTokens.hashToken`), shown once at mint, revocable, expirable,
  scope-clamped to archetype at mint time (`app/api/agents/[id]/keys`).
  Legacy `mcp_tokens` still accepted, mapped to `directory:read` only.
- Scope enforcement: `requireScope`/`hasScope` per endpoint; `'*'` wildcard
  supported. Daily quota per token via `api_usage` count (fail-open on metering
  outage — flagged below).

### Data protection
- RLS enabled on all new agent-infra tables; owner-read policies; writes via
  service role only.
- **Contact-data policy (important):** agent tools return email *counts*, never
  email strings (`lib/agents/tools.ts` header comment: "the repo contact-data
  policy bans emails on pages, APIs and exports"). MCP `get_company` likewise
  omits emails. Paid enrichment results are the only place contact PII surfaces,
  and only to the paying user.
- Contributions are pending-review only; nothing auto-publishes
  (`intelligence_contributions.status`).

### Payments
- Server-authoritative pricing (`lib/payments/pricing.ts`); client amounts
  never trusted. Cashfree HMAC webhook verification + Stripe signature
  verification; idempotent fulfilment (`markOrderPaidAndFulfil`).

### Known gaps / risks (verified or flagged in prior audits)

1. **`20261214_agent_infrastructure.sql` NOT applied to Supabase** — all
   `/api/agents*`, `/api/developers/keys`, `/api/v1`, api_tokens auth fail
   closed (503/401) until applied. No DB credentials on this machine; needs
   dashboard SQL editor.
2. **Quota fail-open**: `checkDailyQuota` returns allowed on metering errors —
   acceptable for reads, must NOT be reused for paid/`enrich:write` paths
   without a hard gate (code comment already says this).
3. **`/api/suppliers/export`** returned emails/phones unauthenticated per the
   2026-12-14 audit — verify current state; likely still open.
4. **Hosted agent runner uses platform LLM keys** (GROQ/OPENCODE env) — RawMate
   pays inference for `/agents` chat runs. No billing gate today; needs a
   quota/plan decision before promotion (see TARGET_ARCHITECTURE §8.5).
5. **Bot abuse**: GA4 shows a headless-scraper fleet; robots.txt welcomes AI
   bots. Token-authenticated APIs are safer than public pages, but directory
   scraping remains possible — WAF/rate-limit work pending.
6. **Secrets hygiene**: `.env.local` untracked+ignored; `.env.example` clean.
   `ga4-service-account.json` sits in repo root — verify it's gitignored
   (it contains a private key).
7. **Whole pivot uncommitted**: ~555-file dirty tree including all agent infra.
   One bad `git checkout` loses weeks of work. Commit before any new work.
8. **No LICENSE, repo private** — OSS release requires license + README +
   secrets history scan (gitleaks) per the readiness audit.
9. **`rust/` workspace UNLICENSED + untracked** — decide relicensing before
   copying code into the new public repo.
10. **treg contractual limits**: enrichment results caching/resale/redistribution
    terms are unverified — must be confirmed before agents can store/share
    enrichment output beyond the paying tenant (spec 11.3).

## B. Target controls for the agent network

### Identity & credentials
- Keep `rmt_` bearer tokens; add **installation tokens** (long-lived, scoped to
  `events:write`+reads, rotatable) distinct from user API tokens — an install
  shouldn't die when a user key rotates.
- Short-lived session credentials for hosted agent runs if they ever call back
  into central APIs (avoid service-role bleed).
- Keys/secrets: local runtime stores provider keys in OS keychain or
  `~/.rawmate/` with 0600 perms; never in manifests (manifests are shareable),
  never in events, never in logs. Redaction filter on the event pipeline.

### Tenant isolation
- `tenant_id` = RawMate user/tenant, stamped **server-side from the token** —
  never trusted from payloads.
- All commercial records (RFQ/quotes/orders/demand) private to tenant +
  explicitly shared counterparties; RLS policies per table (pattern exists).
- Local runtime data stays on the user's machine; sync is opt-in per event
  class.

### Permission model
- Scope taxonomy extension needed: `directory:read`, `company:read`,
  `contacts:read`, `enrich:write`, `contribute:write`, `events:write` (new),
  `procurement:write`, `sales:read`, `demand:read/write` (new, Phase 8).
- Archetype scope-clamping pattern (exists) generalizes to manifest
  `permissions` — a manifest can only request scopes the install/token allows.
- **Approval gates:** consequential external actions (send email/WhatsApp,
  accept quote, commit spend) require explicit user approval — enforced in the
  runtime, not just prompt-level. Research agents get no send permissions.
- Local snapshot overwrite/delete are gated in the CLI via the runtime approval
  gate (`directory.snapshot.overwrite`, `directory.snapshot.delete`). The gate is
  fail-closed: deny/timeout/EOF/non-`y` => denied. `--yes` selects deny-all for
  these destructive actions. Interactive timeout is `RAWMATE_APPROVAL_TIMEOUT_SECS`
  (default 30s).

### Data governance
- Visibility classes per EVENT_SPECIFICATION §3; `public` promotion goes through
  the existing contribution review queue (human gate).
- Contact suppression list: `contact.suppressed` events must be honored
  network-wide for outreach (CAN-SPAM/GDPR-style); agents must check suppression
  before any outbound draft.
- Provenance on everything: every stored fact carries source + confidence +
  `inferred` flag. Unverified ≠ verified — the enrichment pipeline already
  distinguishes `EmailStatus`; keep that discipline in the canonical model.
- Provider terms: per-provider caching/redistribution flags in config
  (spec 11.3); default-deny sharing for treg-sourced contact data until the
  contract is confirmed.

### Audit & observability
- `api_usage` + `agent_runs` + `network_events` give a three-layer audit trail
  (API call → hosted run → business event). Local runs report summaries only.
- No secrets/PII in logs: extend the existing "emails are counts-only" policy
  to tokens, prompts-with-keys, and full contact payloads.

### Abuse prevention
- Per-token rate limits (Upstash ratelimit dep exists but unused on agent
  routes — wire it), quota fail-**closed** for write/paid scopes, payload size
  caps, event-type allowlists, batch limits.
- Sandboxing: local runtime executes manifest-declared tools only; no arbitrary
  code execution; evaluate WASM for third-party agents (spec Part 6).

## C. Pre-launch checklist (blocking)

- [ ] Apply `20261214_agent_infrastructure.sql` (+ any new events migration)
- [ ] Commit the current working tree; decide branch/PR strategy for the pivot
- [ ] LICENSE + README + SECURITY.md + gitleaks scan before flipping public
- [ ] Verify `/api/suppliers/export` auth requirement
- [ ] Decide hosted-agent inference billing model
- [ ] Confirm treg redistribution/caching terms in writing
- [ ] WAF/rate-limit rules for scraper fleet (separate workstream, ongoing)
