# Installs or updates the ScoutIndex service (Scout's native file index, running as SYSTEM) from the release
# build, or removes it. Run elevated. Scout itself installs separately, through install.ps1.
#   install-index.ps1 [-NoBuild]           build, copy to %ProgramFiles%\Scout, register, and start
#   install-index.ps1 -Uninstall [-Purge]  stop and remove the service; -Purge also deletes %ProgramData%\Scout
param([switch]$NoBuild, [switch]$Uninstall, [switch]$Purge)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$workspace = Split-Path (Split-Path $repo)  # windowsill root: Cargo.lock and target\ live here
$admin = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $admin.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run install-index.ps1 from an elevated shell: the service runs as SYSTEM.'
}
if ($Purge -and -not $Uninstall) { throw '-Purge goes with -Uninstall.' }
# Removing never builds: the build output is only read, and a machine without Rust must still uninstall.
if (-not $NoBuild -and -not $Uninstall) {
    cargo build --release -p scout-index-service --manifest-path "$workspace\Cargo.toml"
    if ($LASTEXITCODE) { throw 'scout-index build failed' }
}
# The build output does the work, never the installed copy: install replaces that copy, and uninstall deletes it.
$exe = Join-Path $workspace 'target\release\scout-index.exe'
if ($Uninstall) {
    $arguments = @('uninstall') + $(if ($Purge) { @('--purge') } else { @() })
} else {
    $arguments = @('install')
}
& $exe @arguments
if ($LASTEXITCODE) { throw "scout-index $($arguments -join ' ') failed" }
exit 0
