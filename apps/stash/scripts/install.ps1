# Builds Stash and installs it in %ProgramFiles%\Stash as a front copy and a signed uiAccess resident copy, then starts
# it through the desktop Explorer (scripts/uiaccess-install.psm1 explains each step). From an elevated shell:
#   pwsh -NoProfile -File apps/stash/scripts/install.ps1 [-NoBuild] [-NoStart]
#   pwsh -NoProfile -File apps/stash/scripts/install.ps1 -Uninstall
# -RegisterStartup registers an already installed Stash for the current account without starting it.
# Uninstall removes only the desktop user's value, so another account's value stays until that account deletes it.
# -NoBuild installs this checkout's target\release as it is (copy a build from another PC there first).
# -FfmpegDirectory installs the ffmpeg bundle beside it for the preview card's Convert and Trim (Resolve-Bundle ffmpeg
# in scripts/bundles.psm1 returns one; the suite installer passes its copy); without it the card uses ffmpeg on PATH.
# -ReplacePrivate installs over a private build (below), which this script otherwise refuses to replace.
param([switch]$NoBuild, [switch]$NoStart, [switch]$Uninstall, [string]$FfmpegDirectory, [switch]$ReplacePrivate, [switch]$RegisterStartup)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$workspace = Split-Path (Split-Path $repo)  # windowsill root: Cargo.lock and target\ live here
Import-Module (Join-Path $workspace 'scripts\uiaccess-install.psm1') -Force
if ($RegisterStartup) {
    if ($Uninstall) { throw '-RegisterStartup and -Uninstall are mutually exclusive.' }
    Register-StashStartup
    exit 0
}
if ($Uninstall) {
    Uninstall-SillApp -Name Stash -Exe stash.exe
    exit 0
}
# A private build (Stash with an extension, `crate::extension`) keeps the inbound firewall rule "Stash sync" while it
# is installed, and its own installer removes it on uninstall. Replacing that build with this one drops its extension
# without a word, which happened twice on 2026-11-21, so it takes -ReplacePrivate.
if (-not $ReplacePrivate -and (Get-NetFirewallRule -DisplayName 'Stash sync' -ErrorAction SilentlyContinue)) {
    throw "A private Stash build is installed here (its 'Stash sync' firewall rule is present). Install that build " +
        "with its own scripts\install.ps1, or pass -ReplacePrivate to put this public Stash in its place."
}
if (-not $NoBuild) {
    cargo build --release -p stash --manifest-path "$workspace\Cargo.toml"
    if ($LASTEXITCODE) { throw 'Stash build failed' }
}
Install-SillApp -Name Stash -Exe stash.exe -Source "$workspace\target\release" -Ffmpeg $FfmpegDirectory -NoStart:$NoStart
exit 0
