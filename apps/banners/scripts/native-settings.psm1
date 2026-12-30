# Gives apps their own Windows notification settings back from Banners' recovery journal, for an uninstall that finds
# Banners not running (it was turned off at sign-in, ended, or stopped after crashes). Banners itself does the same as
# it quits and at sign-out (apps/banners/src/lease.rs, native.rs); this mirrors that for the uninstall, which never
# runs the installed exe (install.ps1 says why). Windows PowerShell 5.1 and PowerShell 7; ASCII only.
#
# The journal is %LOCALAPPDATA%\Banners\leases.json: per notifier, the ShowBanner (a DWORD) and SoundFile (a string)
# from before Banners silenced it, where null means the value wasn't there.

# Restores every entry of $Journal under HKCU\$Settings, then deletes the journal. A value that no longer reads as
# Banners wrote it (ShowBanner 0, SoundFile empty) was changed since, by the user, and stays. Throws, leaving the journal for a
# retry, when a write fails. A journal that can't be read names nothing to restore, and a retry wouldn't change that,
# so it warns and stays.
function Restore-NativeNotifications(
    [string]$Journal = (Join-Path $env:LOCALAPPDATA 'Banners\leases.json'),
    [string]$Settings = 'Software\Microsoft\Windows\CurrentVersion\Notifications\Settings'
) {
    if (-not (Test-Path -LiteralPath $Journal -PathType Leaf)) { return }
    try {
        $leases = [IO.File]::ReadAllText($Journal) | ConvertFrom-Json -ErrorAction Stop
    } catch {
        Write-Warning "Couldn't read $Journal, so the notification settings of the apps Banners handled stay as they are; check them in Settings > System > Notifications. ($_)"
        return
    }
    foreach ($lease in @($leases.PSObject.Properties)) {
        # .NET rather than Set-ItemProperty: a notifier's name may hold characters the registry provider reads as
        # wildcards, and its backslashes are subkeys, as in Banners.
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("$Settings\$($lease.Name)")
        try {
            if ($key.GetValue('ShowBanner') -is [int] -and $key.GetValue('ShowBanner') -eq 0) {
                if ($null -eq $lease.Value.ShowBanner) { $key.DeleteValue('ShowBanner', $false) }
                else { $key.SetValue('ShowBanner', [int]$lease.Value.ShowBanner, 'DWord') }
            }
            if ($key.GetValue('SoundFile') -is [string] -and $key.GetValue('SoundFile') -eq '') {
                if ($null -eq $lease.Value.SoundFile) { $key.DeleteValue('SoundFile', $false) }
                else { $key.SetValue('SoundFile', [string]$lease.Value.SoundFile, 'String') }
            }
        } finally { $key.Dispose() }
        "Restored Windows' own banners and sounds for $($lease.Name)."
    }
    Remove-Item -LiteralPath $Journal -Force
}

Export-ModuleMember -Function Restore-NativeNotifications
