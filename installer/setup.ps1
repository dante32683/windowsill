# The suite installer's install step (installer/windowsill.iss runs it elevated with Windows PowerShell 5.1, from
# {app}\payload, which holds the release build, the scripts, and the native bundles in the repo's own layout).
# Each app installs through its own scripts/install.ps1, the same script a hand install runs (docs/install.md), so
# there is one home for every step: the uiAccess copies, the quit by WM_CLOSE, the folder checks, the throwaway
# certificates, and Start with Windows on a first install.
#   setup.ps1 -Apps Banners,Flip,Glimpse,Peep,Scout,Stash
#   setup.ps1 -DesktopUserCheck   (exits 0 when Banners and Flip can install for the desktop's user, else 1)
# Banners and Flip sign their identity packages (shipped unsigned in target\release) at install, so they need no
# Developer Mode (scripts/identity-package.psm1).
# The apps are independent: one failing doesn't stop the next. Exits 1 when any failed.
param([string]$Apps, [switch]$DesktopUserCheck)
$ErrorActionPreference = 'Stop'
# Windows PowerShell's own module folders only: a PSModulePath that lists PowerShell 7's (set by a PowerShell 7
# install or a shell started from one) makes 5.1 load 7's Microsoft.PowerShell.Utility and lose Get-FileHash.
$env:PSModulePath = @("$env:ProgramFiles\WindowsPowerShell\Modules", "$PSHOME\Modules") -join ';'
$payload = Split-Path $PSScriptRoot
Import-Module (Join-Path $payload 'scripts\uiaccess-install.psm1') -Force
# Banners and Flip install into the profile of the account running this (%LOCALAPPDATA%\Programs, a per-user package,
# HKCU). When a standard user's Setup runs as the administrator who approved its UAC prompt, that is the
# administrator's profile, not the desktop user's, and Banners' install never finished there (installer stress
# test, 2026-11-17, `users`). Until they install as the desktop user, they're skipped.
$perUserApps = @('Banners', 'Flip')
if ($DesktopUserCheck) { if (Test-DesktopUserIsSelf) { exit 0 } else { exit 1 } }
if (-not $Apps) { throw 'Give -Apps, a comma-separated list of the apps to install.' }
$ffmpeg = Join-Path $payload 'bundles\ffmpeg'
$libheif = Join-Path $payload 'bundles\libheif'
function Script([string]$App, [string]$Name = 'install.ps1') { Join-Path $payload "apps\$App\scripts\$Name" }
function IdentityPackage([string]$Name) { Join-Path $payload "target\release\DanteMartin.$Name.msix" }

# Each app's install, as the steps docs/install.md gives for a hand install with a prebuilt release.
$steps = [ordered]@{
    Peep    = { & (Script peep) -NoBuild -FfmpegDirectory $ffmpeg }
    Glimpse = { & (Script glimpse) -NoBuild }
    Stash   = { & (Script stash) -NoBuild -FfmpegDirectory $ffmpeg }
    # Scout, then its index service (Scout searches the native index by default; docs/decisions.md, 2026-11-14).
    Scout   = {
        & (Script scout) -NoBuild -FfmpegDirectory $ffmpeg
        & (Script scout 'install-index.ps1') -NoBuild
    }
    Banners = { & (Script banners) -NoBuild -IdentityPackage (IdentityPackage Banners) }
    Flip    = { & (Script flip) -NoBuild -IdentityPackage (IdentityPackage Flip) -HeifDirectory $libheif -FfmpegDirectory $ffmpeg }
}
$wanted = @($Apps -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ })
foreach ($app in $wanted) { if (-not $steps.Contains($app)) { throw "Unknown app $app; expected one of $($steps.Keys -join ', ')." } }

"windowsill setup, $(Get-Date -Format s), PowerShell $($PSVersionTable.PSVersion), apps: $($wanted -join ', ')"
$failed = @()
$desktopUser = Test-DesktopUserIsSelf
foreach ($app in $steps.Keys) {
    if ($wanted -notcontains $app) { continue }
    "== $app"
    if (($app -in $perUserApps) -and -not $desktopUser) {
        "Skipped ${app}: it installs into the account running Setup, $env:USERNAME, which isn't the signed-in user."
        continue
    }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    try {
        & $steps[$app]
        "$app installed ($([int]$clock.Elapsed.TotalSeconds) s)."
    } catch {
        $failed += $app
        "$app FAILED: $($_.Exception.Message)"
        "  at $($_.InvocationInfo.ScriptName):$($_.InvocationInfo.ScriptLineNumber)"
    }
}
if ($failed) { "Failed: $($failed -join ', ')"; exit 1 }
'Done.'
exit 0
