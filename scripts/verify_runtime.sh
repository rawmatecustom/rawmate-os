#!/usr/bin/env bash
# verify_runtime.sh — repeatable host-runtime verification for RawMate OS.
#
# Docker is not required and is not used. This script exercises the release
# CLI in isolated temporary HOME/CWD directories:
#   init, doctor (default config and mock-only config), stats, run,
#   workflow validate/run/status/resume/cancel, and matching rank/directory
#   when a directory snapshot is available.
#
# Usage:
#   scripts/verify_runtime.sh [--build] [--keep] [--binary PATH] [--snapshot PATH]
#
#   --build        build the release CLI first (cargo build --release -p rawmate-cli --locked --offline)
#   --keep         keep the temporary workspace and print its path
#   --binary PATH  use a specific binary (default: target/release/rawmate)
#   --snapshot P  directory snapshot to rank against (default: data/directory-snapshot.json.gz)
#
# Exit codes: 0 = all applicable checks passed, 1 = at least one failure,
#             2 = preflight/build error.

set -uo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
BINARY=""
BUILD=0
KEEP=0
SNAPSHOT=""

while [ $# -gt 0 ]; do
  case "$1" in
    --build) BUILD=1 ;;
    --keep) KEEP=1 ;;
    --binary) BINARY="${2:-}"; shift 2 ;;
    --snapshot) SNAPSHOT="${2:-}"; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

BINARY="${BINARY:-$REPO_ROOT/target/release/rawmate}"

if [ ! -x "$BINARY" ]; then
  if [ "$BUILD" -eq 1 ]; then
    echo "-- building release CLI (locked, offline)"
    if ! cargo build --release -p rawmate-cli --locked --offline \
        --manifest-path "$REPO_ROOT/Cargo.toml"; then
      echo "build failed" >&2
      exit 2
    fi
  else
    echo "error: binary not found or not executable: $BINARY" >&2
    echo "hint: run with --build, or: cargo build --release -p rawmate-cli --locked --offline" >&2
    exit 2
  fi
fi

command -v python3 >/dev/null 2>&1 || { echo "error: python3 is required for JSON assertions" >&2; exit 2; }

# Deterministic offline setup: no provider keys leaking into the test.
unset OPENAI_API_KEY ANTHROPIC_API_KEY GEMINI_API_KEY GROQ_API_KEY OPENCODE_API_KEY RAWMATE_TOKEN 2>/dev/null || true

PASS=0
FAIL=0
SKIP=0
OUT=""
RC=0

pass() { printf '  PASS  %s\n' "$1"; PASS=$((PASS + 1)); }
fail() { printf '  FAIL  %s\n' "$1"; FAIL=$((FAIL + 1)); }
skip() { printf '  SKIP  %s\n' "$1"; SKIP=$((SKIP + 1)); }

run() { OUT="$("$@" 2>&1)" && RC=0 || RC=$?; }

check_rc() {
  local want="$1" desc="$2"
  shift 2
  if OUT="$("$@" 2>&1)"; then RC=0; else RC=$?; fi
  if [ "$RC" -eq "$want" ]; then
    pass "$desc (exit $RC)"
  else
    fail "$desc (exit $RC, want $want)"
    printf '%s\n' "$OUT" | sed 's/^/        /'
  fi
}

check_contains() {
  local desc="$1" needle="$2"
  shift 2
  if OUT="$("$@" 2>&1)"; then RC=0; else RC=$?; fi
  if printf '%s' "$OUT" | grep -qF -- "$needle"; then
    pass "$desc"
  else
    fail "$desc (missing: $needle)"
    printf '%s\n' "$OUT" | sed 's/^/        /'
  fi
}

json_assert() {
  local desc="$1" expr="$2"
  if printf '%s' "$OUT" | python3 -c '
import json, sys
d = json.load(sys.stdin)
sys.exit(0 if eval(sys.argv[1]) else 1)
' "$expr" 2>/dev/null; then
    pass "$desc"
  else
    fail "$desc (JSON assertion failed)"
    printf '%s\n' "$OUT" | sed 's/^/        /'
  fi
}

