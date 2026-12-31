# Packaging installer test results

Date: 2026-12-21 (UTC); packaged-binary re-check 2026-12-25
Binary/source base: `4bb395d` for the original installer matrix; the current
Windows package is the `b08ba06` rebuild (see below).
Packages:

- `dist/RawMate-OS-0.1.0-windows-x64.zip` (current, `b08ba06`, includes
  `rawmate demo buy`): 10,958,982 bytes,
  SHA-256 `2f91e34a26757886eb645eebb23e9e5669b41dcb7a4e0fe7346a110d6171d35a`.
  (The earlier `4bb395d` build was 10,591,024 bytes,
  SHA-256 `25168bed9d23b9d10be2270678b6551aa0f6412de2e079dcd2358479a33a108c`.)
- `dist/archive/RawMate-OS-0.1.0-linux-x64.zip` (the only Linux zip; pre-demo
  build, not current): 11,485,931 bytes,
  SHA-256 `e430d554eef162d4df2ec881183a09e832864846e9f3bb830e4d8038476a2698`.

The Linux binary was built from a clean `main` checkout with
`cargo build --release --locked -p rawmate-cli` (glibc, x86-64). The Windows
binary is the release `target/release/rawmate.exe` from the same base commit.
Both packages contain 11 files; each installer verifies the other 10 files
listed in `SHA256SUMS.txt`. The archived Linux zip is kept for comparison and
is not the package to publish.

## Environment

- Windows: Windows PowerShell 5.1, with `PATH` reduced to
  `C:\Windows\System32;C:\Windows` so `cargo`/`rustc` were not found
  (`Get-Command cargo` -> not found). `HOME`, `USERPROFILE`, and `TEMP` pointed
  at fresh temporary directories. The real
  `C:\Users\Rawma\.rawmate\rawmate.db` SHA-256 was identical before and after
  the installer runs (`4cbb4852adf2437d8e02a06fe772b602d55439adbe2ed2c35334a15d96a6e04c`).
- Linux: WSL Ubuntu 26.04, clean environment
  `env -i PATH=/usr/bin:/bin HOME=<fresh> TERM=dynamic TMPDIR=<fresh>`,
  with no `cargo`/`rustc` on `PATH`.
- macOS: not executed; no macOS machine/toolchain was available.
  `packaging/install.sh` and `packaging/package.sh` pass `bash -n`.

## Windows installer tests

Commands (run from the extracted package folder; `$PS` is
`C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe`):

```powershell
.\install.ps1
.\install.ps1 -SkipSmoke
.\install.ps1 -Destination C:\path\to\installed
# tamper: append "# tampered" to rawmate.toml, then:
.\install.ps1
```

Full-install result (exit 0):

```
PASS  required files present
PASS  10 file checksums verified
PASS  init created rawmate.toml in a clean temp directory
PASS  install created an offline installation identity
PASS  doctor passed with mock provider + directory snapshot
PASS  directory search returned 1 soap match(es) from the bundled snapshot
PASS  mock agent run completed (run 880c2bfa-80a0-4e85-909e-6077cfdd06a7)
PASS  workflow manifest valid (2 steps)
PASS  workflow run completed (run 01a298de-f2d2-7461-a33c-b539f1c35a43)
PASS  installed folder passes doctor

INSTALL COMPLETE
  Smoke:    init, install, doctor, directory search, mock agent run, workflow run (clean temp HOME)
Next step: cd "<package>"; .\rawmate.exe run --agent .\agents\mock-echo\agent.json "hello"; .\rawmate.exe doctor
```

`-SkipSmoke` exited 0, printed `Smoke tests skipped (--SkipSmoke); checksum
verification already passed.`, and did not run the smoke steps.
`-Destination` exited 0, installed to the requested folder, and printed that
folder as the next-step location. A tampered `rawmate.toml` made the installer
exit 1 with:

```
Checksum mismatch for rawmate.toml
  expected a53793e47a9509d9f572f2b1747ef69714107b90e8daa492a89e823afc6e7d0f
  actual   59c4d070425d3bb01c22eb490c32cdfa1f756708c6888a465fe1fae5bea7dffa
```

The real `~/.rawmate` database hash was unchanged after all Windows runs.

## Linux installer tests

Commands (WSL, clean environment):

