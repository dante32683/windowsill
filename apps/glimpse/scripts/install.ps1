# Builds Glimpse and installs it in %ProgramFiles%\Glimpse as a front copy and a signed uiAccess resident copy, then starts
# it through the desktop Explorer (scripts/uiaccess-install.psm1 explains each step). From an elevated shell:
#   pwsh -NoProfile -File apps/glimpse/scripts/install.ps1 [-NoBuild] [-NoStart]
#   pwsh -NoProfile -File apps/glimpse/scripts/install.ps1 -Uninstall
# -NoBuild installs this checkout's target\release as it is (copy a build from another PC there first).
param([switch]$NoBuild, [switch]$NoStart, [switch]$Uninstall)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$workspace = Split-Path (Split-Path $repo)  # windowsill root: Cargo.lock and target\ live here
Import-Module (Join-Path $workspace 'scripts\uiaccess-install.psm1') -Force
if ($Uninstall) {
    Uninstall-SillApp -Name Glimpse -Exe glimpse.exe
    exit 0
}
if (-not $NoBuild) {
    cargo build --release -p glimpse --manifest-path "$workspace\Cargo.toml"
    if ($LASTEXITCODE) { throw 'Glimpse build failed' }
}
Install-SillApp -Name Glimpse -Exe glimpse.exe -Source "$workspace\target\release" -NoStart:$NoStart
exit 0