json_string() {
  printf '%s' "$OUT" | python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1" 2>/dev/null
}

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/rawmate-verify.XXXXXX")" || exit 2
cleanup() { [ "$KEEP" -eq 1 ] || rm -rf "$TMP_ROOT"; }
trap cleanup EXIT

HOME_DIR="$TMP_ROOT/home"
WORK="$TMP_ROOT/work"
mkdir -p "$HOME_DIR" "$WORK"
cd "$WORK" || exit 2
export HOME="$HOME_DIR"

if [ -z "$SNAPSHOT" ]; then
  SNAPSHOT="$REPO_ROOT/data/directory-snapshot.json.gz"
fi

echo "RawMate runtime verification (no Docker)"
echo "  repo:     $REPO_ROOT"
echo "  binary:   $BINARY"
echo "  version:  $("$BINARY" --version 2>&1 || true)"
if [ -f "$SNAPSHOT" ]; then
  echo "  snapshot: $SNAPSHOT (present)"
else
  echo "  snapshot: none found (matching/directory checks will SKIP)"
fi
echo

# ---------------------------------------------------------------- init / doctor / stats

check_rc 0 "init creates ./rawmate.toml in the current directory" "$BINARY" init
if [ -f rawmate.toml ]; then
  pass "init left rawmate.toml behind"
else
  fail "init left rawmate.toml behind"
fi

run "$BINARY" doctor
if [ "$RC" -eq 1 ] && printf '%s' "$OUT" | grep -qF 'MISSING env OPENAI_API_KEY'; then
  pass "doctor with the generated default config reports the missing key (expected without BYOK)"
else
  fail "doctor with the generated default config did not report the missing key (exit $RC)"
  printf '%s\n' "$OUT" | sed 's/^/        /'
fi

cat > mock-only.toml <<'TOML'
[model]
default_provider = "mock"
default_model = "mock-1"

[providers.mock]
kind = "mock"

[runtime]
max_tool_rounds = 6
run_timeout_secs = 60
db_path = "rawmate.db"
TOML

check_rc 0 "doctor passes with a keyless mock-only config" "$BINARY" doctor --config ./mock-only.toml
check_contains "doctor reports storage OK" "storage: OK" "$BINARY" doctor --config ./mock-only.toml
check_contains "doctor reports the mock provider" "provider mock:" "$BINARY" doctor --config ./mock-only.toml
check_contains "stats on an empty store reports no data yet" "No local data yet" "$BINARY" stats --config ./mock-only.toml

# ---------------------------------------------------------------- run

mkdir -p agents/mock-echo
cat > agents/mock-echo/agent.json <<'JSON'
{
  "schema_version": "0.1.0",
  "id": "verify/mock-echo",
  "name": "Mock Echo",
  "description": "Offline verification agent using the mock provider.",
  "version": "0.1.0",
  "developer": "RawMate",
  "license": "Apache-2.0",
  "side": "buyer",
  "model": { "provider": "mock", "model": "mock-1" },
  "tools": ["echo", "uuid"],
  "permissions": [],
  "events_emitted": ["agent.run.completed"],
  "approvals": [],
  "inputs": { "message": { "type": "string" } },
  "outputs": { "answer": { "type": "string" } }
}
JSON
printf 'You are a verification agent. Answer briefly.\n' > agents/mock-echo/system_prompt.md

run "$BINARY" run --config ./mock-only.toml --agent agents/mock-echo/agent.json "hello from clean temp"
if [ "$RC" -eq 0 ] && printf '%s' "$OUT" | python3 -c '
import json, sys
d = json.load(sys.stdin)
assert d["provider"] == "mock"
assert d["answer"].startswith("mock response:")
assert d.get("run_id")
' 2>/dev/null; then
  pass "run completes offline with the mock provider and returns a run id"
else
  fail "run did not complete offline with the mock provider"
  printf '%s\n' "$OUT" | sed 's/^/        /'
fi

check_contains "stats shows the completed run" "runs: 1 total" "$BINARY" stats --config ./mock-only.toml
check_contains "stats counts it as completed" "completed: 1" "$BINARY" stats --config ./mock-only.toml

