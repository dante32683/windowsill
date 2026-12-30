# The suite uninstaller's step (installer/windowsill.iss runs it elevated with Windows PowerShell 5.1, from
# {app}\payload). Removes every windowsill app found, whichever way it was installed, through each app's own
# uninstall: the files, Run values, certificates, package registrations, the ScoutIndex service, and Scout's
# Defender exclusion. Settings, Stash history, and Flip's undo store stay unless -RemoveData (the uninstaller's
# "Also remove my settings and history"; docs/decisions.md, 2026-11-16), which moves each app's settings and data
# folders to the Recycle Bin and deletes Scout's index.
#   remove.ps1 [-RemoveData]
# Exits 1 when any part failed; the rest still runs.
param([switch]$RemoveData)
$ErrorActionPreference = 'Stop'
# Windows PowerShell's own module folders only: a PSModulePath that lists PowerShell 7's (set by a PowerShell 7
# install or a shell started from one) makes 5.1 load 7's Microsoft.PowerShell.Utility and lose Get-FileHash.
$env:PSModulePath = @("$env:ProgramFiles\WindowsPowerShell\Modules", "$PSHOME\Modules") -join ';'
$payload = Split-Path $PSScriptRoot
function Script([string]$App, [string]$Name = 'install.ps1') { Join-Path $payload "apps\$App\scripts\$Name" }
$programFiles = [Environment]::GetFolderPath('ProgramFiles')
$flipRoot = Join-Path $env:LOCALAPPDATA 'Programs\Flip'
# Test-IdentityCertificate: a certificate of Banners' or Flip's identity package left without its app, which that
# app's uninstall still removes.
Import-Module (Join-Path $payload 'scripts\identity-package.psm1') -Force
Import-Module (Join-Path $payload 'scripts\start-menu.psm1') -Force
Import-Module (Join-Path $payload 'scripts\uiaccess-install.psm1') -Force
$bannersRoot = Join-Path $env:LOCALAPPDATA 'Programs\Banners'

# Each step runs only when its app is there.
$steps = [ordered]@{
    # The service first: it runs from Scout's folder. Its uninstall must run from another copy of scout-index.exe
    # (the payload keeps one), and -Purge deletes the index in %ProgramData%\Scout.
    ScoutIndex = @{
        Present = { [bool](Get-Service ScoutIndex -ErrorAction SilentlyContinue) }
        Remove  = { if ($RemoveData) { & (Script scout 'install-index.ps1') -Uninstall -Purge -NoBuild } else { & (Script scout 'install-index.ps1') -Uninstall -NoBuild } }
    }
    # The folder rather than the exe, so running the uninstall again finishes one that a file in use stopped halfway.
    Scout   = @{ Present = { Test-Path (Join-Path $programFiles 'Scout') }; Remove = { & (Script scout) -Uninstall } }
    Peep    = @{ Present = { Test-Path (Join-Path $programFiles 'Peep') }; Remove = { & (Script peep) -Uninstall } }
    Glimpse = @{ Present = { Test-Path (Join-Path $programFiles 'Glimpse') }; Remove = { & (Script glimpse) -Uninstall } }
    Stash   = @{ Present = { Test-Path (Join-Path $programFiles 'Stash') }; Remove = { & (Script stash) -Uninstall } }
    Banners = @{
        # The journal too: it names apps Banners still holds silenced (apps/banners/scripts/native-settings.psm1).
        Present = { (Test-Path (Join-Path $bannersRoot 'banners.exe')) -or (Test-Path (Join-Path $env:LOCALAPPDATA 'Banners\leases.json')) -or (Get-AppxPackage -Name DanteMartin.Banners) -or (Test-IdentityCertificate Banners) -or (Test-Path (Get-StartShortcutPath Banners)) }
        Remove  = { & (Script banners) -Uninstall }
    }
    Flip    = @{
        Present = { (Test-Path $flipRoot) -or (Get-AppxPackage -Name DanteMartin.Flip) -or (Test-IdentityCertificate Flip) }
        Remove  = { & (Script flip 'uninstall.ps1') }
    }
}

