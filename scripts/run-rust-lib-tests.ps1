#Requires -Version 7.0
<#
.SYNOPSIS
  Builds and runs the Rust library tests of the GUI crate on Windows.

.DESCRIPTION
  The library test binary links the GUI's Common Controls v6 imports and cannot start without
  that activation context, which only the production binary's manifest provides. This script
  mirrors the "Cargo test --lib" step of .github/workflows/tauri-rust.yml: it builds the test
  binary, embeds a minimal manifest (the Common Controls dependency only, without the
  administrator requirement) with mt.exe, runs the binary and prints `EXIT=<code>` as its last
  line.

.EXAMPLE
  .\scripts\run-rust-lib-tests.ps1 profile_store:: data_adoption::
#>
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$Filters
)

$ErrorActionPreference = 'Stop'

$crateRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\gui-pro\src-tauri')).Path
$tempRoot = [System.IO.Path]::GetTempPath()
$buildLog = Join-Path $tempRoot 'tt-lib-test-artifacts.jsonl'
$buildErr = Join-Path $tempRoot 'tt-lib-test-build.err'
$manifestPath = Join-Path $tempRoot 'tt-lib-tests.manifest'

function Stop-WithExit([string]$Message) {
    Write-Output $Message
    Write-Output 'EXIT=1'
    exit 1
}

Push-Location -LiteralPath $crateRoot
try {
    $ErrorActionPreference = 'Continue'
    cargo test --lib --no-run --message-format=json > $buildLog 2> $buildErr
    $buildExit = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($buildExit -ne 0) {
        Get-Content -LiteralPath $buildErr -Tail 60
        Stop-WithExit 'compile failed'
    }

    $executable = $null
    foreach ($line in Get-Content -LiteralPath $buildLog) {
        if (-not $line.StartsWith('{')) { continue }
        $artifact = $line | ConvertFrom-Json -AsHashtable
        if ($artifact.reason -eq 'compiler-artifact' -and $artifact.profile.test -and
            $artifact.executable -and ($artifact.target.kind -contains 'lib')) {
            $executable = $artifact.executable
            break
        }
    }
    if (-not $executable) { Stop-WithExit 'no test executable' }

    [xml]$productManifest = Get-Content -LiteralPath (Join-Path $crateRoot 'trusttunnel.exe.manifest') -Raw
    $dependency = $productManifest.SelectSingleNode(
        "//*[local-name()='dependency'][.//*[local-name()='assemblyIdentity' and @name='Microsoft.Windows.Common-Controls']]"
    )
    if (-not $dependency) { throw 'The GUI manifest has no Common Controls dependency.' }
    [xml]$testManifest = '<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" />'
    $null = $testManifest.DocumentElement.AppendChild($testManifest.ImportNode($dependency, $true))
    $testManifest.Save($manifestPath)

    $mt = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\mt.exe" -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending | Select-Object -First 1
    $mtPath = if ($mt) { $mt.FullName } else { 'mt.exe' }

    & $mtPath -nologo -manifest $manifestPath "-outputresource:$executable;#1"
    if ($LASTEXITCODE -ne 0) { Stop-WithExit 'mt failed' }

    # The contained-bash scenarios must fail loudly, not pass vacuously, when bash is missing.
    # An explicit TT_REQUIRE_BASH=0 from the caller is respected.
    if ($env:TT_REQUIRE_BASH -ne '0') { $env:TT_REQUIRE_BASH = '1' }

    # Tests leave folders in the temp directory; with one of its own they go together.
    $testTemp = Join-Path $tempRoot "tt-lib-tests-$PID"
    $null = New-Item -ItemType Directory -Force -Path $testTemp
    $ownTemp = $env:TEMP, $env:TMP
    $env:TEMP = $env:TMP = $testTemp

    $ErrorActionPreference = 'Continue'
    try {
        & $executable @Filters 2>&1 | ForEach-Object { "$_" }
        $testExit = $LASTEXITCODE
    }
    finally {
        $env:TEMP, $env:TMP = $ownTemp
        Remove-Item -LiteralPath $testTemp -Recurse -Force -ErrorAction SilentlyContinue
    }
    Write-Output "EXIT=$testExit"
    exit $testExit
}
finally {
    Pop-Location
}
