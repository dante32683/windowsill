<#
.SYNOPSIS
    The windowsill quality gate: fmt, clippy, tests, the docs check, and the size ratchet.

.DESCRIPTION
    Run it from a PowerShell 7 session on a PC with memory to spare: it compiles the whole workspace unless
    -Package narrows it.

    For each package given (or the whole workspace when none is):
      cargo fmt --check, cargo clippy --all-targets -- -D warnings, cargo test.
    The docs check (`python scripts/check-docs.py`), the test-clock check (`python scripts/check-test-clocks.py`,
    which keeps clock-bound test waits out), and the size ratchet (scripts/check-size.ps1), for Stash (or the whole
    workspace) setup's startup registration test (scripts/test-stash-startup.ps1), and for Banners its uninstall's
    restore test (scripts/test-banners-uninstall.ps1), run right after fmt,
    before the slow clippy and test steps, since they need no build. It stops at the first failure, exits
    nonzero, and prints GATE PASSED only when every step passed.

.PARAMETER Package
    Cargo package names (`stash`, `sill`, ...). Separate arguments, or one string such as "stash -p sill"; a
    stray -p is ignored. Omit for the whole workspace.

.PARAMETER NoDesktop
    Skip tests whose names start with `desktop_`: they build real windows on a compositor and fail without a signed-in
    desktop session ("Access is denied" over SSH). Pass it for a gate run over SSH.

.EXAMPLE
    pwsh -NoProfile -File scripts/check.ps1 -Package sill
    pwsh -NoProfile -File scripts/check.ps1
#>
[CmdletBinding()]
param([string[]]$Package = @(), [switch]$NoDesktop)

$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')

# Split on whitespace and commas so one quoted list works, and drop a stray -p.
$packages = @($Package | ForEach-Object { $_ -split '[\s,]+' } | Where-Object { $_ -and $_ -ne '-p' })
# @() around the if: an if expression unrolls a one-item array to a string, and splatting a string passes its
# characters (`cargo clippy - - w o r k s p a c e`).
$scope = @(if ($packages.Count -gt 0) { $packages | ForEach-Object { '-p'; $_ } } else { '--workspace' })

function Invoke-Step {
    param([Parameter(Mandatory)][string]$Name, [Parameter(Mandatory)][scriptblock]$Command)

    Write-Host ""
    Write-Host "== $Name" -ForegroundColor Cyan
    & $Command
    if ($LASTEXITCODE -ne 0) {
        Write-Host ""
        Write-Host "GATE FAILED: $Name" -ForegroundColor Red
        exit 1
    }
}

# cargo fmt takes -p for a package but has no --workspace spelling; plain `cargo fmt` covers the workspace.
$fmtScope = @(if ($packages.Count -gt 0) { $scope })
Invoke-Step 'fmt' { cargo fmt --check @fmtScope }
Invoke-Step 'check-docs' { python scripts/check-docs.py }
Invoke-Step 'check-test-clocks' { python scripts/check-test-clocks.py }
Invoke-Step 'size ratchet' { & (Join-Path $PSScriptRoot 'check-size.ps1') }
# Setup's Stash registration (scripts/uiaccess-install.psm1) writes only a scratch registry key; it needs no build.
if ($packages.Count -eq 0 -or $packages -contains 'stash') {
    Invoke-Step 'stash setup startup' { pwsh -NoProfile -File (Join-Path $PSScriptRoot 'test-stash-startup.ps1') }
}
# The uninstall's restore of other apps' notification settings, against a scratch key, in the PowerShell it runs under.
if ($packages.Count -eq 0 -or $packages -contains 'banners') {
    Invoke-Step 'banners uninstall' { powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'test-banners-uninstall.ps1') }
}
Invoke-Step 'clippy' { cargo clippy @scope --all-targets -- -D warnings }
# trim-win tests the ffmpeg that setup installs, not only the full one on PATH: a demuxer missing from the minimal
# build once broke every trim that joins pieces, and no test ran against it.
if (-not $env:TRIM_WIN_MINIMAL_FFMPEG_DIR -and ($packages.Count -eq 0 -or $packages -contains 'trim-win')) {
    Import-Module (Join-Path $PSScriptRoot 'bundles.psm1') -Force
    $env:TRIM_WIN_MINIMAL_FFMPEG_DIR = Resolve-Bundle -Name ffmpeg
}
# `desktop_` tests need a signed-in desktop session (see -NoDesktop).
$testArgs = @(if ($NoDesktop) { '--'; '--skip'; 'desktop_' })
Invoke-Step 'test' { cargo test @scope @testArgs }

Write-Host ""
Write-Host 'GATE PASSED' -ForegroundColor Green
