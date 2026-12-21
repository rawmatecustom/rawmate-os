<#
.SYNOPSIS
    Build a RawMate OS portable zip for Windows (or another target with -Platform).

.DESCRIPTION
    Assembles a portable folder from a prebuilt binary and the directory
    snapshot, writes PACKAGE-INFO.txt and SHA256SUMS.txt, and creates a zip.
    It does not compile anything and does not publish anything.

.PARAMETER Binary
    Prebuilt rawmate.exe (default: target\release\rawmate.exe).

.PARAMETER Snapshot
    Directory snapshot .json.gz (default: data\directory-snapshot.json.gz).

.PARAMETER Version
    Package version (default: 0.1.0).

.PARAMETER Platform
    windows-x64 (default), linux-x64, macos-arm64, or macos-x64.

.PARAMETER Out
    Output directory (default: dist).

.PARAMETER KeepStage
    Keep the uncompressed staging folder.

.EXAMPLE
    .\packaging\package.ps1

.EXAMPLE
    .\packaging\package.ps1 -Binary target\release\rawmate.exe -Version 0.1.0
#>
[CmdletBinding()]
param(
    [string]$Binary = "",
    [string]$Snapshot = "",
    [string]$Version = "0.1.0",
    [string]$Platform = "",
    [string]$Out = "",
    [string]$Commit = "",
    [switch]$KeepStage
)

$ErrorActionPreference = 'Stop'

# Windows PowerShell 5.1 needs these assemblies for the ZIP API.
Add-Type -AssemblyName System.IO.Compression -ErrorAction SilentlyContinue
Add-Type -AssemblyName System.IO.Compression.FileSystem -ErrorAction SilentlyContinue

$PackagingDir = $PSScriptRoot
$RepoRoot = Split-Path -Parent $PackagingDir
if ([string]::IsNullOrWhiteSpace($Snapshot)) {
    $Snapshot = Join-Path $RepoRoot 'data\directory-snapshot.json.gz'
}
if ([string]::IsNullOrWhiteSpace($Out)) {
    $Out = Join-Path $RepoRoot 'dist'
}
if ([string]::IsNullOrWhiteSpace($Platform)) {
    if ($PSVersionTable.PSEdition -eq 'Core') {
        if ($IsWindows) { $Platform = 'windows-x64' }
        elseif ($IsMacOS) { $Platform = 'macos-arm64' }
        else { $Platform = 'linux-x64' }
    }
    else {
        # Windows PowerShell 5.1 runs on Windows.
        $Platform = 'windows-x64'
    }
}
switch ($Platform) {
    'windows' { $Platform = 'windows-x64' }
    'linux' { $Platform = 'linux-x64' }
    'macos' { $Platform = 'macos-arm64' }
}
if ($Platform -notin @('windows-x64', 'linux-x64', 'macos-arm64', 'macos-x64', 'linux-arm64')) {
    throw "Unsupported platform '$Platform'. Use windows-x64, linux-x64, macos-arm64, or macos-x64."
}

if ([string]::IsNullOrWhiteSpace($Binary)) {
    if ($Platform -eq 'windows-x64') {
        $Binary = Join-Path $RepoRoot 'target\release\rawmate.exe'
    } else {
        $Binary = Join-Path $RepoRoot 'target\release\rawmate'
    }
}

$binName = if ($Platform -eq 'windows-x64') { 'rawmate.exe' } else { 'rawmate' }

if (-not (Test-Path -LiteralPath $Binary -PathType Leaf)) {
    throw "Prebuilt binary not found: $Binary. Build it on the target OS or pass -Binary."
}
if (-not (Test-Path -LiteralPath $Snapshot -PathType Leaf)) {
    throw "Directory snapshot not found: $Snapshot. Pass -Snapshot."
}

# Windows PE magic check (MZ).
$bytes = [System.IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $Binary).Path)
if ($bytes.Length -lt 2 -or $bytes[0] -ne 0x4D -or $bytes[1] -ne 0x5A) {
    if ($Platform -eq 'windows-x64') {
        throw "Binary does not look like a Windows PE executable (missing MZ header): $Binary"
    }
}