```bash
unzip dist/RawMate-OS-0.1.0-linux-x64.zip -d /tmp/pkg
cd /tmp/pkg/RawMate-OS-0.1.0-linux-x64
env -i PATH=/usr/bin:/bin HOME="$HOME_TEST" TMPDIR="$TMP_TEST" ./install.sh
env -i PATH=/usr/bin:/bin HOME="$HOME_TEST" TMPDIR="$TMP_TEST" ./install.sh --skip-smoke
env -i PATH=/usr/bin:/bin HOME="$HOME_TEST" TMPDIR="$TMP_TEST" ./install.sh --destination /tmp/out
# tamper rawmate.toml, then:
env -i PATH=/usr/bin:/bin HOME="$HOME_TEST" TMPDIR="$TMP_TEST" ./install.sh
# run the Windows zip's install.sh under bash:
bash install.sh
```

Full-install result (exit 0):

```
PASS  checksums verified
PASS  init created rawmate.toml in a clean temp directory
PASS  install created an offline installation identity
PASS  doctor passed with mock provider + directory snapshot
PASS  directory search returned a soap match from the bundled snapshot
PASS  mock agent run completed
PASS  workflow manifest valid
PASS  workflow run completed
PASS  installed folder passes doctor

INSTALL COMPLETE
Next step: cd "<package>"; ./rawmate run --agent ./agents/mock-echo/agent.json "hello"; ./rawmate doctor
```

`-SkipSmoke` exited 0 with `Smoke tests skipped (--skip-smoke).`
`--destination /tmp/out` exited 0 and installed/smoke-tested the output folder.
A tampered `rawmate.toml` exited 1 with:

```
rawmate.toml: FAILED
sha256sum: WARNING: 1 computed checksum did NOT match
INSTALL FAILED: checksum verification failed; run 'sha256sum -c SHA256SUMS.txt' in <package>
```

Running the Windows package's `install.sh` under bash exited 2 with:

```
This package has no native macOS/Linux 'rawmate' binary.
Windows packages contain rawmate.exe and should be installed with install.ps1 on Windows.
On macOS/Linux, use the matching RawMate-OS-*-linux-x64.zip (or a macOS build) and run this installer there.
```

The Linux full test left no temporary directories on success; failure cases
keep the temp folder for diagnosis and print its path.

## What was verified

- The bundled binary runs without Rust or a build toolchain.
- `init` creates a starter config in a clean temp directory.
- `install` creates an offline installation identity in the clean HOME.
- `doctor` passes with the mock provider and the bundled 30,418-company
  snapshot (`directory: OK`).
- `directory --query soap --country IN` returns a real snapshot match.
- The mock agent returns `provider: "mock"`, an answer starting
  `mock response:`, and a run id.
- The packaged workflow validates and runs to `completed` with the expected
  `confirmed` output.
- The actual installed folder passes `doctor`.
- Checksums catch tampering, and the Windows-only/Linux-only package mix is
  rejected with a clear exit code 2.
- The real user's `~/.rawmate` is not written during installation (hash check
  on Windows; the Linux smoke uses a temp HOME).

## Demo status and limitations

- The Windows package was rebuilt from merged `main` at `19bed45` and again at
  `b08ba06`, and includes `rawmate demo buy` (mock purchase, approval gate,
  delivery, refund). The current `dist/RawMate-OS-0.1.0-windows-x64.zip` is the
  `b08ba06` build (10,958,982 bytes,
  SHA-256 `2f91e34a26757886eb645eebb23e9e5669b41dcb7a4e0fe7346a110d6171d35a`).
- The only Linux zip is `dist/archive/RawMate-OS-0.1.0-linux-x64.zip`, the
  earlier pre-demo build; there is no current Linux zip in `dist/`. A Linux
  toolchain/cross-linker is still needed to rebuild it with the demo binary
  (the `x86_64-unknown-linux-musl` target is installed but no musl linker is
  present); macOS has no built binary or installer execution.
- The Linux binary is dynamically linked against glibc (Ubuntu 26.04), not
  static/musl; very old or musl-based distros may not run it.
- No code signing or notarization is included. SmartScreen/Gatekeeper may warn;
  verify the published SHA-256 and `SHA256SUMS.txt`.
- `data/directory-snapshot.json.gz` is gitignored (`/data/`); packaging
  requires the local snapshot file. The zip includes it.
- Publishing/uploading a GitHub release or asset, signing, or notarizing
  requires maintainer release credentials. This work did not push, deploy,
  publish, or apply migrations.

## Rebuilt Windows package with demo (b08ba06)

