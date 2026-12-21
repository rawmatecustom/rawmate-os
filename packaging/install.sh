#!/usr/bin/env bash
# install.sh — install and smoke-test a RawMate OS portable package (macOS/Linux).
#
# Verifies SHA256SUMS.txt, runs init/install/doctor/directory/agent/workflow
# checks in a clean temporary HOME and working directory, then prints the next
# command. No Rust or build tools are required. The real user home is not used
# for validation.
#
# Usage:
#   ./install.sh [--destination DIR] [--keep-temp] [--skip-smoke]
#
# Exit codes: 0 = success, 1 = validation failure, 2 = wrong package/prerequisites.

set -euo pipefail

if [ -z "${BASH_VERSION:-}" ]; then
  exec bash "$0" "$@"
fi

usage() {
  cat <<'EOF'
RawMate OS installer (macOS/Linux)

Usage: ./install.sh [options]

Options:
  -d, --destination DIR   Install/validate DIR (default: this folder)
      --keep-temp         Keep the temporary validation folder and print its path
      --skip-smoke        Verify checksums and print the next command without smoke tests
  -h, --help              Show this help

The package must contain a native "rawmate" binary for this platform. Windows
packages contain rawmate.exe and should use install.ps1 instead.
EOF
}

DEST=""
KEEP_TEMP=0
SKIP_SMOKE=0

while [ $# -gt 0 ]; do
  case "$1" in
    -d|--destination)
      [ $# -ge 2 ] || { echo "error: $1 needs a directory argument" >&2; exit 2; }
      DEST="$2"
      shift 2
      ;;
    --destination=*)
      DEST="${1#*=}"
      shift
      ;;
    --keep-temp)
      KEEP_TEMP=1
      shift
      ;;
    --skip-smoke)
      SKIP_SMOKE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$SCRIPT_DIR"
chmod +x "$ROOT/install.sh" "$ROOT/rawmate" 2>/dev/null || true

fail() {
  echo "INSTALL FAILED: $*" >&2
  exit 1
}

wrong_package() {
  echo "This package has no native macOS/Linux 'rawmate' binary." >&2
  echo "Windows packages contain rawmate.exe and should be installed with install.ps1 on Windows." >&2
  echo "On macOS/Linux, use the matching RawMate-OS-*-linux-x64.zip (or a macOS build) and run this installer there." >&2
  exit 2
}

