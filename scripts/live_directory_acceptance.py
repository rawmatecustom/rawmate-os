#!/usr/bin/env python3
"""Live-directory acceptance harness for `rawmate directory` and the
directory_search / company_profile tools.

Uses the real 30,418-company snapshot plus a local mock HTTP directory server:

* the mock server serves the snapshot, its SHA-256 sidecar, plain JSON, and
  404/500/429/oversize error routes;
* the harness downloads the snapshot over HTTP and verifies the checksum, then
  runs the Rust tool-level acceptance test against the same server
  (download + error paths + both tools with the real snapshot);
* the harness runs a CLI matrix covering search, hard filters, offset
  pagination at two page sizes, profile by id/slug/domain, empty results,
  limit clamping, and error paths. Profile results are compared field-for-field
  against the snapshot JSON (an independent oracle).

The CLI is snapshot-file based by design (offline-first). The mock HTTP server
is the distribution/discovery path: it produces the snapshot the CLI consumes
and exercises the directory crate's download/checksum/error handling. Nothing
here calls the shared RawMate API, so the harness is not exposed to API 429s.

Usage:
    python3 scripts/live_directory_acceptance.py [--snapshot PATH] [--keep]
                                                  [--skip-build] [--verbose]

Exit codes: 0 = all checks passed, 1 = at least one check failed,
2 = setup/preflight error (missing snapshot, build failure).
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[1]
DEFAULT_SNAPSHOT = REPO / "data" / "directory-snapshot.json.gz"
BINARY = REPO / "target" / "debug" / ("rawmate.exe" if os.name == "nt" else "rawmate")
EXPECTED_COMPANIES = 30_418
TOOL_TEST = "live_directory_tools"
TOOL_TEST_NAME = "live_directory_tools_acceptance"
_UNSET = object()


def toml_path(path: Path) -> str:
    """Render a path for a TOML basic string (forward slashes on Windows)."""
    return str(path).replace("\\", "/")


def base_config_text(db_path: Path) -> str:
    """Minimal keyless config: mock provider + isolated SQLite path."""
    return (
        "[model]\n"
        'default_provider = "mock"\n'
        'default_model = "mock-1"\n'
        "\n"
        "[providers.mock]\n"
        'kind = "mock"\n'
        "\n"
        f'[runtime]\ndb_path = "{toml_path(db_path)}"\n'
    )


# --------------------------------------------------------------------------
# checks
# --------------------------------------------------------------------------


class Checks:
    def __init__(self) -> None:
        self.passed = 0
        self.failed = 0
        self.failures: list[tuple[str, str]] = []

    def check(self, name: str, ok: bool, detail: str = "") -> None:
        if ok:
            self.passed += 1
            print(f"  PASS  {name}")
        else:
            self.failed += 1
            self.failures.append((name, detail))
            print(f"  FAIL  {name}" + (f": {detail}" if detail else ""))

    def eq(self, name: str, actual: Any, expected: Any) -> None:
        self.check(name, actual == expected, f"expected {expected!r}, got {actual!r}")

    def contains(self, name: str, haystack: str, needle: str) -> None:
        self.check(name, needle in haystack, f"missing {needle!r}")


# --------------------------------------------------------------------------
# mock HTTP directory server
# --------------------------------------------------------------------------


class _QuietServer(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request: Any, client_address: Any) -> None:
        # The download helper aborts early on a size/checksum error, so the
        # client may close before the response body is fully written.
        exc = sys.exc_info()[1]
        if isinstance(exc, (BrokenPipeError, ConnectionResetError)):
            return
        super().handle_error(request, client_address)


def _make_handler(payloads: dict[str, tuple[bytes, str]]):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:  # noqa: N802 (http.server API)
            if self.path in payloads:
                body, ctype = payloads[self.path]
                self._send(200, body, ctype)
            elif self.path == "/error/oversize":
                self._send(200, b"x" * (2 * 1024 * 1024), "application/octet-stream")
            elif self.path.startswith("/error/"):
                try:
                    code = int(self.path.rsplit("/", 1)[1])
                except ValueError:
                    code = 404
                self._send(code, b"error", "text/plain")
            else:
                self._send(404, b"not found", "text/plain")

        def _send(self, code: int, body: bytes, ctype: str) -> None:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:
            pass

    return Handler


class MockDirectoryServer:
    def __init__(self, gz: bytes, plain: bytes) -> None:
        self.sha256 = hashlib.sha256(gz).hexdigest()
        payloads = {
            "/snapshot.json.gz": (gz, "application/gzip"),
            "/snapshot.json.gz.sha256": (
                f"{self.sha256}  snapshot.json.gz\n".encode(),
                "text/plain",
            ),
            "/snapshot.json": (plain, "application/json"),
        }
        self.httpd = _QuietServer(("127.0.0.1", 0), _make_handler(payloads))
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()
        self.base_url = f"http://127.0.0.1:{self.httpd.server_address[1]}"

    def stop(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


def http_get(url: str, timeout: float = 30.0) -> tuple[int, bytes, dict[str, str]]:
    request = urllib.request.Request(url, headers={"Accept": "*/*"})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            headers = {k.lower(): v for k, v in response.headers.items()}
            return response.status, response.read(), headers
    except urllib.error.HTTPError as exc:
        headers = {k.lower(): v for k, v in exc.headers.items()}
        return exc.code, exc.read(), headers


# --------------------------------------------------------------------------
# CLI runner
# --------------------------------------------------------------------------


class Cli:
    def __init__(self, checks: Checks, tmp: Path, verbose: bool = False) -> None:
        self.checks = checks
        self.tmp = tmp
        self.verbose = verbose
        self.base_config = tmp / "base.toml"
        self.base_config.write_text(base_config_text(tmp / "base.db"))

    def run(
        self,
        args: list[str],
        snapshot: Any = _UNSET,
        config: Path | None = None,
        expect: int = 0,
        env_extra: dict[str, str | None] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        env.pop("RAWMATE_DIRECTORY_SNAPSHOT", None)
        if snapshot is not _UNSET and snapshot is not None:
            env["RAWMATE_DIRECTORY_SNAPSHOT"] = str(snapshot)
        if env_extra:
            for key, value in env_extra.items():
                if value is None:
                    env.pop(key, None)
                else:
                    env[key] = value
        cfg = config or self.base_config
        cmd = [str(BINARY), "--config", str(cfg), *args]
        if self.verbose:
            print(
                "    $ "
                + " ".join(cmd)
                + f"   (snapshot={env.get('RAWMATE_DIRECTORY_SNAPSHOT', '<unset>')})"
            )
        proc = subprocess.run(
            cmd,
            cwd=self.tmp,
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )
        label = " ".join(args)
        if expect == 0 and proc.returncode != 0:
            self.checks.check(
                f"exit 0: {label}",
                False,
                f"exit {proc.returncode}\nstdout: {proc.stdout[-2000:]}\nstderr: {proc.stderr[-2000:]}",
            )
        elif expect != 0 and proc.returncode == 0:
            self.checks.check(f"exit != 0: {label}", False, "unexpected success")
        return proc

    def directory(
        self,
        *args: str,
        snapshot: Any = _UNSET,
        config: Path | None = None,
        expect: int = 0,
        env_extra: dict[str, str | None] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        return self.run(
            ["directory", *args],
            snapshot=snapshot,
            config=config,
            expect=expect,
            env_extra=env_extra,
        )

    def search(
        self,
        snapshot: Any,
        query: str,
        **filters: Any,
    ) -> dict[str, Any]:
        args = ["--query", query]
        for key, value in filters.items():
            args += [f"--{key.replace('_', '-')}", str(value)]
        proc = self.directory(*args, snapshot=snapshot, expect=0)
        return self._json(proc, args)

    def profile(self, snapshot: Any, key: str) -> dict[str, Any]:
        proc = self.directory("--profile", key, snapshot=snapshot, expect=0)
        return self._json(proc, ["--profile", key])

    @staticmethod
    def _json(proc: subprocess.CompletedProcess[str], args: list[str]) -> dict[str, Any]:
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError as exc:
            return {"count": -1, "results": [], "_error": f"{exc}: {proc.stdout[:500]}"}
        if not isinstance(data, dict):
            return {"count": -1, "results": [], "_error": "output is not a JSON object"}
        return data


# --------------------------------------------------------------------------
# independent snapshot oracles
# --------------------------------------------------------------------------


def profile_matches(doc: dict[str, Any], company: dict[str, Any]) -> tuple[bool, str]:
    """Compare a profile result with the snapshot record.

    Accepts both shapes: the CLI's bare company object (with `score: null`) and
    the tool's `{"found": true, "company": {...}}` wrapper. The snapshot may
    omit optional keys that the Company model defaults to null
    (description/url), which are tolerated.
    """
    if not isinstance(doc, dict):
        return False, "profile output is not an object"
    candidate = doc.get("company") if doc.get("found") is True else doc
    if not isinstance(candidate, dict):
        return False, "profile object missing"
    got = {k: v for k, v in candidate.items() if k != "score"}
    for key, value in company.items():
        if got.get(key, None) != value:
            return False, f"{key}: {got.get(key)!r} != {value!r}"
    extras = set(got) - set(company) - {"description", "url"}
    if extras:
        return False, f"unexpected keys: {sorted(extras)}"
    for key in ("description", "url"):
        if key not in company and got.get(key) is not None:
            return False, f"{key} should be null, got {got.get(key)!r}"
    return True, ""


def satisfies(
    result: dict[str, Any],
    country: str | None = None,
    state: str | None = None,
    category: str | None = None,
    company_type: str | None = None,
) -> bool:
    if country is not None and result.get("country") != country:
        return False
    if state is not None and result.get("state_code") != state:
        return False
    if company_type is not None and result.get("company_type") != company_type:
        return False
    if category is not None:
        cats = [str(c).lower() for c in result.get("categories") or []]
        if not any(category.lower() in c for c in cats):
            return False
    return True


def all_satisfy(
    doc: dict[str, Any],
    **filters: str | None,
) -> tuple[bool, str]:
    results = doc.get("results")
    if not isinstance(results, list):
        return False, "results is not an array"
    for result in results:
        if not isinstance(result, dict) or not satisfies(result, **filters):
            return False, f"result fails filters: {json.dumps(result, sort_keys=True)[:500]}"
    return True, ""


def walk(
    cli: Cli,
    snapshot: Path,
    query: str,
    limit: int,
    **filters: str | None,
) -> list[dict[str, Any]]:
    pages: list[dict[str, Any]] = []
    offset = 0
    while True:
        doc = cli.search(snapshot, query, limit=limit, offset=offset, **filters)
        pages.append(doc)
        count = doc.get("count", -1)
        if count == 0:
            break
        if count < limit:
            break
        offset += limit
        if offset > 100_000:
            raise AssertionError("pagination did not terminate")
    return pages


def flatten(pages: list[dict[str, Any]]) -> tuple[list[str], list[int]]:
    ids: list[str] = []
    scores: list[int] = []
    for doc in pages:
        for result in doc.get("results", []):
            ids.append(result["id"])
            scores.append(result["score"])
    return ids, scores


# --------------------------------------------------------------------------
# phases
# --------------------------------------------------------------------------


def ensure_binary(checks: Checks, skip_build: bool) -> bool:
    if skip_build:
        ok = BINARY.is_file()
        checks.check("debug binary exists (--skip-build)", ok, str(BINARY))
        return ok

    print("  building rawmate CLI (debug, locked)...")
    proc = subprocess.run(
        ["cargo", "build", "-p", "rawmate-cli", "--locked"],
        cwd=REPO,
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        print(proc.stdout)
        print(proc.stderr, file=sys.stderr)
        checks.check("cargo build -p rawmate-cli --locked", False, "build failed")
        return False
    checks.check("cargo build -p rawmate-cli --locked", True)
    ok = BINARY.is_file()
    checks.check("debug binary exists", ok, str(BINARY))
    return ok


def run_server_checks(checks: Checks, server: MockDirectoryServer, gz: bytes, plain: bytes) -> None:
    status, body, _ = http_get(f"{server.base_url}/snapshot.json.gz")
    checks.eq("mock server serves the gz snapshot with 200", status, 200)
    checks.eq("mock server gz body is byte-identical to the snapshot", body, gz)

    status, sidecar, _ = http_get(f"{server.base_url}/snapshot.json.gz.sha256")
    checks.eq("mock server serves the sha256 sidecar with 200", status, 200)
    checks.eq(
        "mock server sidecar matches the snapshot sha256",
        sidecar.decode().split()[0],
        hashlib.sha256(gz).hexdigest(),
    )

    status, plain_body, _ = http_get(f"{server.base_url}/snapshot.json")
    checks.eq("mock server serves plain JSON with 200", status, 200)
    try:
        plain_doc = json.loads(plain_body)
    except json.JSONDecodeError:
        plain_doc = {}
    checks.eq(
        "mock server plain JSON has 30,418 companies",
        len(plain_doc.get("companies", [])),
        EXPECTED_COMPANIES,
    )

    for code in (404, 500, 429):
        status, _, _ = http_get(f"{server.base_url}/error/{code}")
        checks.eq(f"mock server returns {code} for /error/{code}", status, code)

    status, oversize, headers = http_get(f"{server.base_url}/error/oversize")
    checks.eq("mock server oversize route returns 200", status, 200)
    checks.check(
        "mock server oversize body exceeds 1 MiB",
        len(oversize) > 1024 * 1024,
        f"{len(oversize)} bytes",
    )
    checks.check(
        "mock server declares the oversize length",
        int(headers.get("content-length", 0)) > 1024 * 1024,
        headers.get("content-length", "missing"),
    )


def run_download_checks(
    checks: Checks, server: MockDirectoryServer, gz: bytes, tmp: Path
) -> Path:
    dest = tmp / "from-http.json.gz"
    status, body, _ = http_get(f"{server.base_url}/snapshot.json.gz")
    checks.eq("HTTP download status is 200", status, 200)
    dest.write_bytes(body)
    checks.eq(
        "HTTP download sha256 matches the sidecar",
        hashlib.sha256(body).hexdigest(),
        server.sha256,
    )
    with gzip.open(dest, "rt") as handle:
        doc = json.load(handle)
    checks.eq(
        "HTTP-downloaded snapshot has 30,418 companies",
        len(doc.get("companies", [])),
        EXPECTED_COMPANIES,
    )
    checks.eq("HTTP-downloaded snapshot version", doc.get("version"), 1)
    return dest


def run_tool_harness(
    checks: Checks, server: MockDirectoryServer, snapshot: Path, verbose: bool
) -> int:
    cmd = [
        "cargo",
        "test",
        "-p",
        "rawmate-cli",
        "--test",
        TOOL_TEST,
        "--",
        "--exact",
        TOOL_TEST_NAME,
        "--nocapture",
    ]
    env = os.environ.copy()
    env["RAWMATE_ACCEPTANCE_DIR_URL"] = server.base_url
    env["RAWMATE_ACCEPTANCE_SNAPSHOT"] = str(snapshot)
    if verbose:
        print("    $ " + " ".join(cmd))
    try:
        proc = subprocess.run(
            cmd,
            cwd=REPO,
            env=env,
            capture_output=True,
            text=True,
            timeout=600,
        )
    except subprocess.TimeoutExpired:
        checks.check("tool harness completes within 10 minutes", False, "timeout")
        return 0

    output = proc.stdout + proc.stderr
    match = re.search(r"TOOL ACCEPTANCE: PASS \((\d+) checks\)", output)
    if proc.returncode == 0 and match:
        checks.check(
            f"tool harness passes against the mock HTTP server ({match.group(1)} checks)",
            True,
        )
        return int(match.group(1))
    checks.check(
        "tool harness passes against the mock HTTP server",
        False,
        output[-8000:],
    )
    return 0


def run_cli_matrix(
    checks: Checks,
    cli: Cli,
    snapshot: Path,
    anil: dict[str, Any],
) -> None:
    # ---- doctor ----------------------------------------------------------
    proc = cli.run(["doctor"], snapshot=snapshot, expect=0)
    checks.contains(
        "doctor reports the loaded directory",
        proc.stdout,
        f"directory: OK ({EXPECTED_COMPANIES} companies,",
    )

    # ---- search anchor ---------------------------------------------------
    doc = cli.search(snapshot, "soap", country="IN", limit=10)
    checks.eq("soap/IN returns exactly 1 result", doc.get("count"), 1)
    results = doc.get("results", [])
    if results:
        checks.eq(
            "soap/IN returns Anil Soap Industries",
            results[0].get("company_name"),
            "Anil Soap Industries",
        )
        checks.eq("soap/IN result id", results[0].get("id"), anil["id"])
        checks.eq("soap/IN result country", results[0].get("country"), "IN")
        checks.check(
            "soap/IN result has a numeric score",
            isinstance(results[0].get("score"), int),
            repr(results[0].get("score")),
        )
    else:
        checks.check("soap/IN result has a numeric score", False, "no results")

    # ---- pagination: 50-row vs 10-row walks -------------------------------
    pages50 = walk(cli, snapshot, "soap", 50, country="US")
    ids50, scores50 = flatten(pages50)
    checks.eq(
        "soap/US page sizes are 50, 50, 20",
        [len(page.get("results", [])) for page in pages50],
        [50, 50, 20],
    )
    checks.eq("soap/US total is 120", len(ids50), 120)
    checks.eq("soap/US pagination has no duplicate ids", len(set(ids50)), 120)

    pages10 = walk(cli, snapshot, "soap", 10, country="US")
    ids10, scores10 = flatten(pages10)
    checks.eq("soap/US 10-row walk total", len(ids10), 120)
    checks.eq(
        "soap/US 50-row and 10-row walks agree (ids)", ids50, ids10
    )
    checks.eq(
        "soap/US 50-row and 10-row walks agree (scores)", scores50, scores10
    )

    empty = cli.search(snapshot, "soap", country="US", limit=50, offset=150)
    checks.eq("soap/US offset 150 is empty", empty.get("count"), 0)
    checks.eq("soap/US offset 150 results empty", empty.get("results"), [])

    # ---- offset slicing equals slices of a larger page ----------------------
    d20 = cli.search(snapshot, "soap", country="US", limit=20, offset=0)
    d10 = cli.search(snapshot, "soap", country="US", limit=10, offset=10)
    checks.eq(
        "limit 20 offset 0 results[10:] equals limit 10 offset 10",
        d20.get("results", [])[10:],
        d10.get("results", []),
    )
    d50 = cli.search(snapshot, "soap", country="US", limit=50, offset=0)
    d10b = cli.search(snapshot, "soap", country="US", limit=10, offset=40)
    checks.eq(
        "limit 50 offset 0 results[40:] equals limit 10 offset 40",
        d50.get("results", [])[40:],
        d10b.get("results", []),
    )

    # ---- hard filters ------------------------------------------------------
    doc = cli.search(
        snapshot, "packaging", country="US", state="NC",
        company_type="manufacturer", limit=50,
    )
    checks.eq("packaging/US/NC/manufacturer count", doc.get("count"), 2)
    ok, why = all_satisfy(
        doc, country="US", state="NC", company_type="manufacturer"
    )
    checks.check(
        "packaging/US/NC/manufacturer results satisfy every filter", ok, why
    )

    doc = cli.search(
        snapshot, "packaging", country="US", category="corrugated",
        company_type="manufacturer", limit=50,
    )
    checks.eq("packaging/US/corrugated/manufacturer count", doc.get("count"), 9)
    ok, why = all_satisfy(
        doc, country="US", category="corrugated", company_type="manufacturer"
    )
    checks.check(
        "packaging/US/corrugated/manufacturer results satisfy every filter",
        ok,
        why,
    )

    doc = cli.search(
        snapshot, "packaging", country="US", state="NC",
        category="corrugated", company_type="manufacturer", limit=50,
    )
    checks.eq(
        "intersected filters are ANDed (NC + corrugated + manufacturer)",
        doc.get("count"),
        0,
    )

    doc = cli.search(
        snapshot, "soap", country="IN", company_type="supplier", limit=10
    )
    checks.eq("soap/IN/supplier count", doc.get("count"), 1)
    if doc.get("results"):
        checks.eq(
            "soap/IN/supplier returns Anil Soap Industries",
            doc["results"][0].get("id"),
            anil["id"],
        )

    doc = cli.search(
        snapshot, "soap", country="IN", company_type="buyer", limit=10
    )
    checks.eq("soap/IN/buyer count", doc.get("count"), 0)

    # ---- limit clamping / empty / offset past end ---------------------------
    doc = cli.search(snapshot, "packaging", country="US", limit=100)
    checks.eq("limit 100 is clamped to 50", doc.get("limit"), 50)
    checks.eq("clamped limit returns 50 results", doc.get("count"), 50)

    doc = cli.search(snapshot, "packaging", country="US", limit=1)
    checks.eq("limit 1 stays 1", doc.get("limit"), 1)
    checks.eq("limit 1 returns 1 result", doc.get("count"), 1)

    doc = cli.search(snapshot, "zzzqqq123", country="US", limit=10)
    checks.eq("unknown query returns 0 results", doc.get("count"), 0)
    checks.eq("unknown query results empty", doc.get("results"), [])

    doc = cli.search(
        snapshot, "soap", country="US", limit=10, offset=100_000
    )
    checks.eq("offset past the end returns 0 results", doc.get("count"), 0)
    checks.eq("offset past the end echoes the offset", doc.get("offset"), 100_000)
    checks.eq("offset past the end results empty", doc.get("results"), [])

    # ---- profile: id, slug, domain; missing keys ---------------------------
    for label, key in (
        ("id", anil["id"]),
        ("slug", anil["slug"]),
        ("domain with scheme/www/path", "https://www.anilsoapindustries.co.in/about"),
    ):
        doc = cli.profile(snapshot, key)
        ok, why = profile_matches(doc, anil)
        checks.check(
            f"company profile by {label} returns the full snapshot record",
            ok,
            why,
        )

    doc = cli.profile(snapshot, "no-such-company")
    checks.eq("profile missing key returns found=false", doc.get("found"), False)
    checks.eq("profile missing key echoes the key", doc.get("key"), "no-such-company")

    doc = cli.profile(snapshot, "")
    checks.eq("profile empty key returns found=false", doc.get("found"), False)

    # ---- error paths -------------------------------------------------------
    missing = cli.tmp / "does-not-exist.json.gz"
    proc = cli.directory("--query", "soap", snapshot=missing, expect=1)
    checks.contains(
        "missing snapshot exits nonzero with a clear error",
        proc.stderr,
        "directory snapshot not found",
    )

    bad = cli.tmp / "bad.json"
    bad.write_text("{ not json")
    proc = cli.directory("--query", "soap", snapshot=bad, expect=1)
    checks.contains(
        "malformed snapshot exits nonzero with a clear error",
        proc.stderr,
        "invalid directory snapshot",
    )

    proc = cli.directory("--query", "soap", snapshot=None, config=cli.base_config, expect=1)
    checks.contains(
        "missing configuration exits nonzero with a clear error",
        proc.stderr,
        "directory snapshot not configured",
    )

    proc = cli.directory(snapshot=snapshot, expect=1)
    checks.contains(
        "missing --query exits nonzero with a clear error",
        proc.stderr,
        "--query is required",
    )

    # ---- config-driven snapshot path ---------------------------------------
    config_snapshot = cli.tmp / "snapshot.toml"
    config_snapshot.write_text(
        base_config_text(cli.tmp / "cfg.db")
        + "[directory]\nsnapshot_path = '"
        + toml_path(snapshot)
        + "'\n"
    )
    proc = cli.run(
        ["doctor"], snapshot=None, config=config_snapshot, expect=0
    )
    checks.contains(
        "doctor works with [directory] snapshot_path",
        proc.stdout,
        f"directory: OK ({EXPECTED_COMPANIES} companies,",
    )
    doc = cli.search(
        None, "soap", country="IN", limit=5, config=config_snapshot
    )
    checks.eq("config snapshot_path is used for search", doc.get("count"), 1)

    # ---- plain JSON snapshot ----------------------------------------------
    plain = cli.tmp / "snapshot.json"
    plain.write_bytes(gzip.decompress(snapshot.read_bytes()))
    plain_doc = json.loads(plain.read_text())
    checks.eq(
        "plain JSON snapshot has 30,418 companies",
        len(plain_doc.get("companies", [])),
        EXPECTED_COMPANIES,
    )
    proc = cli.run(["doctor"], snapshot=plain, expect=0)
    checks.contains(
        "doctor accepts a plain JSON snapshot",
        proc.stdout,
        f"directory: OK ({EXPECTED_COMPANIES} companies,",
    )
    doc = cli.search(plain, "soap", country="IN", limit=5)
    checks.eq("plain JSON snapshot search works", doc.get("count"), 1)


# --------------------------------------------------------------------------
# main
# --------------------------------------------------------------------------


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Live-directory acceptance for rawmate directory + directory tools."
    )
    parser.add_argument(
        "--snapshot",
        type=Path,
        default=DEFAULT_SNAPSHOT,
        help=f"gzipped directory snapshot (default: {DEFAULT_SNAPSHOT})",
    )
    parser.add_argument(
        "--keep", action="store_true", help="keep temporary artifacts and print their path"
    )
    parser.add_argument(
        "--skip-build", action="store_true", help="reuse target/debug/rawmate without building"
    )
    parser.add_argument(
        "--verbose", action="store_true", help="print every command and the Rust test output"
    )
    args = parser.parse_args()

    print("RawMate live-directory acceptance")
    print(f"  repo:     {REPO}")
    print(f"  snapshot: {args.snapshot}")

    if not args.snapshot.is_file():
        print(
            f"error: snapshot not found: {args.snapshot}\n"
            "hint: the 30,418-company snapshot is data/directory-snapshot.json.gz "
            "(a local, gitignored build artifact).",
            file=sys.stderr,
        )
        return 2
    raw = args.snapshot.read_bytes()
    if raw[:2] != b"\x1f\x8b":
        print("error: snapshot must be gzipped JSON (.json.gz)", file=sys.stderr)
        return 2
    try:
        with gzip.open(args.snapshot, "rt") as handle:
            snap = json.load(handle)
        companies = snap["companies"]
    except (OSError, KeyError, json.JSONDecodeError) as exc:
        print(f"error: cannot read snapshot: {exc}", file=sys.stderr)
        return 2
    if len(companies) != EXPECTED_COMPANIES:
        print(
            f"error: expected {EXPECTED_COMPANIES} companies, found {len(companies)}",
            file=sys.stderr,
        )
        return 2
    anil = next(
        (c for c in companies if c.get("slug") == "anil-soap-industries"), None
    )
    if anil is None:
        print("error: Anil Soap Industries not found in the snapshot", file=sys.stderr)
        return 2

    print(f"  companies: {len(companies)}")
    print(f"  sha256:    {hashlib.sha256(raw).hexdigest()}")
    print(f"  version:   {snap.get('version')}  generated_at: {snap.get('generated_at')}")

    checks = Checks()
    tool_checks = 0
    server: MockDirectoryServer | None = None
    tmp_ctx = tempfile.TemporaryDirectory(prefix="rawmate-live-directory-")
    tmp = Path(tmp_ctx.name)

    try:
        if not ensure_binary(checks, args.skip_build):
            return 1

        plain = gzip.decompress(raw)
        server = MockDirectoryServer(raw, plain)
        print(f"  mock server: {server.base_url}")

        print("\n[1/4] mock HTTP directory server")
        run_server_checks(checks, server, raw, plain)

        print("\n[2/4] HTTP download + checksum")
        snapshot_http = run_download_checks(checks, server, raw, tmp)

        print("\n[3/4] directory tools (Rust) against the mock HTTP server")
        tool_checks = run_tool_harness(checks, server, snapshot_http, args.verbose)

        print("\n[4/4] CLI matrix")
        cli = Cli(checks, tmp, verbose=args.verbose)
        run_cli_matrix(checks, cli, snapshot_http, anil)
    except subprocess.TimeoutExpired as exc:
        checks.check("harness subprocess completes", False, f"timeout: {exc}")
    finally:
        if server is not None:
            server.stop()
        if args.keep:
            print(f"\nkept temporary artifacts in {tmp}")
        else:
            tmp_ctx.cleanup()

    print()
    if checks.failed == 0:
        print(
            f"LIVE-DIRECTORY ACCEPTANCE: PASS "
            f"({checks.passed} Python checks + {tool_checks} tool checks, 0 failed)"
        )
        return 0
    print(
        f"LIVE-DIRECTORY ACCEPTANCE: FAIL "
        f"({checks.passed} passed, {checks.failed} failed, {tool_checks} tool checks)"
    )
    print("\nFailures:")
    for name, detail in checks.failures:
        print(f"  - {name}")
        if detail:
            print(f"    {detail}")
    return 1


if __name__ == "__main__":
    sys.exit(main())