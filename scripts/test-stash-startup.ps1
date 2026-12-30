# Tests setup's Stash registration against a disposable key, without installing or starting an app.
$ErrorActionPreference = 'Stop'
$module = Import-Module (Join-Path $PSScriptRoot 'uiaccess-install.psm1') -Force -PassThru
$key = 'HKCU:\Software\windowsill-stash-startup-test-' + [guid]::NewGuid()
$front = 'C:\Program Files\Stash\stash.exe'
try {
    & $module {
        param($key, $front)
        $want = '"' + $front + '"'
        $disabled = [byte[]](3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
        $approved = $key + '-approved'
        function Approved { if (Test-Path -LiteralPath $approved) { (Get-Item -LiteralPath $approved).GetValue('Stash') } }
        function Reset { Remove-Item -LiteralPath $key, $approved -ErrorAction SilentlyContinue }
        # A -NoStart first install registers Stash, switched off, so Settings can turn it on.
        Update-StashRunValue $front $key $true $false $true $approved
        if ((Get-Item -LiteralPath $key).GetValue('Stash') -cne $want) { throw 'NoStart must still write the Run value.' }
        if (-not (Approved) -or (Compare-Object (Approved) $disabled)) { throw 'NoStart must write the 12-byte disabled switch.' }
        # An upgrade where the user had no value and no old task stays off, and keeps the Run value.
        Reset
        New-Item -Path $key | Out-Null
        Update-StashRunValue $front $key $false $false $false $approved
        if ((Get-Item -LiteralPath $key).GetValue('Stash') -cne $want) { throw 'An opted-out upgrade must still write the Run value.' }
        if (Compare-Object (Approved) $disabled) { throw 'An opted-out upgrade must write the disabled switch.' }
        # An entry the user already set is never overwritten.
        $enabled = [byte[]](2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
        Set-ItemProperty -LiteralPath $approved -Name Stash -Value $enabled
        Remove-ItemProperty -LiteralPath $key -Name Stash
        Update-StashRunValue $front $key $false $false $false $approved
        if (Compare-Object (Approved) $enabled) { throw 'An existing StartupApproved entry must stay.' }
        # A plain first install writes no switch.
        Reset
        Update-StashRunValue $front $key $true $false $false $approved
        if ((Get-Item -LiteralPath $key).GetValue('Stash') -cne $want) { throw 'Setup must register the quoted front path.' }
        if (Approved) { throw 'A first install that starts Stash must not write a switch.' }
        New-ItemProperty -LiteralPath $key -Name OtherApp -Value 'keep me' | Out-Null
        Set-ItemProperty -LiteralPath $key -Name Stash -Value '"C:\Old Stash\stash.exe"'
        Update-StashRunValue $front $key $false $false $true $approved
        $values = Get-ItemProperty -LiteralPath $key
        if ($values.Stash -cne $want -or $values.OtherApp -cne 'keep me') { throw 'Upgrade must update only Stash.' }
        Remove-ItemProperty -LiteralPath $key -Name Stash
        Update-StashRunValue $front $key $false $true $true $approved
        if ((Get-Item -LiteralPath $key).GetValue('Stash') -cne $want) { throw 'Setup must migrate the old sign-in task.' }
        if (Approved) { throw 'Migrating the old task must leave Startup apps on.' }
    } $key $front
    'Stash setup startup checks passed.'
} finally {
    Remove-Item -LiteralPath $key, ($key + '-approved') -ErrorAction SilentlyContinue
}
