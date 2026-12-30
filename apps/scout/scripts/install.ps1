# Builds Scout and installs it in %ProgramFiles%\Scout as a front copy and a signed uiAccess resident copy, then starts
# it through the desktop Explorer (scripts/uiaccess-install.psm1 explains each step). From an elevated shell:
#   pwsh -NoProfile -File apps/scout/scripts/install.ps1 [-NoBuild] [-NoStart]
#   pwsh -NoProfile -File apps/scout/scripts/install.ps1 -Uninstall
# -NoBuild installs this checkout's target\release as it is (copy a build from another PC there first).
# Each install also applies the "defenderExclusionForSearch" setting (scripts/defender-exclusion.ps1).
# -FfmpegDirectory installs the ffmpeg bundle beside it for the preview card's Convert and Trim (Resolve-Bundle ffmpeg
# in scripts/bundles.psm1 returns one; the suite installer passes its copy); without it the card uses ffmpeg on PATH.
param([switch]$NoBuild, [switch]$NoStart, [switch]$Uninstall, [string]$FfmpegDirectory)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$workspace = Split-Path (Split-Path $repo)  # windowsill root: Cargo.lock and target\ live here
Import-Module (Join-Path $workspace 'scripts\uiaccess-install.psm1') -Force
$defender = Join-Path $PSScriptRoot 'defender-exclusion.ps1'
if ($Uninstall) {
    Uninstall-SillApp -Name Scout -Exe scout.exe -Extra scout.com
    & $defender -Remove
    exit 0
}
if (-not $NoBuild) {
    cargo build --release -p scout --manifest-path "$workspace\Cargo.toml"
    if ($LASTEXITCODE) { throw 'Scout build failed' }
}
Install-SillApp -Name Scout -Exe scout.exe -Source "$workspace\target\release" -Extra @{ 'scout.com' = 'scout-cli.exe' } -RunArguments daemon -Ffmpeg $FfmpegDirectory -NoStart:$NoStart
& $defender
exit 0
