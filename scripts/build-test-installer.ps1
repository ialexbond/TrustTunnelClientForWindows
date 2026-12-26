#requires -Version 5.1
<#
.SYNOPSIS
Builds a labelled Pro test installer and copies it to the Desktop.

.DESCRIPTION
One command for a tester build: verifies the pinned core/WinTUN inputs, runs the
frontend gate, builds the NSIS installer with a fresh build label, checks the
generated installer script and checksum, and copies the installer to the Desktop
under its native Tauri name. The About screen then shows "<version>-<label>".

Step output goes to a log file; the console shows only step results. This is a
test build: it is never published. Release builds follow DEVELOPMENT.md.
#>
[CmdletBinding()]
param(
    # Cargo build jobs; leave cores free so the machine stays responsive.
    [int]$Jobs = [Math]::Max(1, [Environment]::ProcessorCount - 2),
    # Skip typecheck, lint and unit tests (use only right after a full check).
    [switch]$SkipChecks,
    # Leave the installer in the bundle folder only.
    [switch]$NoDesktopCopy
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$guiRoot = Join-Path $repoRoot 'gui-pro'
$log = Join-Path $env:TEMP ('tt-test-build-' + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.log')
$started = Get-Date

function Invoke-Step([string]$Name, [scriptblock]$Body) {
    $stepStarted = Get-Date
    Add-Content -LiteralPath $log -Value ('=== ' + $Name)
    $global:LASTEXITCODE = 0
    & $Body *>&1 | Add-Content -LiteralPath $log
    if ($LASTEXITCODE -ne 0) {
        Write-Host ('FAIL  ' + $Name + '  (log: ' + $log + ')') -ForegroundColor Red
        throw ('Step failed: ' + $Name)
    }
    Write-Host ('ok    ' + $Name + '  ' + [int]((Get-Date) - $stepStarted).TotalSeconds + 's')
}

$label = -join ((48..57) + (97..122) | Get-Random -Count 6 | ForEach-Object { [char]$_ })
$previousHash = $env:VITE_BUILD_HASH
$previousJobs = $env:CARGO_BUILD_JOBS

Push-Location $guiRoot
try {
    Invoke-Step 'build inputs' { & (Join-Path $repoRoot 'scripts/prepare-windows-build.ps1') }
    if (-not (Test-Path -LiteralPath (Join-Path $guiRoot 'node_modules'))) {
        Invoke-Step 'npm ci' { npm ci --legacy-peer-deps --no-audit --no-fund }
    }
    if (-not $SkipChecks) {
        Invoke-Step 'typecheck' { npm run typecheck }
        Invoke-Step 'lint' { npm run lint }
        Invoke-Step 'unit tests' { npm test }
    }

    $env:VITE_BUILD_HASH = $label
    $env:CARGO_BUILD_JOBS = [string]$Jobs
    Invoke-Step 'installer build' { npm run tauri -- build --bundles nsis }
    $targetRoot = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $guiRoot 'src-tauri/target' }
    Invoke-Step 'installer script check' { npm run nsis:check:post }
    Invoke-Step 'checksum' { npm run checksum:write; if ($LASTEXITCODE -eq 0) { npm run checksum:check } }

    $bundleDir = Join-Path $targetRoot 'release/bundle/nsis'
    $installer = Get-ChildItem -LiteralPath $bundleDir -Filter '*-setup.exe' |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $installer) { throw ('No installer found in ' + $bundleDir) }

    $destination = $installer.FullName
    if (-not $NoDesktopCopy) {
        $destination = Join-Path ([Environment]::GetFolderPath('Desktop')) $installer.Name
        Copy-Item -LiteralPath $installer.FullName -Destination $destination -Force
    }

    $version = (Get-Content -LiteralPath (Join-Path $guiRoot 'src-tauri/tauri.conf.json') -Raw | ConvertFrom-Json).version
    $sha256 = (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash.ToLowerInvariant()
    Write-Host ''
    Write-Host ('BUILD LABEL  ' + $version + '-' + $label) -ForegroundColor Green
    Write-Host ('INSTALLER    ' + $destination)
    Write-Host ('SHA-256      ' + $sha256)
    Write-Host ('TIME         ' + [int]((Get-Date) - $started).TotalMinutes + ' min   log: ' + $log)
} finally {
    $env:VITE_BUILD_HASH = $previousHash
    $env:CARGO_BUILD_JOBS = $previousJobs
    Pop-Location
}