# Whose data "my settings and history" means: the signed-in user's, which isn't this shell's when a standard user's
# uninstall runs as the administrator who approved it. Found through the machine's profile list, which only an
# administrator can write, since that user could point their own environment at someone else's folders. Without a
# desktop Explorer (SSH), this shell's own user.
function Get-DataOwner {
    $own = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $sid = Get-DesktopUserSid
    if (-not $sid -or $sid -eq $own) { return @{ Sid = $own; Roaming = $env:APPDATA; Local = $env:LOCALAPPDATA } }
    $profileFolder = (Get-ItemProperty -LiteralPath "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$sid").ProfileImagePath
    if (-not $profileFolder) { throw "Couldn't find the profile folder of the signed-in user, $sid." }
    $owner = @{ Sid = $sid; Roaming = Join-Path $profileFolder 'AppData\Roaming'; Local = Join-Path $profileFolder 'AppData\Local' }
    foreach ($folder in (Join-Path $profileFolder 'AppData'), $owner.Roaming, $owner.Local) {
        if ((Get-Item -LiteralPath $folder -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "$folder is a link, so the settings and history it leads to stay." }
    }
    $owner
}

# Each app's settings (%APPDATA%\<App>) and data (%LOCALAPPDATA%\<App>: logs, Stash history), and for Flip its undo
# stores (<volume>\.flip-undo-<user SID> on each volume, apps/flip/src/undo.rs), moved to the Recycle Bin rather
# than deleted, so a mistaken tick can be undone.
function Remove-AppData([string]$App, $Owner) {
    Add-Type -AssemblyName Microsoft.VisualBasic
    $folders = @((Join-Path $Owner.Roaming $App), (Join-Path $Owner.Local $App))
    if ($App -eq 'Flip') {
        $sid = $Owner.Sid
        $folders += [IO.DriveInfo]::GetDrives() | Where-Object { $_.DriveType -eq 'Fixed' -and $_.IsReady } |
            ForEach-Object { Join-Path $_.RootDirectory.FullName ".flip-undo-$sid" }
    }
    foreach ($folder in $folders) {
        if (-not (Test-Path -LiteralPath $folder)) { continue }
        if ((Get-Item -LiteralPath $folder -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
            Remove-Item -LiteralPath $folder -Force  # a link: remove the link, never what it points to
        } else {
            [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory($folder, 'OnlyErrorDialogs', 'SendToRecycleBin')
        }
        "Moved $folder to the Recycle Bin."
    }
}

"windowsill uninstall, $(Get-Date -Format s), PowerShell $($PSVersionTable.PSVersion), remove data: $([bool]$RemoveData)"
$failed = @()
foreach ($name in $steps.Keys) {
    try {
        if (-not (& $steps[$name].Present)) { continue }
        "== $name"
        & $steps[$name].Remove
    } catch {
        $failed += $name
        "$name FAILED: $($_.Exception.Message)"
        "  at $($_.InvocationInfo.ScriptName):$($_.InvocationInfo.ScriptLineNumber)"
    }
}
$owner = $null
if ($RemoveData) {
    "== Settings and history"
    try { $owner = Get-DataOwner } catch { $failed += 'settings and history'; "settings and history FAILED: $($_.Exception.Message)" }
}
if ($owner) {
    foreach ($app in 'Banners', 'Flip', 'Glimpse', 'Peep', 'Scout', 'Stash') {
        # Banners' folder holds the journal a retry needs to give the silenced apps their notifications back.
        if ($app -eq 'Banners' -and $failed -contains 'Banners') { "Kept Banners' data, since its uninstall failed."; continue }
        try { Remove-AppData $app $owner } catch { $failed += "$app data"; "$app data FAILED: $($_.Exception.Message)" }
    }
    # The shared update check's state (crates/sill/src/update.rs). Only that file: on a build machine the same
    # folder holds the native bundle cache (scripts/bundles.psm1), which isn't the user's data.
    try {
        $suite = Join-Path $owner.Local 'windowsill'
        $state = Join-Path $suite 'update-check.json'
        if (Test-Path -LiteralPath $state) {
            Add-Type -AssemblyName Microsoft.VisualBasic
            [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile($state, 'OnlyErrorDialogs', 'SendToRecycleBin')
            "Moved $state to the Recycle Bin."
        }
        if ((Test-Path -LiteralPath $suite) -and -not (Get-ChildItem -LiteralPath $suite -Force)) { Remove-Item -LiteralPath $suite; "Removed $suite." }
    } catch { $failed += 'update check state'; "update check state FAILED: $($_.Exception.Message)" }
}
if ($failed) { "Failed: $($failed -join ', ')"; exit 1 }
'Done.'
exit 0
