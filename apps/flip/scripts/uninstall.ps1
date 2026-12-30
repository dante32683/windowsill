# Remove Flip's per-user identity package registration, its certificate, its Start menu shortcut, and its files in
# %LOCALAPPDATA%\Programs\Flip. Converted files and undo stores remain. Run from an elevated shell: the certificate
# is in LocalMachine\TrustedPeople (scripts/identity-package.psm1).
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
Import-Module (Join-Path (Split-Path (Split-Path (Split-Path $PSScriptRoot))) 'scripts\identity-package.psm1') -Force
Import-Module (Join-Path (Split-Path (Split-Path (Split-Path $PSScriptRoot))) 'scripts\start-menu.psm1') -Force
Assert-IdentityElevated
$name = 'DanteMartin.Flip'
$package = Get-AppxPackage -Name $name
if ($package) { $package | Remove-AppxPackage }
if (Get-AppxPackage -Name $name) { throw "$name is still registered." }
Remove-IdentityCertificate -App Flip
# The shortcuts install.ps1 writes, each only when it opens a file in Flip's install folder (a shortcut of the same
# name from another app stays; scripts/start-menu.psm1).
foreach ($shortcutName in @('Flip', 'Flip settings')) {
    Remove-StartShortcut -Name $shortcutName -Folder (Join-Path $env:LOCALAPPDATA 'Programs\Flip')
}
# The version folders (exes, the shell DLL, and both native bundles). Explorer may still hold the current shell DLL
# until it restarts, so what can't go now is named instead of failing the uninstall.
$installRoot = Join-Path $env:LOCALAPPDATA 'Programs\Flip'
if (Test-Path -LiteralPath $installRoot) {
    if ((Get-Item -LiteralPath $installRoot -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        Remove-Item -LiteralPath $installRoot -Force  # a link: remove the link, never what it points to
    } else {
        Remove-Item -LiteralPath $installRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $installRoot) {
        Write-Warning "Left $installRoot (a file is in use, likely by Explorer); delete it after signing out."
    }
}
Write-Host 'Flip is unregistered.'
