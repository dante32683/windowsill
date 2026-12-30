# Applies the opt-in setting "defenderExclusionForSearch" in %APPDATA%\Scout\settings.json (docs/design.md,
# Settings): a Microsoft Defender process exclusion for Scout's front copy, %ProgramFiles%\Scout\scout.exe, which
# runs the popup's content search helper (scout.exe grep-worker) and `scout grep`. Defender scanning each file the
# helper opens is what makes a large content search slow (docs/content-search-plan.md, "Defender is the cost").
# The uiAccess resident, scout-uia.exe, which draws previews, is never excluded.
#
# Scout itself can't change Defender (it runs at the user's rights), so this runs elevated: install.ps1 runs it
# after each install, and after editing the setting you can run it alone. From an elevated shell:
#   pwsh -NoProfile -File apps/scout/scripts/defender-exclusion.ps1 [-InstallDir <dir>] [-SettingsPath <file>]
#   pwsh -NoProfile -File apps/scout/scripts/defender-exclusion.ps1 -Remove
# The setting must be exactly true (a JSON boolean, as Scout reads it). True: adds the exclusion if it's missing.
# Anything else: changes nothing (decided 2026-11-15: never change Defender while the setting is off), and says so
# if an exclusion for that path is still there. -Remove takes it out, whatever the setting says; install.ps1
# -Uninstall runs that.
param(
    [string]$InstallDir = (Join-Path $env:ProgramFiles 'Scout'),
    [string]$SettingsPath = (Join-Path $env:APPDATA 'Scout\settings.json'),
    [switch]$Remove
)
$ErrorActionPreference = 'Stop'
$principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this from an elevated shell: changing Defender needs admin rights.'
}
$exe = Join-Path $InstallDir 'scout.exe'
$wanted = $false
if (-not $Remove -and (Test-Path -LiteralPath $SettingsPath)) {
    try {
        # `-eq $true` would also accept "true" and 1, which Scout reads as off.
        $value = (Get-Content -Raw -LiteralPath $SettingsPath | ConvertFrom-Json).defenderExclusionForSearch
        $wanted = $value -is [bool] -and $value
    } catch {
        Write-Warning "Couldn't read $SettingsPath ($($_.Exception.Message)); treating the setting as off."
    }
}
try {
    $present = @((Get-MpPreference).ExclusionProcess) -contains $exe
} catch {
    Write-Host "Defender isn't available here ($($_.Exception.Message)); nothing changed."
    exit 0
}
if ($Remove) {
    if ($present) { Remove-MpPreference -ExclusionProcess $exe; Write-Host "Removed the Defender process exclusion for $exe." }
    else { Write-Host "No Defender process exclusion for $exe; nothing changed." }
} elseif ($wanted -and -not $present) {
    Add-MpPreference -ExclusionProcess $exe
    Write-Host "Added a Defender process exclusion for $exe."
} elseif ($present -and -not $wanted) {
    Write-Host "defenderExclusionForSearch is off, but $exe is still excluded; run this script with -Remove to take it out."
} else {
    Write-Host "Defender exclusion for $exe unchanged ($(if ($present) { 'present' } else { 'absent' }))."
}
exit 0
