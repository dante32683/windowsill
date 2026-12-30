# Tests the uninstall's restore of the apps Banners silenced (apps/banners/scripts/native-settings.psm1) against a
# disposable registry key and journal, without installing or starting an app. It also runs under Windows PowerShell 5.1,
# which the suite's uninstaller uses:
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/test-banners-uninstall.ps1
$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot '..\apps\banners\scripts\native-settings.psm1') -Force
$settings = 'Software\windowsill-banners-uninstall-test-' + [guid]::NewGuid()
$journal = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString() + '.json')
$root = [Microsoft.Win32.Registry]::CurrentUser
# A name with subkeys and one with wildcard characters, as real notifiers have.
$nested = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
$odd = 'Vendor.App[1]!Main*'
$changed = 'Vendor.ChangedSince'
function Silence([string]$Name) {
    $key = $root.CreateSubKey("$settings\$Name")
    $key.SetValue('ShowBanner', 0, 'DWord'); $key.SetValue('SoundFile', '', 'String'); $key.SetValue('Other', 7, 'DWord')
    $key.Dispose()
}
function Value([string]$Name, [string]$Value) {
    $key = $root.OpenSubKey("$settings\$Name")
    try { $key.GetValue($Value) } finally { $key.Dispose() }
}
try {
    Silence $nested; Silence $odd; Silence $changed
    $key = $root.CreateSubKey("$settings\$changed"); $key.SetValue('ShowBanner', 1, 'DWord'); $key.Dispose()
    $leases = @{ $changed = @{ ShowBanner = 0; SoundFile = 'own.wav' }; $nested = @{ ShowBanner = $null; SoundFile = $null }; $odd = @{ ShowBanner = 1; SoundFile = 'custom.wav' } }
    [IO.File]::WriteAllText($journal, ($leases | ConvertTo-Json -Depth 3))
    Restore-NativeNotifications -Journal $journal -Settings $settings | Out-Null
    if ($null -ne (Value $nested 'ShowBanner') -or $null -ne (Value $nested 'SoundFile')) { throw 'A value that was absent must be deleted.' }
    if ((Value $odd 'ShowBanner') -ne 1 -or (Value $odd 'SoundFile') -cne 'custom.wav') { throw 'An earlier value must come back.' }
    if ((Value $changed 'ShowBanner') -ne 1 -or (Value $changed 'SoundFile') -cne 'own.wav') { throw 'What the user changed since must stay, and the rest come back.' }
    if ((Value $odd 'Other') -ne 7) { throw 'Other values must stay.' }
    if (Test-Path -LiteralPath $journal) { throw 'The journal must be gone once restored.' }
    # Nothing to restore: no journal, and the empty one a clean quit leaves.
    Restore-NativeNotifications -Journal $journal -Settings $settings
    [IO.File]::WriteAllText($journal, '{}')
    Restore-NativeNotifications -Journal $journal -Settings $settings
    if (Test-Path -LiteralPath $journal) { throw 'An empty journal must go too.' }
    # An unreadable journal doesn't block the uninstall, and stays.
    [IO.File]::WriteAllText($journal, '{')
    Restore-NativeNotifications -Journal $journal -Settings $settings -WarningAction SilentlyContinue
    if (-not (Test-Path -LiteralPath $journal)) { throw 'An unreadable journal must stay.' }
    'Banners uninstall restore checks passed.'
} finally {
    $root.DeleteSubKeyTree($settings, $false)
    Remove-Item -LiteralPath $journal -Force -ErrorAction SilentlyContinue
}
