# Docker packaging and runtime verification

Status: **static audit + host CLI runtime verification only**. Docker is not
installed on this machine, so no image was built and no container was run.
Nothing in this document should be read as a Docker build or image-runtime
pass.

- Date: 2026-12-18
- Repo: `C:\Users\Rawma\Desktop\rawmate\mvp\rawmate-os` (commit `f37d0e4`)
- Host: Windows 11, bash/Git Bash, Rust 1.100.1, cargo 1.100.1
- Docker: **not installed** (`command -v docker` → not found)
- Changes: added `scripts/verify_runtime.sh` and this document. Dockerfile,
  docker-compose.yml and .dockerignore were not modified. Nothing committed.

## 1. What was verified, and how strongly

| Claim | Evidence level | Result |
|---|---|---|
| Dockerfile/compose/.dockerignore are syntactically and semantically coherent | Static read + YAML parse + ignore-rule check | No blocking issue found |
| `Cargo.lock` matches the workspace manifests | `cargo build --release -p rawmate-cli --locked --offline` on host | Exit 0 (incremental 0.62 s; rebuild after concurrent source edits ~41 s) |
| The CLI works from a clean directory without Docker | `scripts/verify_runtime.sh` in temp HOME/CWD | 30 passed, 0 failed, 0 skipped (snapshot present) |
| Workflow validate/run/status/resume/cancel behave as documented | Same script + manual runs | Passed, including exit 2 on unregistered tool and exit 0 on handoff pause/resume/cancel |
| Matching ranks a real snapshot and pages results | Same script + manual run | Passed (30,418 companies, 1 eligible for the test criteria) |
| The Docker image builds | **Not executed** | Unknown — Docker unavailable |
| The image runs, has the right UID/home/volume, and passes `doctor` inside a container | **Not executed** | Unknown — Docker unavailable |
| Compose `up`/`run` mounts and volumes work | **Not executed** | Unknown — Docker unavailable |

`cargo build --locked --offline` validates the Rust manifest/lock state on the
host. It is **not** a Docker build: it does not exercise the `rust:1.85-bookworm`
or `debian:bookworm-slim` base images, apt, layer caching, or the final image
filesystem.

## 2. Static audit

### 2.1 Dockerfile

Read in full. Structure:

1. Builder `rust:1.85-bookworm`; workspace `rust-version = "1.80"`, so the
   toolchain satisfies the declared MSRV (static).
2. Copies `Cargo.toml` + `Cargo.lock` first, then `crates/`, then runs
   `cargo build --release -p rawmate-cli --locked`. The `-p` limit means only
   the CLI and its dependency graph are compiled; the workspace skeletons are
   not built by this command.
3. Runtime `debian:bookworm-slim`; installs `ca-certificates` with
   `--no-install-recommends` and cleans apt lists; creates `rawmate` with
   UID/GID 10001 and a home directory.
4. Copies the release binary to `/usr/local/bin/rawmate`, `agents/` to
   `/app/agents`, and `rawmate.toml.example` to `/app/rawmate.toml.example`
   (all `--chown=rawmate:rawmate`).
5. Creates and chowns `/home/rawmate/.rawmate` before `USER rawmate`, so a
   named volume mounted there is initialized with writable ownership.
6. Sets `HOME=/home/rawmate` and
   `RAWMATE_RUNTIME_DB_PATH=/home/rawmate/.rawmate/rawmate.db`; `ENTRYPOINT`
   is `rawmate` with `CMD ["--help"]`.

Static observations:

- No secrets, keys, or tokens are baked in; provider keys arrive via env/compose
  `${VAR:-}` passthrough.
- No build-context source outside what the build needs is copied; `/target` is
  excluded by `.dockerignore`.
- The image contains **no directory snapshot** (see F6) and no `rawmate.toml`
  (only the example). A stock container therefore reports an unconfigured
  provider/directory unless the operator mounts config/snapshot.
- No `HEALTHCHECK`: appropriate for an interactive CLI, not a defect.
- The Dockerfile builds inside `bookworm`, so the binary's glibc baseline is
  bookworm; there is no host-glibc mismatch in the image path.

### 2.2 docker-compose.yml

Parsed successfully with PyYAML. One service `rawmate`:

- `build: .`, `image: rawmate-os:dev`, `working_dir: /app`
- volumes: `rawmate-data:/home/rawmate/.rawmate` (named),
  `./agents:/app/agents:ro`, `./rawmate.toml:/app/rawmate.toml:ro`
- no `ports` (the CLI is interactive; the reference server would need an
  explicit port mapping)
- `stdin_open: true`, `tty: true`
- environment passes provider keys and `RAWMATE_TOKEN` through as
  `${VAR:-}`; nothing hardcoded
- top-level named volume `rawmate-data`

Static observations:

