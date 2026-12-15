# Security Policy

RawMate OS runs agents on the user's own machine with the user's own model
keys. The security model is built around one rule: **the local runtime is a
trust boundary — model output and tool arguments are untrusted input.**

## Reporting a vulnerability

- **Do not** open a public issue for security reports.
- Email the maintainers via the contact in the repository, or use GitHub's
  private vulnerability reporting ("Security" tab → "Report a vulnerability")
  if enabled.
- Include: affected version/commit, reproduction steps, and impact. We aim to
  acknowledge within 72 hours.

## Secrets handling

- **Secrets are never stored in config or manifests.** `rawmate.toml` provider
  blocks name an environment variable via `key_env`; the value is resolved at
  call time by `rawmate_config::resolve_api_key` and never logged or serialized.
  Same pattern for `network.token_env` (`RAWMATE_TOKEN`). See
  `crates/rawmate-config/src/lib.rs` and `.env.example`.
- **`redact_secrets()`** (`crates/rawmate-config/src/lib.rs`) scrubs secret
  material before persistence: it masks the values of every env var whose name
  ends in `_API_KEY`, `_TOKEN`, `_SECRET`, or `_KEY` (length ≥ 8), plus any
  `rmt_…` or `sk-…` token-shaped substring. `MemoryEventSink::emit`
  (`crates/rawmate-runtime/src/lib.rs`) applies it to event payloads and
  provenance before writing to SQLite — keys must never land in events, runs,
  or logs.
- Treat any code path that prints, logs, or persists model/tool output as
  suspect: run it through `redact_secrets` first.

## Manifest and tool allowlists

- **Tool allowlist:** a manifest's `tools` array is enforced at dispatch —
  the runtime rejects calls to tools not declared in the manifest (empty list
  = all registered tools; see `run_prompt_agent` in
  `crates/rawmate-runtime/src/lib.rs`). Tools the agent didn't declare are
  never even exposed to the model (`AgentRuntime::tools_for`).
- Agents cannot reach arbitrary network endpoints: `http_get`
  (`crates/rawmate-tools/src/lib.rs`) is GET-only, http/https only, and
  restricted to hosts allowlisted at construction.

## Approval gates

- Side-effecting actions require explicit human approval. The
  `request_approval` tool blocks until `ApprovalGate::request` returns — the
  CLI gate prompts `[y/N]` on stdin and defaults to deny; `--yes`/non-interactive
  runs use `DenyAllApprovals`. Agents should treat `approved: false` as a hard
  stop.
- `manifest.approvals` is the declaration of which action names need gating;
  `manifest.permissions` declares required API scopes for network sync.
  (Note: in Phase 1 these fields are declarative metadata — the gate itself is
  enforced by tools calling `request_approval`, not by the runtime scanning
  `approvals`.)

## Event envelope validation

Every event passes `EventEnvelope::validate`
(`crates/rawmate-agent-protocol/src/lib.rs`) before persistence:

- payload serialized size ≤ **64 KB**
- `event_type` and entity `type`/`id` must be non-empty
- **inferred events can never be `public`** (`provenance.inferred` = model
  hypothesis, not observation)
- `public` visibility requires `license_scope` `attributed` or `public`
- `contact`/`person`/`contact_point` entity events cap at `shared` visibility
  unless a `consent_reference` is present

`emit_event` is the only path agents have to produce events — the tool builds
the envelope itself so agents cannot bypass validation.

## Offline-first / no telemetry

- Everything runs locally: SQLite at `~/.rawmate/rawmate.db` (or
  `RAWMATE_RUNTIME_DB_PATH`), no telemetry, no analytics, no phone-home.
- Network sync is opt-in: requires both `network.api_base_url` and a token in
  `network.token_env`. Without them the sync client is a no-op and events stay
  queued locally.
- The only outbound traffic is to the model providers you configure and, if
  enabled, the RawMate API you point at.

## Dependency and supply-chain notes

- Rust deps are pinned in `Cargo.lock`; reqwest uses `rustls-tls` (no OpenSSL).
- SQLite is bundled (`rusqlite` `bundled` feature) — no system SQLite dependency.