if [ -n "$DEST" ]; then
  mkdir -p "$DEST"
  DEST="$(cd -- "$DEST" && pwd)"
  case "$DEST/" in
    "$ROOT"/*)
      echo "error: destination cannot be inside the package folder" >&2
      exit 2
      ;;
  esac
  case "$ROOT/" in
    "$DEST"/*)
      echo "error: package folder cannot be inside the destination" >&2
      exit 2
      ;;
  esac
  if [ "$DEST" != "$ROOT" ]; then
    cp -a "$ROOT/." "$DEST/"
    ROOT="$DEST"
    chmod +x "$ROOT/install.sh" "$ROOT/rawmate" 2>/dev/null || true
  fi
fi

echo "RawMate OS installer"
echo "  package folder: $ROOT"

for relative in \
  rawmate.toml \
  data/directory-snapshot.json.gz \
  agents/mock-echo/agent.json \
  workflows/demo-echo.json \
  START-HERE.txt \
  SHA256SUMS.txt
do
  if [ ! -f "$ROOT/$relative" ]; then
    echo "INSTALL FAILED: missing $relative" >&2
    exit 1
  fi
done

if [ -x "$ROOT/rawmate" ]; then
  BIN="$ROOT/rawmate"
  BIN_NAME="rawmate"
elif [ -x "$ROOT/rawmate.exe" ] && uname -s | grep -Eq '^(MINGW|MSYS|CYGWIN)'; then
  BIN="$ROOT/rawmate.exe"
  BIN_NAME="rawmate.exe"
else
  wrong_package
fi

if command -v sha256sum >/dev/null 2>&1; then
  if ! (cd "$ROOT" && sha256sum --quiet -c SHA256SUMS.txt); then
    echo "INSTALL FAILED: checksum verification failed; run 'sha256sum -c SHA256SUMS.txt' in $ROOT" >&2
    exit 1
  fi
elif command -v shasum >/dev/null 2>&1; then
  if ! (cd "$ROOT" && shasum -a 256 -c SHA256SUMS.txt >/dev/null); then
    echo "INSTALL FAILED: checksum verification failed; run 'shasum -a 256 -c SHA256SUMS.txt' in $ROOT" >&2
    exit 1
  fi
else
  echo "INSTALL FAILED: neither sha256sum nor shasum is available" >&2
  exit 1
fi
echo "PASS  checksums verified"

TMP_ROOT=""
SUCCESS=0
cleanup() {
  if [ "$KEEP_TEMP" -eq 1 ] || [ "$SUCCESS" -ne 1 ]; then
    echo "Temp validation folder kept: $TMP_ROOT" >&2
  else
    rm -rf "$TMP_ROOT"
  fi
}
trap cleanup EXIT

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/rawmate-install.XXXXXX")"
HOME_DIR="$TMP_ROOT/home"
WORK="$TMP_ROOT/work"
INIT_CHECK="$TMP_ROOT/init-check"
mkdir -p "$HOME_DIR" "$WORK" "$INIT_CHECK"
# Work on a full copy so the smoke test proves the packaged contents, not the
# folder the installer was launched from.
cp -a "$ROOT/." "$WORK/"

OLD_HOME="${HOME-}"
OLD_USERPROFILE="${USERPROFILE-}"
export HOME="$HOME_DIR"
if [ -n "${OLD_USERPROFILE}" ]; then export USERPROFILE="$HOME_DIR"; fi
# Remove RAWMATE_* overrides so the bundled config is what gets tested.
while IFS= read -r name; do
  [ -n "$name" ] && unset "$name"
done < <(compgen -e | grep '^RAWMATE_' || true)

pass() { echo "PASS  $*"; }
fail_step() {
  echo "FAIL  $*" >&2
  exit 1
}

run_in() {
  local dir="$1"
  shift
  (cd "$dir" && "$@")
}

assert_contains() {
  local text="$1" needle="$2" description="$3"
  case "$text" in
    *"$needle"*) ;;
    *) fail_step "$description (missing: $needle)" ;;
  esac
}

assert_json() {
  local text="$1" pattern="$2" description="$3"
  if ! printf '%s' "$text" | grep -Eiq "$pattern"; then
    fail_step "$description (missing JSON pattern: $pattern)"
  fi
}

if [ "$SKIP_SMOKE" -eq 0 ]; then
  echo "Smoke test in a clean temporary HOME/CWD..."
  echo "  temp HOME: $HOME_DIR"

  # 1. init in a separate clean directory.
  if ! init_out="$(run_in "$INIT_CHECK" "$BIN" init 2>&1)"; then
    printf '%s\n' "$init_out" >&2
    fail_step "init failed"
  fi
  if [ ! -f "$INIT_CHECK/rawmate.toml" ]; then
    fail_step "init did not create rawmate.toml"
  fi
  pass "init created rawmate.toml in a clean temp directory"

  # 2. Use the packaged mock config in the clean work copy.
  cp "$ROOT/rawmate.toml" "$WORK/rawmate.toml"
  CONFIG="$WORK/rawmate.toml"

  # 3. install creates a local installation identity in the clean HOME.
  if ! install_out="$(run_in "$WORK" "$BIN" install --config "$CONFIG" 2>&1)"; then
    printf '%s\n' "$install_out" >&2
    fail_step "install failed"
  fi
  assert_contains "$install_out" "installation:" "install output"
  assert_contains "$install_out" "sync: offline" "install output"
  pass "install created an offline installation identity"

  # 4. doctor must pass with the mock provider and bundled snapshot.
  if ! doctor_out="$(run_in "$WORK" "$BIN" doctor --config "$CONFIG" 2>&1)"; then
    printf '%s\n' "$doctor_out" >&2
    fail_step "doctor failed"
  fi
  assert_contains "$doctor_out" "storage: OK" "doctor output"
  assert_contains "$doctor_out" "provider mock:" "doctor output"
  assert_contains "$doctor_out" "directory: OK" "doctor output"
  pass "doctor passed with mock provider + directory snapshot"

  # 5. Directory search returns a real snapshot match.
  if ! directory_out="$(run_in "$WORK" "$BIN" directory --config "$CONFIG" --query soap --country IN --limit 3 2>&1)"; then
    printf '%s\n' "$directory_out" >&2
    fail_step "directory search failed"
  fi
  assert_json "$directory_out" '"count"[[:space:]]*:[[:space:]]*[1-9]' "directory count"
  assert_json "$directory_out" '"company_name"[[:space:]]*:[[:space:]]*"[^"]*soap' "directory soap match"
  pass "directory search returned a soap match from the bundled snapshot"

  # 6. Mock agent run.
  if ! agent_out="$(run_in "$WORK" "$BIN" run --config "$CONFIG" --agent "$WORK/agents/mock-echo/agent.json" 'hello from RawMate OS installer' 2>&1)"; then
    printf '%s\n' "$agent_out" >&2
    fail_step "agent run failed"
  fi
  assert_json "$agent_out" '"provider"[[:space:]]*:[[:space:]]*"mock"' "agent provider"
  assert_json "$agent_out" '"answer"[[:space:]]*:[[:space:]]*"mock response:' "agent mock answer"
  assert_json "$agent_out" '"run_id"[[:space:]]*:[[:space:]]*"[^"]+"' "agent run_id"
  pass "mock agent run completed"

  # 7. Packaged workflow: validate, then run to completion.
  WORKFLOW="$WORK/workflows/demo-echo.json"
  if ! validate_out="$(run_in "$WORK" "$BIN" workflow validate --config "$CONFIG" "$WORKFLOW" 2>&1)"; then
    printf '%s\n' "$validate_out" >&2
    fail_step "workflow validate failed"
  fi
  assert_json "$validate_out" '"valid"[[:space:]]*:[[:space:]]*true' "workflow valid"
  pass "workflow manifest valid"

  if ! workflow_out="$(run_in "$WORK" "$BIN" workflow run --config "$CONFIG" --store "$WORK/workflows/store" "$WORKFLOW" --input 'message=hello workflow' 2>&1)"; then
    printf '%s\n' "$workflow_out" >&2
    fail_step "workflow run failed"
  fi
  assert_json "$workflow_out" '"status"[[:space:]]*:[[:space:]]*"completed"' "workflow status"
  assert_json "$workflow_out" '"confirmed"' "workflow output"
  pass "workflow run completed"

  # 8. Confirm the actual installed folder (not just the temp copy) runs.
  if ! actual_out="$(cd "$ROOT" && HOME="$HOME_DIR" "$BIN" doctor --config "$ROOT/rawmate.toml" 2>&1)"; then
    printf '%s\n' "$actual_out" >&2
    fail_step "installed folder doctor failed"
  fi
  assert_contains "$actual_out" "directory: OK" "installed folder doctor output"
  pass "installed folder passes doctor"
else
  echo "Smoke tests skipped (--skip-smoke)."
fi

SUCCESS=1

echo
echo "INSTALL COMPLETE"
echo "  Location: $ROOT"
if [ "$SKIP_SMOKE" -eq 0 ]; then
  echo "  Smoke:    init, install, doctor, directory search, mock agent run, workflow run (clean temp HOME)"
fi
echo
echo "Next step (macOS/Linux):"
echo "  cd \"$ROOT\""
echo "  ./$BIN_NAME run --agent ./agents/mock-echo/agent.json \"hello\""
echo "  ./$BIN_NAME doctor"
echo
echo "The bundled config uses the mock provider: no API key or network is needed."
if [ "$SKIP_SMOKE" -eq 0 ]; then
  echo "This build has no separate \`rawmate demo\` command; the installer ran the packaged directory + workflow smoke instead."
else
  echo "This build has no separate \`rawmate demo\` command; smoke tests were skipped (--skip-smoke)."
fi