# ---------------------------------------------------------------- workflows

cat > workflow.json <<'JSON'
{
  "schema_version": "0.1.0",
  "id": "verify/echo-handoff",
  "inputs": { "message": { "type": "string" } },
  "steps": [
    { "id": "echo", "kind": "tool_call", "tool": "echo", "args": { "text": "{{inputs.message}}" } },
    { "id": "handoff", "kind": "handoff", "prompt": "Review the echo output and approve continuation?", "resume_as": "user_input" },
    { "id": "final", "kind": "tool_call", "tool": "echo", "args": { "text": "approved" } }
  ],
  "on_failure": "fail"
}
JSON

cat > workflow-fail.json <<'JSON'
{
  "schema_version": "0.1.0",
  "id": "verify/fail",
  "inputs": { "message": { "type": "string" } },
  "steps": [
    { "id": "missing-tool", "kind": "tool_call", "tool": "no_such_tool", "args": { "text": "{{inputs.message}}" } }
  ],
  "on_failure": "fail"
}
JSON

cat > workflow-pause.json <<'JSON'
{
  "schema_version": "0.1.0",
  "id": "verify/pause-cancel",
  "inputs": { "message": { "type": "string" } },
  "steps": [
    { "id": "echo", "kind": "tool_call", "tool": "echo", "args": { "text": "{{inputs.message}}" } },
    { "id": "handoff", "kind": "handoff", "prompt": "Stop here for cancellation test.", "resume_as": "user_input" }
  ]
}
JSON

check_rc 0 "workflow validate accepts a structurally valid manifest" "$BINARY" workflow validate --config ./mock-only.toml workflow.json
json_assert "validate reports valid=true and 3 steps" 'd["valid"] is True and d["step_count"] == 3'

check_rc 0 "workflow validate accepts an unknown tool name (structural only)" "$BINARY" workflow validate --config ./mock-only.toml workflow-fail.json
json_assert "validate still reports valid=true for the unknown tool" 'd["valid"] is True'

check_rc 2 "workflow run fails with exit 2 for an unregistered tool" "$BINARY" workflow run --config ./mock-only.toml --store ./store-fail workflow-fail.json --input message="boom"
json_assert "failure records the step and error class" 'd["status"] == "failed" and d["failed_step"] == "missing-tool" and d["error_class"] == "tool_not_declared"'

run "$BINARY" workflow run --config ./mock-only.toml --store ./store-wf workflow.json --input message="hello workflow"
if [ "$RC" -eq 0 ] && printf '%s' "$OUT" | python3 -c '
import json, sys
d = json.load(sys.stdin)
assert d["status"] == "paused"
assert d["pause"]["step_id"] == "handoff"
' 2>/dev/null; then
  pass "workflow run pauses at the handoff with exit 0"
  RUN_ID="$(printf '%s' "$OUT" | python3 -c 'import json,sys; print(json.load(sys.stdin)["run_id"])' 2>/dev/null)"
else
  fail "workflow run did not pause at the handoff"
  printf '%s\n' "$OUT" | sed 's/^/        /'
  RUN_ID=""
fi

if [ -n "$RUN_ID" ]; then
  check_rc 0 "workflow status shows the paused run by bare id" "$BINARY" workflow status --config ./mock-only.toml --store ./store-wf "$RUN_ID"
  json_assert "status is paused at the handoff" 'd["status"] == "paused" and d["current_step"] == "handoff"'

  check_rc 0 "workflow resume completes the run" "$BINARY" workflow resume --config ./mock-only.toml --store ./store-wf "$RUN_ID" --input answer=42
  json_assert "resume outputs the handoff input as a string" 'd["status"] == "completed" and d["outputs"]["handoff"]["answer"] == "42"'
fi

run "$BINARY" workflow run --config ./mock-only.toml --store ./store-cancel workflow-pause.json --input message="cancel me"
if [ "$RC" -eq 0 ] && printf '%s' "$OUT" | python3 -c '
import json, sys
d = json.load(sys.stdin)
assert d["status"] == "paused"
' 2>/dev/null; then
  CANCEL_ID="$(printf '%s' "$OUT" | python3 -c 'import json,sys; print(json.load(sys.stdin)["run_id"])' 2>/dev/null)"
