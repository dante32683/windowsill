# Exercise only the installer's registration transaction with local mocks. Never run the installer.
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path $PSScriptRoot
$source = Get-Content (Join-Path $repoRoot 'scripts/install.ps1') -Raw
$tokens = $null; $parseErrors = $null
[void][Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors) { throw $parseErrors }
$helperStart = $source.IndexOf('function Remove-FlipStage')
$helperEnd = $source.IndexOf("try {`n    New-Item", $helperStart)
if ($helperEnd -lt 0) { $helperEnd = $source.IndexOf("try {`r`n    New-Item", $helperStart) }
. ([scriptblock]::Create($source.Substring($helperStart, $helperEnd - $helperStart)))
$transactionStart = $source.IndexOf("try {`n    if (`$existing)")
if ($transactionStart -lt 0) { $transactionStart = $source.IndexOf("try {`r`n    if (`$existing)") }
$transactionEnd = $source.IndexOf('# Retain the new registration', $transactionStart)
$transaction = [scriptblock]::Create($source.Substring($transactionStart, $transactionEnd - $transactionStart))
function Get-AppxPackage { param($Name) $script:registered }
function Remove-AppxPackage {
    param([Parameter(ValueFromPipeline)]$Package)
    process { $script:registered = $null }
}
function Add-AppxPackage {
    param($Register, $ExternalLocation)
    if ($ExternalLocation -eq $oldRoot) {
        if ($scenario -eq 'rollback-failure') { throw 'rollback blocked' }
    } else {
        if ($scenario -eq 'partial-first-failure') {
            $script:registered = [pscustomobject]@{ ExternalLocation = $ExternalLocation }
        }
        if ($scenario -ne 'success') { throw 'new registration blocked' }
    }
    $script:registered = [pscustomobject]@{ ExternalLocation = $ExternalLocation }
}
function Assert($Condition, $Message) { if (-not $Condition) { throw $Message } }
$scratch = Join-Path $repoRoot ('target/rollback-test-' + [Guid]::NewGuid().ToString('N'))
foreach ($scenario in 'upgrade-failure', 'first-failure', 'partial-first-failure', 'rollback-failure', 'success') {
    $installRoot = Join-Path $scratch $scenario
    $oldRoot = Join-Path $installRoot 'old'
    New-Item -ItemType Directory -Force $oldRoot | Out-Null
    $currentFile = Join-Path $installRoot 'current.json'
    'old pointer' | Set-Content $currentFile
    $previous = if ($scenario -in 'upgrade-failure', 'rollback-failure') {
        [pscustomobject]@{ external = $oldRoot; manifest = (Join-Path $oldRoot 'manifest') }
    } else { $null }
    $script:registered = if ($previous) { [pscustomobject]@{ ExternalLocation = $oldRoot } } else { $null }
    $name = 'Mock.Flip'
    foreach ($attempt in 1..5) {
        $existing = $script:registered
        $versionRoot = Join-Path $installRoot ('versions/' + [Guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Force $versionRoot | Out-Null
        $manifest = Join-Path $versionRoot 'manifest'
        'mock stage' | Set-Content $manifest
        $failure = $null
        try { & $transaction } catch { $failure = $_ }
        if ($scenario -eq 'success') {
            Assert ($null -eq $failure) "Unexpected success failure: $failure"
            Assert (Test-Path $versionRoot) 'Success removed its stage'
            break
        }
        Assert ($null -ne $failure) 'Expected registration failure'
        if ($scenario -eq 'rollback-failure') {
            Assert (Test-Path $versionRoot) 'Ambiguous rollback removed its stage'
        } else {
            Assert (-not (Test-Path $versionRoot)) 'Unregistered stage remains'
        }
        if ($previous -and $scenario -ne 'rollback-failure') {
            Assert ($script:registered.ExternalLocation -eq $oldRoot) 'Previous registration missing'
            Assert ((Get-Content $currentFile).Trim() -eq 'old pointer') 'Previous pointer changed'
        } elseif (-not $previous) { Assert ($null -eq $script:registered) 'First failure left registration' }
    }
    "$scenario passed"
}
"Disposable fixtures: $scratch"
