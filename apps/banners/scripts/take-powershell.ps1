# Makes Banners take Windows PowerShell 5.1's toasts (the ones toast.ps1 sends), for test and perf runs: a fresh
# install's app list starts empty (chosen 2026-11-21). A settings file that already lists PowerShell is left as it
# is; Banners' settings watcher picks up a change within a second. Runs in Windows PowerShell 5.1 or PowerShell 7.
$aumid = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
$path = Join-Path $env:LOCALAPPDATA 'Banners\settings.json'
$settings = if (Test-Path $path) { Get-Content $path -Raw | ConvertFrom-Json } else { [pscustomobject]@{} }
if (-not $settings.PSObject.Properties['apps']) {
    $settings | Add-Member -NotePropertyName apps -NotePropertyValue ([pscustomobject]@{})
}
if ($settings.apps.PSObject.Properties[$aumid]) { return }
$settings.apps | Add-Member -NotePropertyName $aumid -NotePropertyValue ([pscustomobject]@{ mode = 'handled' })
New-Item -ItemType Directory -Force (Split-Path $path) | Out-Null
# UTF-8 without a byte-order mark, which Banners' JSON parser would refuse; Set-Content in 5.1 writes one.
[IO.File]::WriteAllText($path, ($settings | ConvertTo-Json -Depth 20), [Text.UTF8Encoding]::new($false))
