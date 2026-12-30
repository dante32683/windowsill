param([string]$Exe = "$PSScriptRoot\..\..\..\target\release\flip.exe", [string]$Output = "$PSScriptRoot\..\..\..\target\flip-benchmarks\timings.json")
$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path -LiteralPath $Exe).Path
$scratch = Join-Path ([IO.Path]::GetTempPath()) ('flip-benchmark-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $scratch | Out-Null
$env:FLIP_UNDO_ROOT = Join-Path $scratch 'undo-store'
function Invoke-TimedFlip([string[]]$Arguments) {
    $start = [Diagnostics.ProcessStartInfo]::new($Exe)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $process = [Diagnostics.Process]::Start($start)
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    $process.WaitForExit()
    $watch.Stop()
    $stdout = $stdoutTask.GetAwaiter().GetResult()
    $stderr = $stderrTask.GetAwaiter().GetResult()
    if ($process.ExitCode -ne 0) { throw "Flip failed: $stdout $stderr" }
    [pscustomobject]@{ ms = $watch.Elapsed.TotalMilliseconds; stdout = $stdout; stderr = $stderr }
    $process.Dispose()
}
$screenshot = Get-ChildItem -LiteralPath "$env:USERPROFILE\Pictures\Screenshots" -File -Filter '*.png' | Select-Object -First 1
$graphic = Get-ChildItem -LiteralPath "$env:USERPROFILE\Pictures\Screenshots" -File -Filter '*.png' | Where-Object { $_.Length -gt 20000 -and $_.Length -lt 100000 -and $_.FullName -ne $screenshot.FullName } | Select-Object -First 1
$wallpaper = Get-ChildItem -LiteralPath "$env:USERPROFILE\Pictures\Wallpapers" -File -Filter '*.jpg' | Sort-Object Length -Descending | Select-Object -First 1
if (!$screenshot -or !$wallpaper) { throw 'Need a screenshot PNG and wallpaper JPEG for realistic measurements.' }
$menuCopy = Join-Path $scratch 'menu.png'
Copy-Item -LiteralPath $screenshot.FullName -Destination $menuCopy
$first = Invoke-TimedFlip @('--json','targets',$menuCopy)
$targets = @($first.stdout | ConvertFrom-Json | Select-Object -ExpandProperty targets)
$starts = @(1..30 | ForEach-Object { (Invoke-TimedFlip @('--json','targets',$menuCopy)).ms }) | Sort-Object
$conversions = @()
$samples = @(@{file=$screenshot; target='webp'},@{file=$wallpaper; target='jpg'},@{file=$wallpaper; target='webp'})
if ($graphic) { $samples += @{file=$graphic; target='webp'} }
foreach ($sample in $samples) {
    foreach ($small in @($false,$true)) {
        $source = Join-Path $scratch (([guid]::NewGuid().ToString()) + $sample.file.Extension)
        Copy-Item -LiteralPath $sample.file.FullName -Destination $source
        $before = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
        $arguments = @('--json','convert',$source,'--to',$sample.target)
        if ($small) { $arguments += '--smaller' }
        $run = Invoke-TimedFlip $arguments
        $result = $run.stdout | ConvertFrom-Json
        $converted = $result.results[0].conversion.result.output
        $bytes = (Get-Item -LiteralPath $converted).Length
        $lossless = $null
        if ($sample.target -eq 'webp') {
            $header = [IO.File]::ReadAllBytes($converted)
            $lossless = [Text.Encoding]::ASCII.GetString($header,0,[Math]::Min(96,$header.Length)).Contains('VP8L')
        }
        $dimensions = & (Get-Command ffprobe).Source -v error -select_streams v:0 -show_entries stream=width,height,pix_fmt -of json $converted | ConvertFrom-Json
        $undo = Invoke-TimedFlip @('--json','undo',$converted)
        $restored = ($undo.stdout | ConvertFrom-Json).restored
        if ((Get-FileHash -LiteralPath $restored -Algorithm SHA256).Hash -ne $before) { throw 'Undo failed byte-for-byte verification.' }
        $conversions += [pscustomobject]@{ input=$sample.file.Name; input_bytes=$sample.file.Length; target=$sample.target; smaller=$small; ms=$run.ms; output_bytes=$bytes; webp_lossless=$lossless; stream=$dimensions.streams[0]; undo_verified=$true }
    }
}
$report = [pscustomobject]@{
    machine=$env:COMPUTERNAME; date=(Get-Date -Format o); executable=$Exe
    executable_sha256=(Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash
    startup_note='Wall time from fresh process start through exit, including JSON output. First invocation is recorded separately; OS caches were not flushed.'
    first_targets_ms=$first.ms; targets=$targets; samples=30; p50_targets_ms=$starts[15]; p95_targets_ms=$starts[28]; min_targets_ms=$starts[0]; max_targets_ms=$starts[-1]
    conversions=$conversions; scratch=$scratch
}
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Output) | Out-Null
$report | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $Output
$report | ConvertTo-Json -Depth 8
Remove-Item Env:FLIP_UNDO_ROOT
