# RawMate OS packaging and easy installer

This directory builds the buyer-facing portable package and the installers.
It does **not** compile Rust and does **not** publish, deploy, upload, or apply
migrations. Creating/uploading a GitHub release or release asset still requires
maintainer release credentials (for example a token with release permissions or
signing credentials).

## Buyer flow

1. Download `RawMate-OS-0.1.0-windows-x64.zip` (or the matching OS build).
2. Extract the zip. It contains one top-level folder,
   `RawMate-OS-0.1.0-<platform>/`.
3. Windows: run `install.ps1` (or
   `powershell -ExecutionPolicy Bypass -File .\install.ps1`).
   macOS/Linux: run `./install.sh` (or `bash ./install.sh` if the exec bit was
   lost).
4. The installer verifies `SHA256SUMS.txt`, runs `init`, `install`, `doctor`,
   a directory search, a mock agent run, and a workflow run in a temporary
   HOME/CWD, then prints the next command.
5. Try the mock purchase:
      rawmate demo buy --config ./rawmate.toml --snapshot ./data/directory-snapshot.json.gz --json
   This is fully offline; supplier records come from the snapshot, while quotes,
   orders, delivery, and refunds are mock. Deny the award with:
       rawmate demo buy --config ./rawmate.toml --snapshot ./data/directory-snapshot.json.gz --decision deny --json
   Approve exits 0; deny exits 2 and stops before an order.
6. Try the bundled mock agent/workflow:
       ./rawmate run --agent ./agents/mock-echo/agent.json "hello"
       ./rawmate workflow run --config ./rawmate.toml ./workflows/demo-echo.json --input message="hello workflow"
   No Rust, compiler, build tool, API key, or network connection is required.
7. Optional — web UI and MCP server (builds from 0.1.0 onward that include them;
   rebuild the package first, see limitations):
       ./rawmate ui        # local web chat on loopback — pick an agent, approve/deny gated actions
       ./rawmate mcp       # MCP server over stdio for Claude Desktop / other MCP clients
   Both work with the bundled mock config offline. Paid data-provider tools
   (`data_call`, `company_enrich*`) and `send_email` need a real
   `[data_provider]`/`[outreach.email]` config plus env tokens — see
   `rawmate.toml.example`. MCP approval behavior is controlled by
   `[mcp] auto_approve` (`never` default | `paid` | `all`).

The installed folder is portable: `rawmate.exe` (Windows) or `rawmate`
(macOS/Linux), `rawmate.toml` with the mock provider, the local directory
snapshot, a mock agent, a workflow smoke, `START-HERE.txt`, both installers,
`PACKAGE-INFO.txt`, and `SHA256SUMS.txt`.

## Building a package

The packaging scripts only assemble and zip a **prebuilt** binary plus the
snapshot. They do not run `cargo` and do not require Rust for the buyer.

### Windows

From the repository root:

```powershell
powershell -ExecutionPolicy Bypass -File .\packaging\package.ps1 -Commit <git-short-sha>
```

Output: `dist/RawMate-OS-0.1.0-windows-x64.zip`. Default binary:
`target\release\rawmate.exe`; default snapshot:
`data\directory-snapshot.json.gz`. Use `-Binary`, `-Snapshot`, `-Version`,
`-Platform`, or `-Out` to override.

### macOS / Linux

Build the binary on the target OS (or provide a prebuilt binary), then run:

```bash
./packaging/package.sh --binary target/release/rawmate --platform linux-x64 --commit <git-short-sha>
```

Options: `--binary`, `--snapshot`, `--version`, `--platform`
(`windows-x64`, `linux-x64`, `macos-arm64`, `macos-x64`, `linux-arm64`),
`--arch`, `--out`, `--commit`, `--keep-stage`. Output:
`dist/RawMate-OS-<version>-<platform>.zip`.

The script uses `zip` if available, otherwise Python 3's `zipfile` to create a
zip with the correct top-level folder. It stages in `$TMPDIR` so Unix execute
bits are preserved.

The current workspace has the Windows x64 target built. The Linux x64 binary
used for the tests was built from a clean `main` checkout with:

```sh
cargo build --release --locked -p rawmate-cli
```

No macOS binary was built here (no macOS toolchain/SDK in this environment).
The Linux zip currently in `dist/` is the earlier pre-demo build; rebuild it
with a Linux toolchain before publishing it as current.

## Installer behavior

Both installers:

- Verify every file in `SHA256SUMS.txt` before running anything.
- Copy the package to `-Destination/--destination` if given, otherwise install
  in place.
