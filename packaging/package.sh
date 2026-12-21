#!/usr/bin/env bash
# package.sh — build a RawMate OS portable zip (macOS/Linux).
#
# The buyer does not need Rust. This script only assembles and zips a
# prebuilt binary for the target OS; it does not compile anything.
#
# Usage:
#   ./packaging/package.sh [--binary PATH] [--snapshot PATH] [--version X.Y.Z]
#                          [--platform windows-x64|linux-x64|macos-arm64|macos-x64]
#                          [--out DIR] [--keep-stage]
#
# Examples:
#   ./packaging/package.sh --binary target/release/rawmate --platform linux-x64
#   ./packaging/package.sh --binary target/release/rawmate.exe --platform windows-x64
#
# Output: dist/RawMate-OS-<version>-<platform>.zip containing one portable
# folder with the binary, rawmate.toml (mock provider), the directory snapshot,
# a mock agent, a workflow smoke, START-HERE.txt, both installers, PACKAGE-INFO,
# and SHA256SUMS.txt.

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PACKAGING_DIR="$SCRIPT_DIR"
REPO_ROOT="$(cd -- "$PACKAGING_DIR/.." && pwd)"

VERSION="0.1.0"
PLATFORM=""
ARCH=""
BINARY=""
SNAPSHOT="$REPO_ROOT/data/directory-snapshot.json.gz"
OUT="$REPO_ROOT/dist"
KEEP_STAGE=0
COMMIT_OVERRIDE=""

usage() {
  cat <<'EOF'
Build a RawMate OS portable zip.

Usage: packaging/package.sh [options]

Options:
  --binary PATH       Prebuilt rawmate/rawmate.exe to package
                      (default: target/release/rawmate[.exe] for the platform)
  --snapshot PATH     Directory snapshot .json/.json.gz
                      (default: data/directory-snapshot.json.gz)
  --version X.Y.Z     Package version (default: 0.1.0)
  --platform PLATFORM windows-x64, linux-x64, macos-arm64, or macos-x64
                      (default: detect the current OS/arch)
  --arch ARCH         Override the archive arch suffix (x64/arm64)
  --out DIR           Output directory (default: dist)
  --keep-stage        Keep the uncompressed staging folder
  -h, --help          Show this help

The script does not run cargo/build commands and does not publish anything.
Creating/uploading a GitHub release or release asset still needs release
credentials.
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --binary) [ $# -ge 2 ] || { echo "error: --binary needs a path" >&2; exit 2; }; BINARY="$2"; shift 2 ;;
    --snapshot) [ $# -ge 2 ] || { echo "error: --snapshot needs a path" >&2; exit 2; }; SNAPSHOT="$2"; shift 2 ;;
    --version) [ $# -ge 2 ] || { echo "error: --version needs a value" >&2; exit 2; }; VERSION="$2"; shift 2 ;;
    --platform) [ $# -ge 2 ] || { echo "error: --platform needs a value" >&2; exit 2; }; PLATFORM="$2"; shift 2 ;;
    --arch) [ $# -ge 2 ] || { echo "error: --arch needs a value" >&2; exit 2; }; ARCH="$2"; shift 2 ;;
    --out) [ $# -ge 2 ] || { echo "error: --out needs a directory" >&2; exit 2; }; OUT="$2"; shift 2 ;;
    --commit) [ $# -ge 2 ] || { echo "error: --commit needs a value" >&2; exit 2; }; COMMIT_OVERRIDE="$2"; shift 2 ;;
    --keep-stage) KEEP_STAGE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

size_of() {
  if stat -c %s "$1" >/dev/null 2>&1; then
    stat -c %s "$1"
  else
    stat -f %z "$1"
  fi
}

# Normalize platform names and detect a default when omitted.
if [ -z "$PLATFORM" ]; then
  os="$(uname -s)"
  machine="$(uname -m)"
  case "$os" in
    MINGW*|MSYS*|CYGWIN*)
      PLATFORM="windows-x64"
      ;;
    Darwin*)
      case "$machine" in
        arm64|aarch64) PLATFORM="macos-arm64" ;;
        x86_64|amd64) PLATFORM="macos-x64" ;;
        *) echo "error: unsupported macOS arch: $machine" >&2; exit 2 ;;
      esac
      ;;
    Linux*)
      case "$machine" in
        arm64|aarch64) PLATFORM="linux-arm64" ;;
        x86_64|amd64) PLATFORM="linux-x64" ;;
        *) echo "error: unsupported Linux arch: $machine" >&2; exit 2 ;;
      esac
      ;;
    *)
      echo "error: cannot detect platform from '$os'; pass --platform" >&2
      exit 2
      ;;
  esac
