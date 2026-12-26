#requires -Version 7
<#
.SYNOPSIS
Runs the app's server package scripts in clean Ubuntu and Debian containers.

.DESCRIPTION
Package names and apt output change between releases (Ubuntu 24.04 turned nginx-light into a
transitional package that pulls in nginx; a purge simulation prints Purg lines). This check dumps
the scripts exactly as the app generates them and, in a fresh container of every listed release,
installs nginx the way the site switch-on does, removes it the way the switch-off does, and
purges nftables the way the MTProto removal does. Each release prints PASS, FAIL with the reason,
or SKIP when its image cannot be pulled. Nothing outside the containers is changed.

Needs Docker and the Rust toolchain. Takes a few minutes: each container refreshes its package
lists and downloads nginx.
#>
[CmdletBinding()]
param(
    [string[]]$Images = @('ubuntu:22.04', 'ubuntu:24.04', 'ubuntu:26.04', 'ubuntu:26.10', 'debian:12', 'debian:13')
)

$ErrorActionPreference = 'Stop'
$dump = Join-Path ([IO.Path]::GetTempPath()) ('tt-package-scripts-' + [Guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Path $dump | Out-Null

# The library test binary needs the manifest run-rust-lib-tests.ps1 embeds, so the dump runs
# through it.
$env:TT_SCRIPT_DUMP_DIR = $dump
try {
    $run = & (Join-Path $PSScriptRoot 'run-rust-lib-tests.ps1') dump_package_scripts_for_the_container_check --ignored
    if (($run | Select-Object -Last 1) -ne 'EXIT=0') { throw 'the test binary could not dump the scripts' }
} finally {
    Remove-Item Env:TT_SCRIPT_DUMP_DIR
}
foreach ($name in 'nginx-ensure.sh', 'site-removal-ours.sh', 'nftables-purge.sh') {
    if (-not (Test-Path (Join-Path $dump $name))) { throw "missing dumped script $name" }
}

# The scenario runs as root inside the container, so the scripts get no sudo prefix.
$scenario = @'
set -u
export DEBIAN_FRONTEND=noninteractive
fail() { echo "FAIL $*"; exit 1; }
. /etc/os-release
echo "OS $PRETTY_NAME"
apt-get update -qq >/dev/null 2>&1 || fail "apt-get update"
out=$(bash /s/nginx-ensure.sh 2>&1)
echo "$out" | grep -qx NGINX_INSTALLED || fail "switch-on did not install nginx: $out"
echo "  marker: $(cat /opt/trusttunnel/.tt-installed-nginx)"
dpkg -l | awk '/^ii/ && $2 ~ /nginx/ {print "  installed:", $2}'
out=$(bash /s/site-removal-ours.sh 2>&1)
echo "$out" | grep -q NGINX_KEPT && fail "switch-off kept nginx: $out"
left=$(dpkg -l | awk '/^ii/ && $2 ~ /nginx/ {print $2}' | tr '\n' ' ')
[ -z "$left" ] || fail "switch-off left packages: $left"
[ ! -e /opt/trusttunnel/.tt-installed-nginx ] || fail "switch-off left the nginx marker"
apt-get install -y -qq nftables >/dev/null 2>&1 || fail "could not install nftables"
out=$(bash /s/nftables-purge.sh 2>&1)
echo "$out" | grep -qx NFT_PURGED || fail "MTProto removal kept nftables: $out"
dpkg -s nftables >/dev/null 2>&1 && fail "nftables still installed"
echo PASS
'@
[IO.File]::WriteAllText((Join-Path $dump 'scenario.sh'), $scenario.Replace("`r`n", "`n"))

$failed = 0
foreach ($image in $Images) {
    docker pull -q $image 2>&1 | Out-Null
    if ($LASTEXITCODE -ne 0) {
        Write-Host ("SKIP  {0}  (image not available)" -f $image)
        continue
    }
    $out = docker run --rm -v "${dump}:/s:ro" $image bash /s/scenario.sh 2>&1
    $last = ($out | Select-Object -Last 1)
    if ($last -eq 'PASS') {
        Write-Host ("PASS  {0}" -f $image)
    } else {
        $failed++
        Write-Host ("FAIL  {0}" -f $image)
    }
    $out | ForEach-Object { Write-Host ("      " + $_) }
}

Remove-Item -Recurse -Force $dump
if ($failed -gt 0) { exit 1 }