- Run `init` in a separate clean temp directory, then run `install`,
  `doctor`, a directory search, a mock agent run, and a workflow run in a
  temporary HOME/CWD with the packaged mock config.
- Run a final `doctor` against the actual installed folder using the temp HOME.
- Leave the portable folder in place and print the next command.
- Exit `0` on success, `1` on a validation/checksum failure, and `2` for a
  wrong package (for example, running the Windows-only `install.ps1` on a
  macOS/Linux package or `install.sh` on a Windows-only package).

The installer does not modify the real user's `~/.rawmate` during validation;
it uses a temporary HOME. The installed folder itself does not get an
installation ID until the buyer runs `rawmate install` (optional for offline
mock runs; required before network sync).

## Tests performed

See `TEST-RESULTS.md` for the exact commands, environment, pass/fail output,
and the known limitations. In short:

- Windows: full install, `-Destination`, `--SkipSmoke`, and tampered-checksum
  failure, all with `cargo`/`rustc` removed from `PATH` and a clean `HOME`.
- Linux: full install, `--SkipSmoke`, tampered-checksum failure, and
  Windows-only-package detection, all with a clean environment and no
  `cargo`/`rustc` on `PATH`.
- macOS: `install.sh` is POSIX/bash and was syntax-checked, but it was not
  executed on macOS because no macOS machine/toolchain was available.

## Honest limitations

- The packaged binary is built from merged `main` and includes `rawmate demo
  buy` (mock purchase, approval gate, delivery, refund). The installer still
  runs the directory/workflow smoke; the demo is a separate documented command.
- No code signing or notarization is included. Windows SmartScreen and macOS
  Gatekeeper may warn; buyers should verify the published SHA-256 and
  `SHA256SUMS.txt`.
- The Linux binary is dynamically linked against glibc (built on Ubuntu 26.04);
  it is not a static/musl build and may not run on very old or musl-based
  distributions. The Windows binary is a native x64 PE executable.
- The only Linux archive (`dist/archive/RawMate-OS-0.1.0-linux-x64.zip`) is the
  pre-demo build (PACKAGE-INFO build `4bb395d`, no `demo buy`/`mock purchase`
  markers); there is no current Linux zip. `target/release/rawmate` in this tree
  is a Windows PE, the musl target is installed but no musl linker is present.
  Rebuild/package on Linux before publishing any Linux artifact.
- The Windows `PACKAGE-INFO.txt` says `Build commit: unknown`; the archive does
  not itself pin the `b08ba06` commit named in the docs. Rebuild with
  `package.ps1 -Commit <sha>` (or `package.sh --commit <sha>`) when a Windows
  shell is available.
- No code signing or notarization is included. Windows SmartScreen and macOS
  Gatekeeper may warn; buyers should verify the published SHA-256 and
  `SHA256SUMS.txt`. No GitHub release/asset has been created or uploaded, and
  no signing/publishing credentials are used or required by these scripts.
- Dynamic installer re-runs (`install.ps1` on Windows, `install.sh` in WSL)
  were not relaunched from this sandbox (native PowerShell/WSL executions were
  blocked before starting); static hashes/contents and the prior dynamic
  results in `packaging/TEST-RESULTS.md` are the evidence. See that file for
  the exact re-verification scope.
- `data/directory-snapshot.json.gz` is ignored by git (`/data/` in
  `.gitignore`). Packaging requires the local snapshot file (or a regenerated
  one); the zip includes it.
- The snapshot contains 30,418 local companies. Directory tools never hit the
  network for the local snapshot; network sync stays offline unless
  `[network]` and a token are configured.
- The `dist/` Windows zip currently in the repo predates the `ui` and `mcp`
  subcommands and the data-provider tools — rebuild with `package.ps1` from a
  current `main` before publishing a release zip.
- `rawmate ui` binds to loopback only and is a local single-user surface, not
  a hosted product. `rawmate mcp` is stdio-only; ChatGPT-style hosted
  connectors would need an HTTP transport (not yet built).
- No WASM sandbox, workflow DSL beyond the existing workflow engine, streaming
  UI, or vector memory is added by this packaging.
- The installer validates in a temp HOME and leaves the real home untouched,
  but it does not code-sign, encrypt, or antivirus-scan the package.

## Publishing note

This repository and these scripts do not publish anything. To publish the zip
as a GitHub release/release asset, sign/notarize it if required, and publish
its SHA-256, a maintainer must use release credentials (for example a GitHub
token with release permissions or signing credentials). Do not run
`git push`, `gh release create/upload`, or deployment/migration commands from
the packaging scripts.