fi

# Accept short names like "windows"/"linux"/"macos".
case "$PLATFORM" in
  windows) PLATFORM="windows-x64" ;;
  linux) PLATFORM="linux-x64" ;;
  macos) PLATFORM="macos-arm64" ;;
esac

if [ -n "$ARCH" ]; then
  case "$PLATFORM" in
    windows-*) PLATFORM="windows-$ARCH" ;;
    linux-*) PLATFORM="linux-$ARCH" ;;
    macos-*) PLATFORM="macos-$ARCH" ;;
  esac
fi

case "$PLATFORM" in
  windows-x64|linux-x64|macos-arm64|macos-x64|linux-arm64) ;;
  *) echo "error: unsupported platform '$PLATFORM'" >&2; exit 2 ;;
esac

if [ -z "$BINARY" ]; then
  if [ "$PLATFORM" = "windows-x64" ]; then
    BINARY="$REPO_ROOT/target/release/rawmate.exe"
  else
    BINARY="$REPO_ROOT/target/release/rawmate"
  fi
fi

if [ ! -f "$BINARY" ]; then
  echo "error: prebuilt binary not found: $BINARY" >&2
  echo "Build it on the target OS (cargo build --release -p rawmate-cli) or pass --binary PATH." >&2
  echo "Packaging does not require Rust for the buyer; packaging on a machine without Rust needs a prebuilt binary." >&2
  exit 2
fi

if [ ! -f "$SNAPSHOT" ]; then
  echo "error: directory snapshot not found: $SNAPSHOT" >&2
  echo "The package needs data/directory-snapshot.json.gz (or pass --snapshot PATH)." >&2
  exit 2
fi

if ! gzip -t "$SNAPSHOT" >/dev/null 2>&1; then
  echo "error: snapshot is not valid gzip data: $SNAPSHOT" >&2
  exit 2
fi

BIN_NAME="rawmate"
[ "$PLATFORM" = "windows-x64" ] && BIN_NAME="rawmate.exe"

# Basic platform sanity check for the Windows build (MZ header).
if [ "$PLATFORM" = "windows-x64" ]; then
  magic="$(head -c 2 "$BINARY" | od -An -tx1 | tr -d ' \n')"
  if [ "$magic" != "4d5a" ]; then
    echo "error: $BINARY does not look like a Windows PE executable (missing MZ header)" >&2
    exit 2
  fi
else
  magic="$(head -c 4 "$BINARY" | od -An -tx1 | tr -d ' \n')"
  case "$magic" in
    7f454c46) ;; # ELF
    feedfacf|cffaedfe|cafebabe|bebcafe) ;; # Mach-O 64/32, universal/fat
    *) echo "warning: $BINARY does not look like an ELF/Mach-O binary; continuing" >&2 ;;
  esac
fi

COMMIT="${COMMIT_OVERRIDE:-$(git -C "$REPO_ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)}"
BUILT_UTC="$(date -u +'%Y-%m-%dT%H:%M:%SZ')"

FOLDER="RawMate-OS-$VERSION-$PLATFORM"
mkdir -p "$OUT"
OUT="$(cd -- "$OUT" && pwd)"
STAGE_PARENT="${TMPDIR:-/tmp}/rawmate-package-stage.$$"
STAGE="$STAGE_PARENT/$FOLDER"
ZIP="$OUT/RawMate-OS-$VERSION-$PLATFORM.zip"

rm -rf "$STAGE_PARENT"
mkdir -p "$STAGE/data" "$STAGE/agents/mock-echo" "$STAGE/workflows"