- The compose comment correctly warns that a missing `./rawmate.toml` makes
  Docker create a *directory* on the host; the CLI then falls back to
  `~/.rawmate/rawmate.toml` or built-in defaults (F7).
- The directory snapshot mount is commented out, and `data/` is gitignored;
  a stock compose stack has no snapshot (F6).
- Named-volume ownership relies on the image pre-creating/chowning
  `/home/rawmate/.rawmate`; the comment also documents the one-time fix for a
  volume created before that change.
- No hardcoded secrets in the compose file.

### 2.3 .dockerignore

Checked with `pathspec` (gitwildmatch semantics) against the Dockerfile's
`COPY` inputs and required build files:

- Included (not ignored): `Cargo.toml`, `Cargo.lock`, `crates/`,
  `agents/`, `rawmate.toml.example`, `Dockerfile`, `docker-compose.yml`.
- Ignored: `/target`, `**/*.rs.bk`, `/.git`, `/.github`, `.env`, `.env.*`
  (with `!.env.example` exception), `/data`, `/rawmate.db`, `/rawmate.db-*`,
  `.DS_Store`, `node_modules`.

Result: the image build receives the manifests, lockfile, crates, agents and
example config; it does not receive build output, VCS metadata, real env files,
runtime DBs, or the gitignored directory snapshot.

Optional hardening not applied (no proven build break): add `/rawmate.toml` to
`.dockerignore`. The image never copies it (compose bind-mounts it), so keeping
it out of the build context would avoid sending a possible local config to the
daemon. This is context-hygiene only, not a correctness fix.

### 2.4 Manifest/build consistency

- `cargo metadata --locked --no-deps`: 13 workspace members, 13 packages, all
  manifests under `crates/`; `rawmate-cli` exposes bin target `rawmate` and
  test targets `cli_e2e`, `workflow_matching`.
- `cargo build --release -p rawmate-cli --locked --offline`: exit 0. This
  confirms the lockfile is current and the CLI dependency graph builds offline
  from the local cache. A rebuild after unrelated working-tree edits compiled
  `rawmate-workflow` and `rawmate-cli` in ~41 s. It does not prove a clean
  Docker build (base image, network, fresh target dir).

## 3. Host runtime verification (no Docker)

All commands below were run from a fresh temporary directory with an isolated
`HOME`, so the real `~/.rawmate` was not touched. The repeatable version is:

```sh
scripts/verify_runtime.sh                 # uses target/release/rawmate + repo snapshot
scripts/verify_runtime.sh --build         # build first, then run
scripts/verify_runtime.sh --keep          # keep the temp workspace for inspection
scripts/verify_runtime.sh --snapshot P    # use a specific snapshot
scripts/verify_runtime.sh --binary PATH   # use a specific binary
```

The script creates a temp `HOME`/`work`, runs `init`, writes a keyless
`mock-only.toml` config, runs an offline mock-provider agent, exercises
workflow validate/run/status/resume/cancel, and ranks/search a directory
snapshot when one is available. It never calls a paid model: provider keys are
unset and the test agent pins the built-in `mock` provider.

### 3.1 init / doctor / stats / run

```sh
mkdir -p /tmp/rm-clean/{home,work} && cd /tmp/rm-clean/work
export HOME=/tmp/rm-clean/home
rawmate init
# Created rawmate.toml — add your provider key env vars, then run:
#   rawmate doctor
#   rawmate run --agent agents/examples/hello-buyer/agent.json "hello"
```

`init` exits 0 and writes `./rawmate.toml`. `doctor` picks up that file (config
precedence: `~/.rawmate/rawmate.toml`, then `./rawmate.toml`, then
`./.rawmate.toml`). With the generated default (`openai-compatible`, no key):

```
provider openai-compatible: kind=openai-compatible model=None MISSING env OPENAI_API_KEY
...
Error: doctor found problems
exit=1
```

That failure is expected without a BYOK key. A keyless mock-only config exits
0:

```
provider mock: kind=mock model=None keyless
storage: OK (.../.rawmate/rawmate.db)
network: offline (no api_base_url)
directory: not configured (directory_search/company_profile will error)
exit=0
```

With the snapshot configured, the same healthy config exits 0 and reports:

```
directory: OK (30418 companies, .../data/directory-snapshot.json.gz)
```

Empty stats (exit 0):

```
No local data yet — run an agent or `rawmate emit` to create records.
```

An offline run with a mock-provider agent (exit 0, JSON):

```json
{
  "answer": "mock response: hello from clean temp",
  "model": "mock-1",
  "provider": "mock",
  "run_id": "e37cc38d-3c84-4100-89f1-d0cf1001adcb",
  "steps": [],
  "tokens_in": 91,
  "tokens_out": 36
}
```

`stats` afterwards reports `runs: 1 total`, `completed: 1`, token totals, and
pending local events (exit 0).

