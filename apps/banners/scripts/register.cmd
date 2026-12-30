@echo off
rem Registers the sparse package for the root target\release\banners.exe. Requires Developer Mode and a prior release build.
rem From a sandboxed (MSIX) shell, launch this script through explorer.exe so registration is not virtualized.
setlocal
pushd "%~dp0.."
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -Command "$ErrorActionPreference = 'Stop'; try { $root = (Get-Location).Path; $release = [IO.Path]::GetFullPath((Join-Path $root '..\..\target\release')); $name = 'DanteMartin.Banners'; $exe = Join-Path $release 'banners.exe'; if (-not (Test-Path $exe)) { throw 'Missing the root target\release\banners.exe. Run cargo build --release -p banners first.' }; Add-AppxPackage -Register (Join-Path $root 'pkg\AppxManifest.xml') -ExternalLocation $release; if (-not (Get-AppxPackage -Name $name)) { throw 'Package registration did not complete.' }; Write-Output ('Registered ' + $name) } catch { Write-Error $_; exit 1 }"
set "RC=%ERRORLEVEL%"
popd
exit /b %RC%