function Get-Sha256 {
    param([string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-Size {
    param([string]$Path)
    return (Get-Item -LiteralPath $Path).Length
}

$commit = if ([string]::IsNullOrWhiteSpace($Commit)) {
    try { git -C $RepoRoot rev-parse --short HEAD } catch { 'unknown' }
} else { $Commit }
$builtUtc = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')

$folder = "RawMate-OS-$Version-$Platform"
$stageParent = Join-Path $Out ".stage-$folder"
$stage = Join-Path $stageParent $folder
$zip = Join-Path $Out "RawMate-OS-$Version-$Platform.zip"

if (Test-Path -LiteralPath $stageParent) {
    Remove-Item -LiteralPath $stageParent -Recurse -Force
}
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'data'), (Join-Path $stage 'agents/mock-echo'), (Join-Path $stage 'workflows') | Out-Null

Copy-Item -LiteralPath $Binary -Destination (Join-Path $stage $binName)
Copy-Item -LiteralPath $Snapshot -Destination (Join-Path $stage 'data/directory-snapshot.json.gz')
Copy-Item -LiteralPath (Join-Path $PackagingDir 'rawmate.toml') -Destination (Join-Path $stage 'rawmate.toml')
Copy-Item -LiteralPath (Join-Path $PackagingDir 'START-HERE.txt') -Destination (Join-Path $stage 'START-HERE.txt')
Copy-Item -LiteralPath (Join-Path $PackagingDir 'install.ps1') -Destination (Join-Path $stage 'install.ps1')
Copy-Item -LiteralPath (Join-Path $PackagingDir 'install.sh') -Destination (Join-Path $stage 'install.sh')
Copy-Item -LiteralPath (Join-Path $PackagingDir 'agents/mock-echo/agent.json') -Destination (Join-Path $stage 'agents/mock-echo/agent.json')
Copy-Item -LiteralPath (Join-Path $PackagingDir 'agents/mock-echo/system_prompt.md') -Destination (Join-Path $stage 'agents/mock-echo/system_prompt.md')
Copy-Item -LiteralPath (Join-Path $PackagingDir 'workflows/demo-echo.json') -Destination (Join-Path $stage 'workflows/demo-echo.json')

$binarySha = Get-Sha256 (Join-Path $stage $binName)
$snapshotSha = Get-Sha256 (Join-Path $stage 'data/directory-snapshot.json.gz')
$binarySize = Get-Size (Join-Path $stage $binName)
$snapshotSize = Get-Size (Join-Path $stage 'data/directory-snapshot.json.gz')

$packageInfo = @"
RawMate OS $Version - $Platform portable package
Build commit: $commit
Built (UTC): $builtUtc

Binary: $binName ($binarySize bytes)
  sha256: $binarySha
Directory snapshot: data/directory-snapshot.json.gz ($snapshotSize bytes)
  sha256: $snapshotSha

Contents: prebuilt binary, rawmate.toml (mock provider, no API key),
directory snapshot, mock agent, workflow smoke, START-HERE.txt, install.ps1,
install.sh, PACKAGE-INFO.txt, SHA256SUMS.txt.

No Rust toolchain is required to install or run this package.

Publishing note: creating or uploading a GitHub release/release asset (and any
code signing or notarization) requires maintainer release credentials, such as
a token with release permissions or signing credentials. This build step does
not publish, deploy, upload, or apply migrations.
"@
Set-Content -LiteralPath (Join-Path $stage 'PACKAGE-INFO.txt') -Value $packageInfo -Encoding ASCII

# Checksums for every file except SHA256SUMS.txt itself.
$sumLines = foreach ($file in (Get-ChildItem -LiteralPath $stage -Recurse -File |
            Where-Object { $_.Name -ne 'SHA256SUMS.txt' } |
            Sort-Object FullName)) {
    $relative = $file.FullName.Substring($stage.Length + 1) -replace '\\', '/'
    "$((Get-Sha256 $file.FullName))  $relative"
}
Set-Content -LiteralPath (Join-Path $stage 'SHA256SUMS.txt') -Value $sumLines -Encoding ASCII

if (Test-Path -LiteralPath $zip) {
    Remove-Item -LiteralPath $zip -Force
}

# Build the zip with an explicit top-level folder so extraction always yields
# RawMate-OS-<version>-<platform>\...
$zipArchive = [System.IO.Compression.ZipFile]::Open($zip, [System.IO.Compression.ZipArchiveMode]::Create)
try {
    Get-ChildItem -LiteralPath $stage -Recurse -File | ForEach-Object {
        $relative = $_.FullName.Substring($stage.Length + 1) -replace '\\', '/'
        $entryName = "$folder/$relative"
        $entry = $zipArchive.CreateEntry($entryName, [System.IO.Compression.CompressionLevel]::Optimal)
        $entryStream = $entry.Open()
        try {
            $inputStream = [System.IO.File]::OpenRead($_.FullName)
            try {
                $inputStream.CopyTo($entryStream)
            }
            finally {
                $inputStream.Dispose()
            }
        }
        finally {
            $entryStream.Dispose()
        }
    }
}
finally {
    $zipArchive.Dispose()
}

$zipSha = Get-Sha256 $zip
$zipSize = Get-Size $zip

if ($KeepStage) {
    Write-Host "Staged folder: $stage"
} else {
    Remove-Item -LiteralPath $stageParent -Recurse -Force
}

Write-Host "Package:  $zip"
Write-Host "Size:     $zipSize bytes"
Write-Host "SHA-256:  $zipSha"
Write-Host "Folder:   $folder"
Write-Host ""
Write-Host "Extract the zip, then run install.ps1 (Windows) or install.sh (macOS/Linux)."
Write-Host "The installer verifies SHA256SUMS.txt and runs the clean offline smoke test."
Write-Host ""
Write-Host "Publishing note: publishing this zip as a GitHub release/asset needs"
Write-Host "maintainer release credentials. This script does not publish or upload."