Note: the generated `init` message tells the user to run
`agents/examples/hello-buyer/agent.json`, which is repo-relative. From a clean
cwd that path does not exist, and that manifest pins `openai-compatible`, so
`run` exits 1 with `provider openai-compatible auth failed` when no key is
set. This is a documentation/UX mismatch (F2), not a runtime crash.

### 3.2 Workflows

Valid manifest (echo → handoff → echo):

```sh
rawmate workflow validate --config ./mock-only.toml workflow.json
# {"valid": true, "step_count": 3, "execution_order": ["echo","handoff","final"], ...}
# exit 0
```

Pause/resume:

```sh
rawmate workflow run --config ./mock-only.toml --store ./store-wf workflow.json \
  --input message="hello workflow"
# status: "paused", pause.step_id: "handoff", exit 0

rawmate workflow status --config ./mock-only.toml --store ./store-wf <run-id>
# status: "paused", current_step: "handoff", completed_steps: ["echo"], exit 0

rawmate workflow resume --config ./mock-only.toml --store ./store-wf <run-id> \
  --input answer=42
# status: "completed", outputs.handoff.answer: "42", exit 0
```

`--input` values are strings on resume, so `answer=42` is the string `"42"`.

Failure path: a manifest calling `no_such_tool` passes `workflow validate`
(`valid: true`, no warning — validation is structural, F3) but:

```sh
rawmate workflow run ... workflow-fail.json --input message="boom"
# status: "failed", failed_step: "missing-tool",
# error_class: "tool_not_declared", exit 2
```

Cancel path: a second paused run cancels cleanly:

```sh
rawmate workflow cancel ... <run-id>
# {"cancelled": true, "status": "cancelled", "current_step": "handoff"}, exit 0

rawmate workflow status ... <run-id>
# status: "cancelled", error: "run cancelled", error_class: "cancelled", exit 0
```

Usage note: `status`/`cancel` expect the bare UUID. Passing the store filename
(`<uuid>.json`) exits 1 with `workflow run '<uuid>.json' not found` (F4).

Cancelled-run cosmetic inconsistency: overall status is `cancelled`, but the
handoff step is recorded as `failed` with `error: "run cancelled before
resume"` and appears in `failed_steps` (F5).

### 3.3 Matching and directory

With `data/directory-snapshot.json.gz` (30,418 companies) and criteria
`verticals=["packaging"]`, `countries=["IN"]`, `keywords=["soap"]`,
`--limit 3`:

```sh
rawmate matching rank --config ./mock-only.toml \
  --criteria criteria.json --snapshot ./snapshot.json.gz --limit 3
# exit 0
# total: 30418, eligible_total: 1, excluded_total: 30417,
# count: 3, has_more: true
# results[0]: Anil Soap Industries, score 13.64, excluded=false
#   vertical "packaging" missing (0/1), keyword "soap" matched (1/1)
# results[1..]: US companies with exclusion_reasons
#   ["country \"US\" not in required [\"IN\"]"]
```

This matches the documented behavior that hard-filtered companies come last
with reasons; the first page can therefore include excluded rows. With
`--limit 3` and 30,418 total, `has_more` is true.

Without a snapshot:

```sh
rawmate matching rank --config ./mock-only.toml --criteria criteria.json --limit 3
# Error: no directory snapshot: pass --snapshot or set
#   [directory] snapshot_path / RAWMATE_DIRECTORY_SNAPSHOT
# exit 1
```

Directory CLI with the snapshot (exit 0) returns the same real record for
`--query soap --country IN` (`count: 1`, Anil Soap Industries) and for
`--profile anilsoapindustries.co.in`.

Path note: when invoking the native Windows executable from Git Bash, pass
Windows-style paths (`C:/...`) for `--config`/`--snapshot`/`--agent`. MSYS
style `/c/...` is translated by the shell but not by the native executable and
produces `directory snapshot not found` / `cannot read config`. This is a
path-form issue in the test harness, not an application defect.

### 3.4 Script result

```
Summary: 30 passed, 0 failed, 0 skipped
```

With `--snapshot /nonexistent` (no snapshot available):

```
SKIP  matching rank (no directory snapshot; pass --snapshot PATH)
SKIP  directory search (no directory snapshot; pass --snapshot PATH)
Summary: 26 passed, 0 failed, 2 skipped
```

`--build` rebuilds with
`cargo build --release -p rawmate-cli --locked --offline` before running, and
exits 2 on build/preflight failure.

## 4. Findings and recommendations (none applied)

No Dockerfile/compose/.dockerignore change was made; no defect was proven that
requires one. Observations from the static and host runs:

