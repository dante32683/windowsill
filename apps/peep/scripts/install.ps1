# Builds Peep and installs it in %ProgramFiles%\Peep as a front copy and a signed uiAccess resident copy, then starts
# it through the desktop Explorer (scripts/uiaccess-install.psm1 explains each step). From an elevated shell:
#   pwsh -NoProfile -File apps/peep/scripts/install.ps1 [-NoBuild] [-NoStart]
#   pwsh -NoProfile -File apps/peep/scripts/install.ps1 -Uninstall
# -NoBuild installs this checkout's target\release as it is (copy a build from another PC there first).
# -FfmpegDirectory installs the ffmpeg bundle beside it for the preview card's Convert and Trim (Resolve-Bundle ffmpeg
# in scripts/bundles.psm1 returns one; the suite installer passes its copy); without it the card uses ffmpeg on PATH.
param([switch]$NoBuild, [switch]$NoStart, [switch]$Uninstall, [string]$FfmpegDirectory)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$workspace = Split-Path (Split-Path $repo)  # windowsill root: Cargo.lock and target\ live here
Import-Module (Join-Path $workspace 'scripts\uiaccess-install.psm1') -Force
if ($Uninstall) {
    Uninstall-SillApp -Name Peep -Exe peep.exe
    exit 0
}
if (-not $NoBuild) {
    cargo build --release -p peep --manifest-path "$workspace\Cargo.toml"
    if ($LASTEXITCODE) { throw 'Peep build failed' }
}
Install-SillApp -Name Peep -Exe peep.exe -Source "$workspace\target\release" -Ffmpeg $FfmpegDirectory -NoStart:$NoStart
exit 0