`packaging/package.sh` was fixed for MSYS paths: Python now receives a
`cygpath -w` Windows path instead of `/c/...`, which previously caused
`FileNotFoundError` when creating the zip.

- Windows zip: `dist/RawMate-OS-0.1.0-windows-x64.zip`, 10,958,982 bytes,
  SHA-256 `2f91e34a26757886eb645eebb23e9e5669b41dcb7a4e0fe7346a110d6171d35a`.
- Extracted to a clean folder: `sha256sum -c SHA256SUMS.txt` all OK.
- `rawmate.exe demo buy --config rawmate.toml --json`: exit 0, status
  `completed`, awarded `$20200.00`, refunded `$215.00`, net `$19985.00`,
  empty stderr.
- Same command with `--decision deny --json`: exit 2, status
  `approval_denied`, null order/delivery/refund, empty stderr.
- `rawmate.exe doctor --config rawmate.toml`: directory OK (30,418 companies).
- The installer still runs the directory/workflow smoke; the demo is a separate
  documented command.

## Packaged binary re-verified (2026-12-25)

Extracted the current `dist/RawMate-OS-0.1.0-windows-x64.zip` (SHA-256
`2f91e34a26757886eb645eebb23e9e5669b41dcb7a4e0fe7346a110d6171d35a`,
10,958,982 bytes) to a clean folder and ran the packaged `rawmate.exe` with a
temporary HOME, outside the source tree, with no Rust or network:

- `demo buy --config rawmate.toml --json` (approve): exit 0, `status: completed`,
  order/delivery/refund all present, award `$20200.00`, empty stderr.
- `demo buy ... --decision deny --json`: exit 2, `status: approval_denied`,
  order/delivery/refund all null, empty stderr.
- Two approve runs: byte-identical stdout (determinism).
- Package contains 11 files: `rawmate.exe`, `rawmate.toml`,
  `data/directory-snapshot.json.gz` (30,418 companies), `agents/mock-echo/`,
  `workflows/demo-echo.json`, both installers, `START-HERE.txt`,
  `PACKAGE-INFO.txt`, `SHA256SUMS.txt`.
- The zip hash matches `dist/SHA256SUMS.txt`; the internal file checksums were
  verified by the installer runs recorded above (`sha256sum -c` all OK).

This confirms the shipped Windows binary includes the demo buy flow and that the
deny path stops before an order; it does not re-run the installer smoke (the
package contents/hashes are unchanged since that run).

## Package re-verification (2026-12-25, static)

Re-verified both shipped archives without rebuilding or re-running installers:

- Windows `dist/RawMate-OS-0.1.0-windows-x64.zip`: outer SHA-256
  `2f91e34a26757886eb645eebb23e9e5669b41dcb7a4e0fe7346a110d6171d35a`
  (matches `dist/SHA256SUMS.txt`), 11 entries, internal `SHA256SUMS.txt`
  verifies OK for all 10 listed files. `rawmate.exe` is PE32+ x64 and contains
  `demo buy`, `approval_denied`, and `mock purchase` markers.
- Linux `dist/archive/RawMate-OS-0.1.0-linux-x64.zip`: outer SHA-256
  `e430d554eef162d4df2ec881183a09e832864846e9f3bb830e4d8038476a2698`,
  11 entries, internal checksums OK, `rawmate` is ELF x86-64. Its
  `PACKAGE-INFO.txt` pins build `4bb395d` (2026-12-21T14:05:57Z), and the
  binary does **not** contain `demo buy` / `mock purchase` markers: this is
  the pre-demo build, not the current package.
- Packaging metadata gap: the Windows `PACKAGE-INFO.txt` says
  `Build commit: unknown` (built 2026-12-21T14:17:37Z), so the archive does
  not itself pin the `b08ba06` commit named in the docs. The binary content
  and hashes are the b08ba06-era build, but provenance is not embedded.
- Dynamic installer re-runs (`install.ps1` on Windows, `install.sh` in WSL)
  were not launched from this sandbox: native PowerShell/WSL executions were
  blocked before starting. The 2026-12-21/25 dynamic results above remain
  prior evidence; a Windows/WSL interactive run is needed to refresh them.
- No current Linux archive exists: `target/release/rawmate` in this tree is a
  Windows PE, the musl target is installed but no musl linker is present, and
  the only Linux archive is the pre-demo build above. Rebuild/package on Linux
  before publishing any Linux artifact.