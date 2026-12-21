<#
.SYNOPSIS
    Installs and smoke-tests a RawMate OS portable Windows package.

.DESCRIPTION
    Verifies SHA256SUMS.txt, places the portable folder (copying it first if
    -Destination is given), then runs init/install/doctor/directory/agent/workflow
    checks in a clean temporary HOME and working directory. The real user home
    is not used for validation. On success it prints the next command.

.PARAMETER Destination
    Folder to install/validate. Defaults to the folder containing this script.

.PARAMETER KeepTemp
    Keep the temporary validation folder and print its path.

.PARAMETER SkipSmoke
    Verify checksums and print the next command without running the smoke tests.

.EXAMPLE
    .\install.ps1

.EXAMPLE
    .\install.ps1 -Destination "D:\Apps\RawMate-OS"
#>
[CmdletBinding()]
param(
    [string]$Destination = "",
    [switch]$KeepTemp,
    [switch]$SkipSmoke
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Write-Info {
    param([string]$Message)
    Write-Host $Message
}

function Write-Pass {
    param([string]$Message)
    Write-Host "  PASS  $Message" -ForegroundColor Green
}

function Write-Fail {
    param([string]$Message)
    Write-Host "  FAIL  $Message" -ForegroundColor Red
}

function Set-ProcEnv {
    param([string]$Name, $Value)
    if ($null -eq $Value) {
        [Environment]::SetEnvironmentVariable($Name, $null, 'Process')
    } else {
        [Environment]::SetEnvironmentVariable($Name, $Value, 'Process')
    }
}

function Throw-Fail {
    param([string]$Message)
    throw $Message
}

function Assert-File {
    param([string]$Path, [string]$Description)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        Throw-Fail "Missing $Description`: $Path"
    }
}

