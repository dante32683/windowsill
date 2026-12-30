<#
.SYNOPSIS
    File-size ratchet: fails when a source file over 1,000 lines grows, or a smaller one crosses 1,000 lines.

.DESCRIPTION
    Counts lines in every Git-tracked Rust (*.rs), PowerShell (*.ps1), and Python (*.py) file, which covers the
    apps, the crates, the tools, and the scripts. Files over 1,000 lines are listed in scripts/size-baseline.txt
    with their line counts. The check fails when a listed file grows past its baseline or an unlisted file crosses
    1,000 lines. Shrinking is always allowed.

    When it fails, split the file (a module per concern) instead of raising the baseline. When a listed file
    shrinks, or drops under 1,000 lines, run -Update and commit the baseline with that change.
    It only counts lines, so it is cheap to run anywhere; the gate (check.ps1) runs it
    before clippy.

.PARAMETER Update
    Rewrite scripts/size-baseline.txt from the current tree instead of checking. Use it only to create the
    baseline or to record a shrink.
#>
[CmdletBinding()]
param([switch]$Update)

$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')

$limit = 1000
$baselinePath = 'scripts/size-baseline.txt'

$current = [ordered]@{}
$files = @(& git ls-files -- '*.rs' '*.ps1' '*.py' | Sort-Object)
if ($LASTEXITCODE -ne 0) { throw 'git ls-files failed while measuring files.' }
foreach ($file in $files) {
    $lines = [IO.File]::ReadAllLines((Join-Path (Get-Location) $file)).Length
    if ($lines -gt $limit) { $current[$file] = $lines }
}

if ($Update) {
    $text = @(
        '# Size ratchet baseline. Regenerate with ./scripts/check-size.ps1 -Update.'
        '# Every tracked .rs, .ps1, and .py file over 1,000 lines, with its line count.'
    ) + @($current.GetEnumerator() | ForEach-Object { "$($_.Key) $($_.Value)" })
    [IO.File]::WriteAllText((Join-Path (Get-Location) $baselinePath), (($text -join "`n") + "`n"))
    Write-Host "Wrote $baselinePath."
    exit 0
}

$baseline = @{}
foreach ($line in [IO.File]::ReadAllLines((Join-Path (Get-Location) $baselinePath))) {
    if ($line -match '^(\S+) (\d+)$') { $baseline[$Matches[1]] = [int]$Matches[2] }
}

$grown = @()
$shrunk = 0
foreach ($entry in $current.GetEnumerator()) {
    $allowed = if ($baseline.ContainsKey($entry.Key)) { $baseline[$entry.Key] } else { $limit }
    if ($entry.Value -gt $allowed) { $grown += "  $($entry.Key): $allowed -> $($entry.Value)" }
    elseif ($entry.Value -lt $allowed) { $shrunk++ }
}
$shrunk += @($baseline.Keys | Where-Object { -not $current.Contains($_) }).Count

if ($grown.Count -gt 0) {
    Write-Host 'Size ratchet: these files grew past the baseline or crossed 1,000 lines (baseline -> now).' -ForegroundColor Red
    $grown | ForEach-Object { Write-Host $_ -ForegroundColor Red }
    Write-Host 'Split the file into modules. Never raise the baseline; -Update only records a shrink.' -ForegroundColor Red
    exit 1
}

if ($shrunk -gt 0) {
    Write-Host "Size ratchet passed; $shrunk entries shrank. Lock that in with ./scripts/check-size.ps1 -Update." -ForegroundColor Green
} else {
    Write-Host 'Size ratchet passed.' -ForegroundColor Green
}
exit 0
