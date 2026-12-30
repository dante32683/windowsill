# Builds Banners and installs the executable for this user in %LOCALAPPDATA%\Programs\Banners, then registers its
# identity package and starts it. Banners applies its own Start with Windows setting each time it starts.
# Run from an elevated shell (the package is signed with a certificate the machine trusts):
#   pwsh -NoProfile -File apps/banners/scripts/install.ps1 [-NoBuild] [-IdentityPackage <unsigned .msix>]
#   pwsh -NoProfile -File apps/banners/scripts/install.ps1 -Uninstall
# The identity package (pkg\: the manifest and its assets) is packed with the Windows SDK's makeappx into
# target\release\DanteMartin.Banners.msix unless -IdentityPackage gives one (the suite installer's, built at release
# time), then signed here with a throwaway certificate (scripts/identity-package.psm1) and registered with this
# folder as its external location. Developer Mode isn't needed.
# -Uninstall quits Banners, gives the apps it handled Windows' own banners and sounds back (native-settings.psm1, for
# when Banners wasn't running to do it), and removes the package registration, its certificate, its Run value, and its
# files. Settings and logs in %LOCALAPPDATA%\Banners stay.
param([switch]$NoBuild, [switch]$Uninstall, [string]$IdentityPackage)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$workspace = Split-Path (Split-Path $repo)  # windowsill root: Cargo.lock and target\ live here
Import-Module (Join-Path $workspace 'scripts\uiaccess-install.psm1') -Force
Import-Module (Join-Path $workspace 'scripts\identity-package.psm1') -Force
Import-Module (Join-Path $workspace 'scripts\start-menu.psm1') -Force
Import-Module (Join-Path $PSScriptRoot 'native-settings.psm1') -Force
Assert-IdentityElevated
$dir = Join-Path $env:LOCALAPPDATA 'Programs\Banners'
$exe = Join-Path $dir 'banners.exe'
$package = 'DanteMartin.Banners'
# The signed copy of the identity package, kept beside the exe (Windows copies what it needs at registration) so a
# failed update can register it again. A new one is signed into identity.new.msix and replaces it once registered.
$signed = Join-Path $dir 'identity.msix'
$staged = Join-Path $dir 'identity.new.msix'
# Quit the installed copy by posting WM_CLOSE to its window, never by running the installed exe: this shell may be
# elevated, and the exe sits in a folder a normal-rights program can write (docs/decisions.md, 2026-11-14).
# Quitting cleanly matters: Banners hands Windows' own banners and sounds back as it quits.
Stop-SillApp -Name Banners -Exe banners.exe
if (Get-Process banners -ErrorAction SilentlyContinue | Where-Object { -not $_.Path }) {
    # An unelevated shell can't read an elevated process's path, or post to its window.
    throw 'Banners is running elevated, so this shell could not quit it. Run this from an elevated shell.'
}
if ($Uninstall) {
    # Before anything is removed, so a failure here leaves the whole uninstall to run again.
    Restore-NativeNotifications
    Get-AppxPackage -Name $package | Remove-AppxPackage
    if (Get-AppxPackage -Name $package) { throw "$package is still registered." }
    # Banners' own Run value, only while it names this install's exe (apps/banners/src/platform/registry.rs).
    $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
    $run = (Get-ItemProperty -Path $runKey -Name Banners -ErrorAction SilentlyContinue).Banners
    if ($run -and $run -ieq "`"$exe`"") { Remove-ItemProperty -Path $runKey -Name Banners; "Removed the Banners Run value." }
    Remove-IdentityCertificate -App Banners
    Remove-StartShortcut -Name Banners -Folder $dir
    foreach ($path in $exe, (Join-Path $dir 'themes'), (Join-Path $dir 'Assets'), $signed, $staged) {
        if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Recurse -Force; "Removed $path" }
    }
    if ((Test-Path -LiteralPath $dir) -and -not (Get-ChildItem -LiteralPath $dir -Force)) { Remove-Item -LiteralPath $dir; "Removed $dir" }
    exit 0
}
if (-not $NoBuild) {
    cargo build --release -p banners --manifest-path "$workspace\Cargo.toml"
    if ($LASTEXITCODE) { throw 'build failed' }
}
if (-not $IdentityPackage) {
    $IdentityPackage = New-IdentityPackage -Source (Join-Path $repo 'pkg') -Destination "$workspace\target\release\$package.msix"
}
if (-not (Test-Path -LiteralPath $IdentityPackage -PathType Leaf)) { throw "No identity package at $IdentityPackage." }
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item "$workspace\target\release\banners.exe" $exe -Force
New-Item -ItemType Directory -Force (Join-Path $dir 'themes') | Out-Null
Copy-Item "$repo\assets\themes\*.json" (Join-Path $dir 'themes') -Force
# The manifest's logos, beside the exe as well as in the package: Windows resolves them in the external location
# (Microsoft Learn, "Grant package identity by packaging with external location manually", Optional steps).
Copy-Item -LiteralPath "$repo\pkg\Assets" -Destination $dir -Recurse -Force
# The registration there (an older signed one, a loose-file one from Developer Mode, or one from another external
# location such as a test build) has the same version, which blocks the new one, so it goes first. A failed update
# registers the previous signed package again (its certificate stays trusted until the new one holds); a loose-file
# registration can't be restored from here.
$existing = Get-AppxPackage -Name $package
$previous = if ($existing -and -not $existing.IsDevelopmentMode -and (Test-Path -LiteralPath $signed -PathType Leaf)) { $signed }
$thumbprint = Set-IdentityPackageSignature -App Banners -Unsigned $IdentityPackage -Destination $staged
$removed = $false
try {
    if ($existing) { $existing | Remove-AppxPackage }
    $removed = $true
    Add-AppxPackage -Path $staged -ExternalLocation $dir
    if (-not (Get-AppxPackage -Name $package)) { throw 'Banners package registration did not complete.' }
} catch {
    $failure = $_
    try { Remove-IdentityCertificate -App Banners -Only $thumbprint | Out-Null }
    catch { Write-Warning "Couldn't remove the new certificate $thumbprint : $_" }
    Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
    if (-not $removed) { throw "Banners registration failed; the previous registration is unchanged: $failure" }
    $unregistered = 'Banners is now unregistered, so it has no package identity; fix the cause and run this script again.'
    if (-not $previous) { throw "Banners registration failed: $failure $unregistered" }
    try {
        Add-AppxPackage -Path $previous -ExternalLocation $dir
        if (-not (Get-AppxPackage -Name $package)) { throw 'the previous registration did not come back' }
    } catch {
        throw "Banners registration failed: $failure Restoring the previous one also failed: $_ $unregistered"
    }
    throw "Banners registration failed; the previous registration was restored: $failure"
}
Move-Item -LiteralPath $staged -Destination $signed -Force
Remove-IdentityCertificate -App Banners -Except $thumbprint
Set-StartShortcut -Name Banners -Target $exe -Description 'Grouped notification cards in place of Windows'' banners'
# Start it through the desktop Explorer, so it runs with normal rights even when this shell is elevated (agents'
# shells are): started from here it inherited the admin token, and no app in the suite runs elevated. This also
# keeps Banners off this shell's working folder (often a worktree about to be removed). Started this way it applies
# its own Start with Windows setting, as at any launch.
if (Start-ViaExplorer $exe) {
    "Installed $exe and started Banners."
} else {
    "Installed $exe. No desktop Explorer here (an SSH session?); start it at the desktop: & '$exe'"
}
exit 0