else
  fail "could not start a paused run for the cancel test"
  printf '%s\n' "$OUT" | sed 's/^/        /'
  CANCEL_ID=""
fi

if [ -n "$CANCEL_ID" ]; then
  check_rc 0 "workflow cancel cancels a paused run" "$BINARY" workflow cancel --config ./mock-only.toml --store ./store-cancel "$CANCEL_ID"
  json_assert "cancel reports cancelled=true" 'd["cancelled"] is True and d["status"] == "cancelled"'
  check_rc 0 "workflow status shows the cancelled run" "$BINARY" workflow status --config ./mock-only.toml --store ./store-cancel "$CANCEL_ID"
  json_assert "cancelled run status is cancelled" 'd["status"] == "cancelled"'
fi

# ---------------------------------------------------------------- matching / directory

cat > criteria.json <<'JSON'
{
  "verticals": ["packaging"],
  "countries": ["IN"],
  "keywords": ["soap"],
  "weights": { "vertical": 0.5, "product": 0.2, "capabilities": 0.15, "certifications": 0.1, "keywords": 0.05 }
}
JSON

  if [ -f "$SNAPSHOT" ]; then
  cp "$SNAPSHOT" ./snapshot.json.gz || fail "could not copy the directory snapshot into the temp workspace"
  cat > healthy.toml <<TOML
[model]
default_provider = "mock"
default_model = "mock-1"

[providers.mock]
kind = "mock"

[runtime]
max_tool_rounds = 6
run_timeout_secs = 60
db_path = "rawmate.db"

[directory]
snapshot_path = "snapshot.json.gz"
TOML

  check_rc 0 "doctor passes with the directory snapshot configured" "$BINARY" doctor --config ./healthy.toml
  check_contains "doctor reports the snapshot company count" "companies," "$BINARY" doctor --config ./healthy.toml

  run "$BINARY" matching rank --config ./mock-only.toml --criteria ./criteria.json --snapshot ./snapshot.json.gz --limit 3
  if [ "$RC" -eq 0 ] && printf '%s' "$OUT" | python3 -c '
import json, sys
d = json.load(sys.stdin)
assert d["total"] == d["eligible_total"] + d["excluded_total"]
assert len(d["results"]) == 3
assert any(r["score"] > 0 and not r["excluded"] for r in d["results"])
' 2>/dev/null; then
    pass "matching rank pages results with scores and exclusion reasons"
  else
    fail "matching rank did not return the expected ranking"
    printf '%s\n' "$OUT" | sed 's/^/        /'
  fi

  run "$BINARY" directory --config ./healthy.toml --query soap --country IN --limit 3
  if [ "$RC" -eq 0 ] && printf '%s' "$OUT" | python3 -c '
import json, sys
d = json.load(sys.stdin)
assert d["count"] >= 1
assert any("soap" in r["company_name"].lower() for r in d["results"])
' 2>/dev/null; then
    pass "directory search returns real snapshot matches"
  else
    fail "directory search did not return snapshot matches"
    printf '%s\n' "$OUT" | sed 's/^/        /'
  fi
else
  skip "matching rank (no directory snapshot; pass --snapshot PATH)"
  skip "directory search (no directory snapshot; pass --snapshot PATH)"
fi

# matching without any snapshot must fail clearly, even when one exists elsewhere
run "$BINARY" matching rank --config ./mock-only.toml --criteria ./criteria.json --limit 3
if [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF 'no directory snapshot'; then
  pass "matching rank fails clearly without a snapshot"
else
  fail "matching rank did not fail clearly without a snapshot"
  printf '%s\n' "$OUT" | sed 's/^/        /'
fi

# ---------------------------------------------------------------- summary

echo
echo "Summary: $PASS passed, $FAIL failed, $SKIP skipped"
if [ "$FAIL" -gt 0 ]; then
  exit 1
fi
exit 0