function Get-FileSha256 {
    param([string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Test-PackageChecksums {
    param([string]$Root)
    $sumsPath = Join-Path $Root 'SHA256SUMS.txt'
    Assert-File -Path $sumsPath -Description 'SHA256SUMS.txt'
    $count = 0
    foreach ($line in Get-Content -LiteralPath $sumsPath) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        if ($line -notmatch '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            Throw-Fail "Malformed SHA256SUMS.txt line: $line"
        }
        $expected = $matches[1].ToLowerInvariant()
        $relative = $matches[2].Trim() -replace '^\./', ''
        $path = Join-Path $Root $relative
        Assert-File -Path $path -Description "checksum target $relative"
        $actual = Get-FileSha256 -Path $path
        if ($actual -ne $expected) {
            Throw-Fail "Checksum mismatch for $relative`n  expected $expected`n  actual   $actual"
        }
        $count++
    }
    if ($count -eq 0) { Throw-Fail 'SHA256SUMS.txt contains no entries' }
    return $count
}

function Invoke-Rawmate {
    param(
        [string]$Exe,
        [string[]]$Arguments,
        [string]$WorkingDirectory,
        [string]$HomeDir = '',
        [string]$Label = 'rawmate'
    )
    $oldHome = [Environment]::GetEnvironmentVariable('HOME', 'Process')
    $oldUserProfile = [Environment]::GetEnvironmentVariable('USERPROFILE', 'Process')
    if ($HomeDir -ne '') {
        Set-ProcEnv -Name 'HOME' -Value $HomeDir
        Set-ProcEnv -Name 'USERPROFILE' -Value $HomeDir
    }
    $oldDirectory = (Get-Location).Path
    try {
        Set-Location -LiteralPath $WorkingDirectory
        $output = & $Exe @Arguments 2>&1
        $code = $LASTEXITCODE
        return [pscustomobject]@{
            ExitCode = $code
            Text = ($output | Out-String)
            Label = $Label
        }
    }
    finally {
        Set-Location -LiteralPath $oldDirectory
        if ($HomeDir -ne '') {
            Set-ProcEnv -Name 'HOME' -Value $oldHome
            Set-ProcEnv -Name 'USERPROFILE' -Value $oldUserProfile
        }
    }
}

function Convert-JsonOutput {
    param([string]$Text)
    $start = $Text.IndexOf('{')
    $end = $Text.LastIndexOf('}')
    if ($start -lt 0 -or $end -lt $start) {
        Throw-Fail "Expected a JSON object but did not find one.`n$Text"
    }
    $json = $Text.Substring($start, $end - $start + 1)
    try {
        return ($json | ConvertFrom-Json)
    }
    catch {
        Throw-Fail "Output was not valid JSON:`n$Text"
    }
}

function Assert-Contains {
    param([string]$Text, [string]$Needle, [string]$Description)
    if (-not $Text.Contains($Needle)) {
        Throw-Fail "$Description did not contain expected text: $Needle`n$Text"
    }
}

# ---------------------------------------------------------------------------
# Prerequisites and layout
# ---------------------------------------------------------------------------
if ($PSVersionTable.PSVersion.Major -lt 5) {
    Write-Host "RawMate installer: PowerShell 5.1 or newer is required." -ForegroundColor Red
    exit 2
}

$Root = $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($Destination)) {
    $Dest = $Root
} else {
    $Dest = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
    if (-not (Test-Path -LiteralPath $Dest -PathType Container)) {
        New-Item -ItemType Directory -Path $Dest -Force | Out-Null
    }
    $Dest = (Resolve-Path -LiteralPath $Dest).Path
}

if ($Dest -eq $Root) {
    Write-Host "RawMate OS installer"
    Write-Host "  package folder: $Dest"
} else {
    $rootPrefix = $Root.TrimEnd('\') + '\'
    $destPrefix = $Dest.TrimEnd('\') + '\'
    if ($Dest.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase) -or $Root.StartsWith($destPrefix, [StringComparison]::OrdinalIgnoreCase)) {
        Write-Host "RawMate installer: Destination cannot be inside or contain the package folder." -ForegroundColor Red
        exit 2
    }
    Write-Host "RawMate OS installer"
    Write-Host "  package folder: $Root"
    Write-Host "  install to:     $Dest"
    Copy-Item -Path (Join-Path $Root '*') -Destination $Dest -Recurse -Force
}

# Unblock files that a browser/zip may have marked as downloaded. This only
# clears the Windows "downloaded from the internet" mark; it does not edit content.
Get-ChildItem -LiteralPath $Dest -Recurse -File -ErrorAction SilentlyContinue |
    ForEach-Object { Unblock-File -LiteralPath $_.FullName -ErrorAction SilentlyContinue }

Write-Host ""
Write-Host "Checking package files..."
$required = @(
    'rawmate.exe',
    'rawmate.toml',
    'data/directory-snapshot.json.gz',
    'agents/mock-echo/agent.json',
    'workflows/demo-echo.json',
    'START-HERE.txt',
    'SHA256SUMS.txt'
)
foreach ($relative in $required) {
    Assert-File -Path (Join-Path $Dest $relative) -Description $relative
}
Write-Pass "required files present"

$checksumCount = Test-PackageChecksums -Root $Dest
Write-Pass "$checksumCount file checksums verified"

$exe = Join-Path $Dest 'rawmate.exe'
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    Write-Host "RawMate installer: this folder has no rawmate.exe (Windows build)." -ForegroundColor Red
    Write-Host "On macOS/Linux, run ./install.sh instead, or use the matching OS package." -ForegroundColor Yellow
    exit 2
}
$versionText = & $exe --version 2>$null
if ($LASTEXITCODE -eq 0 -and $versionText) {
    Write-Host "  version:        $(($versionText | Select-Object -First 1).Trim())"
}

# ---------------------------------------------------------------------------
# Clean temporary environment for the smoke test
# ---------------------------------------------------------------------------
$tempRoot = Join-Path $env:TEMP ("rawmate-install-" + [guid]::NewGuid().ToString('N'))
$homeDir = Join-Path $tempRoot 'home'
$work = Join-Path $tempRoot 'work'
$initCheck = Join-Path $tempRoot 'init-check'
New-Item -ItemType Directory -Force -Path $homeDir, $work, $initCheck | Out-Null
# Work on a full copy so the smoke test proves the packaged contents, not the
# folder the installer was launched from.
Copy-Item -Path (Join-Path $Dest '*') -Destination $work -Recurse -Force

$oldHome = [Environment]::GetEnvironmentVariable('HOME', 'Process')
$oldUserProfile = [Environment]::GetEnvironmentVariable('USERPROFILE', 'Process')
$oldEnvValues = @{}
Get-ChildItem Env: | Where-Object { $_.Name -like 'RAWMATE_*' } | ForEach-Object {
    $oldEnvValues[$_.Name] = $_.Value
    Remove-Item -Path ("Env:" + $_.Name) -ErrorAction SilentlyContinue
}
Set-ProcEnv -Name 'HOME' -Value $homeDir
Set-ProcEnv -Name 'USERPROFILE' -Value $homeDir

$success = $false
$errorMessage = ''
if ($SkipSmoke) {
    Write-Host ""
    Write-Host "Smoke tests skipped (--SkipSmoke); checksum verification already passed."
    $success = $true
    if ($KeepTemp) {
        Write-Host "Temp validation folder kept: $tempRoot"
    } else {
        Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
} else {
try {
    Write-Host ""
    Write-Host "Smoke test in a clean temporary HOME/CWD..."
    Write-Host "  temp HOME: $homeDir"

    # 1. init in a separate clean directory: proves the binary can create a config.
    $init = Invoke-Rawmate -Exe $exe -Arguments @('init') -WorkingDirectory $initCheck -Label 'init'
    if ($init.ExitCode -ne 0) { Throw-Fail "init failed (exit $($init.ExitCode)):`n$($init.Text)" }
    Assert-File -Path (Join-Path $initCheck 'rawmate.toml') -Description 'init output rawmate.toml'
    Write-Pass "init created rawmate.toml in a clean temp directory"

    # 2. Use the packaged mock config in the clean work copy.
    Copy-Item -Path (Join-Path $Dest 'rawmate.toml') -Destination (Join-Path $work 'rawmate.toml') -Force
    $config = Join-Path $work 'rawmate.toml'

    # 3. install creates a local installation identity in the clean HOME.
    $install = Invoke-Rawmate -Exe $exe -Arguments @('install', '--config', $config) -WorkingDirectory $work -Label 'install'
    if ($install.ExitCode -ne 0) { Throw-Fail "install failed (exit $($install.ExitCode)):`n$($install.Text)" }
    Assert-Contains -Text $install.Text -Needle 'installation:' -Description 'install output'
    Assert-Contains -Text $install.Text -Needle 'sync: offline' -Description 'install output'
    Write-Pass "install created an offline installation identity"

    # 4. doctor must pass with the mock provider and bundled snapshot.
    $doctor = Invoke-Rawmate -Exe $exe -Arguments @('doctor', '--config', $config) -WorkingDirectory $work -Label 'doctor'
    if ($doctor.ExitCode -ne 0) { Throw-Fail "doctor failed (exit $($doctor.ExitCode)):`n$($doctor.Text)" }
    Assert-Contains -Text $doctor.Text -Needle 'storage: OK' -Description 'doctor output'
    Assert-Contains -Text $doctor.Text -Needle 'provider mock:' -Description 'doctor output'
    Assert-Contains -Text $doctor.Text -Needle 'directory: OK' -Description 'doctor output'
    Write-Pass "doctor passed with mock provider + directory snapshot"

    # 5. Directory search returns a real snapshot match.
    $directory = Invoke-Rawmate -Exe $exe -Arguments @('directory', '--config', $config, '--query', 'soap', '--country', 'IN', '--limit', '3') -WorkingDirectory $work -Label 'directory'
    if ($directory.ExitCode -ne 0) { Throw-Fail "directory search failed (exit $($directory.ExitCode)):`n$($directory.Text)" }
    $directoryJson = Convert-JsonOutput -Text $directory.Text
    if ($directoryJson.count -lt 1) { Throw-Fail 'directory search returned no results' }
    $soap = $directoryJson.results | Where-Object { $_.company_name -match 'soap' }
    if (-not $soap) { Throw-Fail 'directory search returned results but no soap match' }
    Write-Pass "directory search returned $($directoryJson.count) soap match(es) from the bundled snapshot"

    # 6. Mock agent run.
    $agent = Invoke-Rawmate -Exe $exe -Arguments @(
        'run', '--config', $config,
        '--agent', (Join-Path $work 'agents/mock-echo/agent.json'),
        'hello from RawMate OS installer'
    ) -WorkingDirectory $work -Label 'agent run'
    if ($agent.ExitCode -ne 0) { Throw-Fail "agent run failed (exit $($agent.ExitCode)):`n$($agent.Text)" }
    $agentJson = Convert-JsonOutput -Text $agent.Text
    if ($agentJson.provider -ne 'mock') { Throw-Fail "agent run used provider '$($agentJson.provider)' instead of mock" }
    if (-not $agentJson.answer.StartsWith('mock response:')) { Throw-Fail "agent run answer was not the mock response: $($agentJson.answer)" }
    if ([string]::IsNullOrWhiteSpace($agentJson.run_id)) { Throw-Fail 'agent run returned no run_id' }
    Write-Pass "mock agent run completed (run $($agentJson.run_id))"

    # 7. Packaged workflow: validate, then run to completion.
    $workflowPath = Join-Path $work 'workflows/demo-echo.json'
    $validate = Invoke-Rawmate -Exe $exe -Arguments @('workflow', 'validate', '--config', $config, $workflowPath) -WorkingDirectory $work -Label 'workflow validate'
    if ($validate.ExitCode -ne 0) { Throw-Fail "workflow validate failed (exit $($validate.ExitCode)):`n$($validate.Text)" }
    $validateJson = Convert-JsonOutput -Text $validate.Text
    if (-not $validateJson.valid) { Throw-Fail 'workflow validate reported invalid=true' }
    Write-Pass "workflow manifest valid ($($validateJson.step_count) steps)"

    $runStore = Join-Path $work 'workflows/store'
    $runWorkflow = Invoke-Rawmate -Exe $exe -Arguments @(
        'workflow', 'run', '--config', $config, '--store', $runStore, $workflowPath,
        '--input', 'message=hello workflow'
    ) -WorkingDirectory $work -Label 'workflow run'
    if ($runWorkflow.ExitCode -ne 0) { Throw-Fail "workflow run failed (exit $($runWorkflow.ExitCode)):`n$($runWorkflow.Text)" }
    $workflowJson = Convert-JsonOutput -Text $runWorkflow.Text
    if ($workflowJson.status -ne 'completed') { Throw-Fail "workflow run status was '$($workflowJson.status)' instead of completed" }
    if ($workflowJson.outputs.confirm.echo -ne 'confirmed') { Throw-Fail "workflow run produced an unexpected confirmation output" }
    Write-Pass "workflow run completed (run $($workflowJson.run_id))"

    # 8. Confirm the actual installed folder (not just the temp copy) runs.
    $actualDoctor = Invoke-Rawmate -Exe $exe -Arguments @('doctor', '--config', (Join-Path $Dest 'rawmate.toml')) -WorkingDirectory $Dest -Label 'actual doctor'
    if ($actualDoctor.ExitCode -ne 0) { Throw-Fail "installed folder doctor failed (exit $($actualDoctor.ExitCode)):`n$($actualDoctor.Text)" }
    Assert-Contains -Text $actualDoctor.Text -Needle 'directory: OK' -Description 'installed folder doctor output'
    Write-Pass "installed folder passes doctor"

    $success = $true
}
catch {
    $errorMessage = $_.Exception.Message
}
finally {
    Set-ProcEnv -Name 'HOME' -Value $oldHome
    Set-ProcEnv -Name 'USERPROFILE' -Value $oldUserProfile
    foreach ($key in $oldEnvValues.Keys) {
        Set-Item -Path ("Env:" + $key) -Value $oldEnvValues[$key]
    }
    if ($success -or $SkipSmoke) {
        if ($KeepTemp) {
            Write-Host ""
            Write-Host "Temp validation folder kept: $tempRoot"
        } else {
            Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
        }
    } else {
        Write-Host ""
        Write-Host "Temp validation folder kept for diagnosis: $tempRoot" -ForegroundColor Yellow
    }
}
}

if (-not $success) {
    Write-Host ""
    Write-Host "INSTALL FAILED" -ForegroundColor Red
    Write-Host $errorMessage
    exit 1
}

Write-Host ""
Write-Host "INSTALL COMPLETE" -ForegroundColor Green
Write-Host "  Location: $Dest"
if ($SkipSmoke) {
    Write-Host "  Smoke:    skipped (--SkipSmoke)"
} else {
    Write-Host "  Smoke:    init, install, doctor, directory search, mock agent run, workflow run (clean temp HOME)"
}
Write-Host ""
Write-Host "Next step (Windows PowerShell):"
$nextStep = @"
  cd "$Dest"
  .\rawmate.exe run --agent .\agents\mock-echo\agent.json "hello"
  .\rawmate.exe doctor
"@
Write-Host $nextStep
Write-Host ""
Write-Host 'The bundled config uses the mock provider: no API key or network is needed.'
if ($SkipSmoke) {
    Write-Host 'This build has no separate `rawmate demo` command; smoke tests were skipped (--SkipSmoke).' -ForegroundColor Yellow
} else {
    Write-Host 'This build has no separate `rawmate demo` command; the installer ran the packaged directory + workflow smoke instead.' -ForegroundColor Yellow
}
exit 0