- **F1 — `doctor` is strict about unused providers.** A config whose default is
  `mock` but which still contains a stale `[providers.openai-compatible]`
  block exits 1 with `MISSING env OPENAI_API_KEY`, even though the default is
  keyless. A minimal mock-only config exits 0. If strictness is intended,
  document it; otherwise downgrade non-default providers to warnings or
  require pruning unused blocks.
- **F2 — `init` output assumes the repo cwd and a configured key.** It prints
  a repo-relative agent path and does not mention that `hello-buyer` pins an
  OpenAI-compatible provider. In a clean cwd, `run` fails without a key.
  Consider making the message cwd-aware and suggesting the mock provider or a
  key.
- **F3 — `workflow validate` does not check tool/agent existence.** An unknown
  tool yields `valid: true` with no warning; the failure appears at `run`
  (exit 2, `tool_not_declared`). Consider a registry check at validate time or
  documenting that validate is structural only.
- **F4 — `workflow status`/`cancel` require the bare UUID.** The store stores
  `<uuid>.json`; passing the filename exits 1. Accepting either form would be
  friendlier.
- **F5 — cancelled runs report the paused step as failed.** Overall status is
  `cancelled`, but the handoff step is `failed` with `run cancelled before
  resume` and is listed in `failed_steps`. Cosmetic/semantic inconsistency.
- **F6 — no directory snapshot in the image or default compose mount.**
  `/data` is gitignored and excluded from the build context; the compose
  snapshot mount is commented out. Directory tools fail in a stock container
  with `directory snapshot not configured` until a snapshot is mounted or
  `RAWMATE_DIRECTORY_SNAPSHOT` is provided. This is by design/large-artifact
  policy, but should be prominent in Docker quickstart docs.
- **F7 — missing `./rawmate.toml` becomes a directory** in the compose bind
  mount (documented in the compose comments). The CLI falls back to
  `~/.rawmate/rawmate.toml` or defaults; no crash, but the error is indirect.
- **F8 (optional) — `/rawmate.toml` is not in `.dockerignore`.** The image does
  not copy it, but a plain `docker build` context would include a local config
  that may contain secrets. Adding `/rawmate.toml` is safe context hygiene
  because compose bind-mounts it; not applied to avoid touching packaging
  without a proven runtime need.
- **F9 — no `HEALTHCHECK`.** Fine for an interactive CLI; if the reference
  server is exposed later, a healthcheck would be worth adding.

## 5. What would prove the Docker path (not executed)

When Docker is available, these are the checks that would move the image from
"static audit" to "verified":

```sh
docker build -t rawmate-os:dev .
docker run --rm rawmate-os:dev --version          # expect: rawmate 0.1.0, exit 0
docker run --rm rawmate-os:dev --help             # expect: command list, exit 0
docker run --rm rawmate-os:dev doctor             # stock image: expect exit 1 (no config/key)
docker run --rm --entrypoint sh rawmate-os:dev -c 'id; ls -ld /home/rawmate/.rawmate'
# expect: uid=10001(rawmate) and a writable .rawmate owned by rawmate
```

With a mounted mock config and agents:

```sh
docker run --rm \
  -v "$PWD/rawmate.toml:/app/rawmate.toml:ro" \
  -v "$PWD/agents:/app/agents:ro" \
  rawmate-os:dev run --agent agents/mock-echo/agent.json "docker smoke"
# expect: JSON answer, exit 0 (requires a mock-provider config mounted)
```

Compose checks:

```sh
docker compose build
docker compose run --rm rawmate rawmate --version
docker compose run --rm rawmate rawmate doctor
docker compose run --rm rawmate rawmate run --agent agents/examples/hello-buyer/agent.json "hello"
```

Expected outcomes to assert: build exit 0; `--version`/`--help` exit 0; stock
`doctor` exits 1 without config/keys; with a mounted mock config it exits 0 and
reports the storage path under `/home/rawmate/.rawmate`; a run writes to the
named volume and survives `docker compose run --rm` (new container, same
volume). None of these were run here.

## 6. Limitations

- Docker and Docker Compose are not installed; no image build, container run,
  volume initialization, UID mapping, or compose orchestration was tested.
- The host release binary was built/verified on Windows; the Debian bookworm
  runtime stage and glibc baseline were not exercised in a container.
- The `cargo build --locked --offline` check used the existing target cache and
  was not a clean build from scratch; a later rebuild after unrelated
  working-tree edits took ~41 s.
- The verification tree contained unrelated uncommitted changes (workflow
  engine/CLI and an orders example) that appeared during the session; they
  were not modified or committed here. The release rebuild and the full script
  were run against them.
- The directory snapshot is gitignored/local (`data/`), so a fresh clone
  without that file will SKIP matching/directory checks; the script reports
  this explicitly rather than passing silently.
- `verify_runtime.sh` exercises the CLI only; it does not test the Rust test
  suite, clippy/fmt, or the Docker build.