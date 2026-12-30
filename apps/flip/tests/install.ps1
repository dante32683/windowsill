# Exercise the real installer with Appx cmdlets replaced by local mocks.
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path $PSScriptRoot
$scratch = Join-Path $repoRoot ('target\installer-test-' + [Guid]::NewGuid().ToString('N'))
$originalLocalAppData = $env:LOCALAPPDATA
function Assert-True($Condition, $Message) { if (-not $Condition) { throw $Message } }
function Get-AppxPackage { param($Name) $global:flipTestMockRegistered }
function Remove-AppxPackage {
    param([Parameter(ValueFromPipeline)]$Package)
    process { $global:flipTestMockRemoveCount++; $global:flipTestMockRegistered = $null }
}
function Add-AppxPackage {
    param($Register, $ExternalLocation)
    $global:flipTestMockAddCount++
    if ($global:flipTestMockFailRegister -and $ExternalLocation -ne $global:flipTestOldRoot) { throw 'injected registration failure' }
    $global:flipTestMockRegistered = [pscustomobject]@{ Name = 'DanteMartin.Flip'; ExternalLocation = $ExternalLocation }
}
function Copy-Item {
    [CmdletBinding()]
    param([string]$LiteralPath, [string]$Destination, [switch]$Recurse, [switch]$Force)
    if ($global:flipTestMockFailCopy -and [IO.Path]::GetFileName($LiteralPath) -eq 'flip_shell.dll') { throw 'injected staging failure' }
    Microsoft.PowerShell.Management\Copy-Item @PSBoundParameters
}
try {
    foreach ($scenario in 'stage-failure', 'registration-failure', 'success') {
        $case = Join-Path $scratch $scenario
        $env:LOCALAPPDATA = Join-Path $case 'local'
        $global:flipTestOldRoot = Join-Path $env:LOCALAPPDATA 'Programs\Flip'
        $binaries = Join-Path $case 'binaries'
        New-Item -ItemType Directory -Force -Path $binaries, (Join-Path $global:flipTestOldRoot 'pkg') | Out-Null
        foreach ($file in 'flip.exe', 'flipw.exe', 'flip_shell.dll') {
            Set-Content -LiteralPath (Join-Path $binaries $file) -Value 'new binary'
            Set-Content -LiteralPath (Join-Path $global:flipTestOldRoot $file) -Value 'old binary'
        }
        Microsoft.PowerShell.Management\Copy-Item -LiteralPath (Join-Path $repoRoot 'pkg\AppxManifest.xml') -Destination (Join-Path $global:flipTestOldRoot 'pkg')
        $global:flipTestMockRegistered = [pscustomobject]@{ Name = 'DanteMartin.Flip'; ExternalLocation = $global:flipTestOldRoot }
        $global:flipTestMockRemoveCount = 0
        $global:flipTestMockAddCount = 0
        $global:flipTestMockFailCopy = $scenario -eq 'stage-failure'
        $global:flipTestMockFailRegister = $scenario -eq 'registration-failure'
        $failure = $null
        try { & (Join-Path $repoRoot 'scripts\install.ps1') -NoBuild -BinaryDirectory $binaries | Out-Null }
        catch { $failure = $_ }
        if ($scenario -eq 'stage-failure') {
            Assert-True ($null -ne $failure) 'Expected staging failure.'
            Assert-True ($global:flipTestMockRemoveCount -eq 0 -and $global:flipTestMockAddCount -eq 0) 'Staging failure changed registration.'
            Assert-True (@(Get-ChildItem -LiteralPath (Join-Path $global:flipTestOldRoot 'versions') -Directory).Count -eq 0) 'Partial stage directory remains.'
        } elseif ($scenario -eq 'registration-failure') {
            Assert-True ($failure -like '*previous registration restored*') "Rollback failed: $failure"
            Assert-True ($global:flipTestMockRegistered.ExternalLocation -eq $global:flipTestOldRoot) 'Wrong restored registration.'
            Assert-True ($global:flipTestMockAddCount -eq 2) 'Expected failed registration and rollback.'
        } else {
            Assert-True ($null -eq $failure) "Install failed: $failure"
            $current = Get-Content -LiteralPath (Join-Path $global:flipTestOldRoot 'current.json') -Raw | ConvertFrom-Json
            Assert-True ($global:flipTestMockRegistered.ExternalLocation -eq $current.external) 'Registration disagrees with current.json.'
            Assert-True ((Get-Content -LiteralPath (Join-Path $current.external 'flip_shell.dll')).Trim() -eq 'new binary') 'Staged binary differs.'
            $global:flipTestOldRoot = $current.external
            $global:flipTestMockFailRegister = $true
            $failure = $null
            try { & (Join-Path $repoRoot 'scripts\install.ps1') -NoBuild -BinaryDirectory $binaries | Out-Null }
            catch { $failure = $_ }
            Assert-True ($failure -like '*previous registration restored*') "Versioned rollback failed: $failure"
            Assert-True ($global:flipTestMockRegistered.ExternalLocation -eq $global:flipTestOldRoot) 'Wrong versioned registration restored.'
            $pointer = Get-Content -LiteralPath (Join-Path $case 'local\Programs\Flip\current.json') -Raw | ConvertFrom-Json
            Assert-True ($pointer.external -eq $global:flipTestMockRegistered.ExternalLocation) 'Rollback changed current.json.'
        }
        Assert-True ((Get-Content -LiteralPath (Join-Path $case 'local\Programs\Flip\flip_shell.dll')).Trim() -eq 'old binary') 'Old files changed.'
        Write-Output "$scenario passed"
    }
} finally {
    $env:LOCALAPPDATA = $originalLocalAppData
    # Disposable fixtures stay under ignored target/; no real app state was used.
    Write-Output "Fixtures: $scratch"
}
