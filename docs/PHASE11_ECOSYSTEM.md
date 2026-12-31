# Phase 11 — community ecosystem: SDK, registry, and marketplace scope

Status: **SDK compatibility, local registry layout, and manifest hashing are
implemented and tested; a public registry/marketplace service is not started.**
This doc separates the offline-verified surface from the live/ops work that
still needs decisions and a backend.

## What exists offline

- SDK compatibility contracts: 16 tests in `crates/rawmate-agent-sdk`
  (9 compatibility tests including Phase 8/10 manifest validation, 3 onboarding
  tests, 4 doc-tests). They are black-box tests against the public SDK surface
  (tool contexts/specs/errors, approval helpers, event sink ordering, manifest
  validation) and deliberately do not test runtime internals.
- Manifest validation in `rawmate-agent-protocol` (schema, id/name/version,
  side, required fields), plus the event envelope validation and
  `events_emitted` allowlist enforcement in the runtime.
- Local registry layout: `agents/registry/README.md` + `example/` (manifest +
  prompt), and the example agents under `agents/examples/` (8 entries: buyer
  discovery, commercial workflow, demand analyst, hello buyer, orders/fulfilment,
  Phase 10 intelligence, supplier discovery, supplier outreach drafter).
- Manifest hashing (below) and the `rawmate manifest-hash` CLI.

Run the offline suite:

```sh
cargo test -p rawmate-agent-sdk          # 16 passed / 0 failed
cargo test -p rawmate-cli --test manifest_hash
./target/debug/rawmate manifest-hash agents/registry/example/agent.json
# 4853d968f854809626dc71967e0c8bf6a440245397ca2fcd8b3659eb3bd9dd2d
./target/debug/rawmate agents --dir agents/registry/example
```

## Manifest + hash contract (registry listings)

A registry listing should pair a manifest with the SHA-256 of that manifest's
canonical JSON:

```
listing = { id, version, manifest_sha256, manifest_json_or_url, ... }
```

Hash rules (implemented in `rawmate_agent_protocol::canonicalize_json` and
`compute_manifest_sha256_json`, and mirrored by
`procurement-cursor/lib/registry/protocol.ts::computeManifestSha256`):

- Canonical JSON: object keys sorted recursively, arrays kept in order, no
  insignificant whitespace.
- SHA-256 over the canonical bytes, lowercase hex (64 chars).
- Key order and whitespace do not matter; any content change does. Adding an
  unknown publisher field changes the hash, so hash the manifest JSON/text
  itself — not a re-serialized typed struct (defaults/unknown fields can be
  dropped by a typed round-trip).
- Integral floats normalize like JavaScript (`1.0` → `1`), matching the TS
  implementation.

The production parity fixture is the registry example:
`agents/registry/example/agent.json` →
`4853d968f854809626dc71967e0c8bf6a440245397ca2fcd8b3659eb3bd9dd2d`,
produced by the TS `computeManifestSha256` and asserted by
`manifest_hash_tests::manifest_hash_matches_production_registry_fixture` and the
CLI integration test.

Verification flow:

1. Publisher: validate the manifest, compute `manifest_sha256`, record both with
   the listing (id/version must match the manifest).
2. Verifier: fetch the manifest and listing, recompute the hash with the same
   canonicalization, and compare; reject on mismatch, missing hash, or
   id/version disagreement.
3. Treat the hash as integrity, not trust: it detects edits after listing, but
   does not attest authorship or safety. Signing/attestation is a separate,
   not-yet-started step.

Known limitation: there is no registry API or signing key yet, so this is a
local/offline primitive plus a documented contract, not a live listing service.

## Compatibility suite and third-party agents

The compatibility suite is the offline gate for third-party agents: tool
contexts and error propagation, approval request/deny behavior, event sink
ordering, manifest validation (including manifests exercising Phase 8/10
fields), and onboarding. It intentionally avoids runtime internals so SDK
refactors do not create false failures.

Third-party checklist (from `agents/registry/README.md`): validate before
publishing, declare only needed tools/events/permissions/approvals, keep secrets
out of manifests/prompts, emit private by default (public needs a license
scope; inferred facts cannot be public; contact events need consent when
public), include a behavior test/example, and version manifest+prompt together
without changing `id` silently.

## Marketplace/registry service: not started (and why)

No public registry/marketplace backend, listing API, search/ranking, signing,
moderation, or install flow exists in this repo. The production repo has
registry protocol/service code (`lib/registry/*`) but that is a separate codebase
and is not wired to a public listing here. Blockers, in rough order:

1. **Owner decisions** (P0.3): license, repo/name, directory-data licensing for
   OSS, hosted-agent billing, treg terms. These determine what may be listed
   and redistributed.
2. **Registry data model + listing API**: entries, versions, hashes, status
   (draft/listed/removed), ownership, search/facets, and storage/retention.
3. **Signing/attestation and verification**: key management, signature scheme,
   revocation, and how verifiers trust the root of trust.
4. **Moderation/abuse**: submission review, spam/malicious tool or permission
   detection, reporting/takedown, and rate limits.
5. **Distribution/install**: how a third-party agent is installed, validated,
   permissioned, updated, and rolled back; whether manifests are executed
   locally or hosted.
6. **Commercial/marketplace features** (if any): pricing, revenue share, quotas —
   none are planned until contracts are stable (spec Part 16 / Phase 11 scope).

Unblock order: decisions → registry model/listing API → hash/signing/verifier →
moderation/review → public distribution/install → any marketplace commerce.
Until then, keep the local registry layout and hashes, and do not claim a public
marketplace.

## Deliberately not claimed

- No public listing, signing key, moderation pipeline, or install flow exists;
  none were simulated.
- The hash is integrity-only, not authorship or safety attestation.
- The compatibility suite is offline; it does not validate live providers,
  production directory data, or network sync.