cp "$BINARY" "$STAGE/$BIN_NAME"
cp "$SNAPSHOT" "$STAGE/data/directory-snapshot.json.gz"
cp "$PACKAGING_DIR/rawmate.toml" "$STAGE/rawmate.toml"
cp "$PACKAGING_DIR/START-HERE.txt" "$STAGE/START-HERE.txt"
cp "$PACKAGING_DIR/install.ps1" "$STAGE/install.ps1"
cp "$PACKAGING_DIR/install.sh" "$STAGE/install.sh"
cp "$PACKAGING_DIR/agents/mock-echo/agent.json" "$STAGE/agents/mock-echo/agent.json"
cp "$PACKAGING_DIR/agents/mock-echo/system_prompt.md" "$STAGE/agents/mock-echo/system_prompt.md"
cp "$PACKAGING_DIR/workflows/demo-echo.json" "$STAGE/workflows/demo-echo.json"
chmod +x "$STAGE/install.sh" "$STAGE/$BIN_NAME" 2>/dev/null || true

BINARY_SHA="$(sha256_of "$STAGE/$BIN_NAME")"
SNAPSHOT_SHA="$(sha256_of "$STAGE/data/directory-snapshot.json.gz")"
BINARY_SIZE="$(size_of "$STAGE/$BIN_NAME")"
SNAPSHOT_SIZE="$(size_of "$STAGE/data/directory-snapshot.json.gz")"

cat > "$STAGE/PACKAGE-INFO.txt" <<EOF
RawMate OS $VERSION — $PLATFORM portable package
Build commit: $COMMIT
Built (UTC): $BUILT_UTC

Binary: $BIN_NAME ($BINARY_SIZE bytes)
  sha256: $BINARY_SHA
Directory snapshot: data/directory-snapshot.json.gz ($SNAPSHOT_SIZE bytes)
  sha256: $SNAPSHOT_SHA

Contents: prebuilt binary, rawmate.toml (mock provider, no API key),
directory snapshot, mock agent, workflow smoke, START-HERE.txt, install.ps1,
install.sh, PACKAGE-INFO.txt, SHA256SUMS.txt.

No Rust toolchain is required to install or run this package.

Publishing note: creating or uploading a GitHub release/release asset (and any
code signing or notarization) requires maintainer release credentials, such as
a token with release permissions or signing credentials. This build step does
not publish, deploy, upload, or apply migrations.
EOF

# Checksums for every file except SHA256SUMS.txt itself.
(
  cd "$STAGE"
  find . -type f ! -name SHA256SUMS.txt -print | sort | while IFS= read -r path; do
    relative="${path#./}"
    printf '%s  %s\n' "$(sha256_of "$path")" "$relative"
  done
) > "$STAGE/SHA256SUMS.txt"

mkdir -p "$OUT"
rm -f "$ZIP"
if command -v zip >/dev/null 2>&1; then
  ( cd "$STAGE_PARENT" && zip -r -q "$ZIP" "$FOLDER" )
elif command -v python3 >/dev/null 2>&1; then
  # MSYS/bash passes /c/... paths to Python, which does not understand them.
  # Convert to a Windows path when cygpath is available.
  PY_ZIP="$(cygpath -w "$ZIP" 2>/dev/null || printf '%s' "$ZIP")"
  PY_FOLDER="$(cygpath -w "$FOLDER" 2>/dev/null || printf '%s' "$FOLDER")"
  ( cd "$STAGE_PARENT" && python3 -c '
import os, sys, zipfile
zip_path, folder = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(zip_path, "w", zipfile.ZIP_DEFLATED) as zf:
    for root, dirs, files in os.walk(folder):
        for name in files:
            full = os.path.join(root, name)
            arc = os.path.relpath(full, os.path.dirname(folder))
            zf.write(full, arc)
' "$PY_ZIP" "$PY_FOLDER" )
else
  echo "error: neither 'zip' nor python3 is available to create the archive" >&2
  exit 2
fi

ZIP_SHA="$(sha256_of "$ZIP")"
ZIP_SIZE="$(size_of "$ZIP")"

if [ "$KEEP_STAGE" -eq 1 ]; then
  echo "Staged folder: $STAGE"
else
  rm -rf "$STAGE_PARENT"
fi

echo "Package:  $ZIP"
echo "Size:     $ZIP_SIZE bytes"
echo "SHA-256:  $ZIP_SHA"
echo "Folder:   $FOLDER/"
echo
echo "Extract the zip, then run install.ps1 (Windows) or install.sh (macOS/Linux)."
echo "The installer verifies SHA256SUMS.txt and runs the clean offline smoke test."
echo
echo "Publishing note: publishing this zip as a GitHub release/asset needs"
echo "maintainer release credentials. This script does not publish or upload."