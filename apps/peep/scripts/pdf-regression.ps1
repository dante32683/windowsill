# Regression check for the crash a printed web page caused in the PDF renderer (d2d1.dll, single-threaded factory).
#   pwsh -NoProfile -File scripts/pdf-regression.ps1 [-Exe path\to\peep.exe] [-Rounds 4]
# It prints a complex local HTML page (inline images, CSS gradients and shadows, many fonts) to PDF with headless
# Edge, opens it and a Markdown file alternately through `peep open`, and fails if Peep's process changes or an
# Application error for peep.exe is logged. Needs no keyboard or mouse; a preview window flashes on screen.
param([string]$Exe = "$env:ProgramFiles\Peep\peep.exe", [int]$Rounds = 4)
$ErrorActionPreference = 'Stop'
$edge = @("${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe", "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $edge) { throw 'Microsoft Edge not found.' }
$dir = Join-Path ([IO.Path]::GetTempPath()) 'peep-pdf-regression'
Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $dir | Out-Null

# A page like a printed website: a big inline SVG chart, gradients, shadows, rounded boxes, tables, and many fonts.
# Raster images with transparency, which the PDF renderer draws through Direct2D bitmaps and effects.
Add-Type -AssemblyName System.Drawing
$rand = New-Object Random 7
$images = foreach ($n in 1..4) {
    $bmp = New-Object Drawing.Bitmap 240, 160, ([Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    for ($k = 0; $k -lt 60; $k++) {
        $c = [Drawing.Color]::FromArgb($rand.Next(40, 255), $rand.Next(256), $rand.Next(256), $rand.Next(256))
        $g.FillEllipse((New-Object Drawing.SolidBrush $c), $rand.Next(-20, 220), $rand.Next(-20, 140), $rand.Next(10, 90), $rand.Next(10, 90))
    }
    $ms = New-Object IO.MemoryStream
    $bmp.Save($ms, [Drawing.Imaging.ImageFormat]::Png)
    'data:image/png;base64,' + [Convert]::ToBase64String($ms.ToArray())
    $g.Dispose(); $bmp.Dispose()
}
$fonts = 'Segoe UI', 'Georgia', 'Consolas', 'Arial Black', 'Times New Roman', 'Verdana', 'Trebuchet MS', 'Courier New', 'Calibri', 'Cambria'
$blocks = foreach ($i in 1..40) {
    $f = $fonts[$i % $fonts.Count]
    "<section style=""font-family:'$f';margin:12px;padding:16px;border-radius:14px;box-shadow:0 4px 18px rgba(0,0,0,.35);background:linear-gradient(135deg,hsl($($i * 9),70%,92%),hsl($($i * 9 + 40),60%,80%));opacity:.$((5 + $i % 5))""><h2 style=""font-weight:$(100 * (1 + $i % 8))"">Section $i in $f</h2><p style=""font-style:italic"">The quick brown fox jumps over the lazy dog. $('lorem ipsum ' * 30)</p><svg width=""420"" height=""90""><defs><linearGradient id=""g$i""><stop offset=""0"" stop-color=""#e22""/><stop offset=""1"" stop-color=""#26e"" stop-opacity="".4""/></linearGradient></defs><rect width=""420"" height=""90"" rx=""12"" fill=""url(#g$i)""/><polyline fill=""none"" stroke=""#fff"" stroke-width=""3"" points=""$((1..14 | ForEach-Object { '{0},{1}' -f ($_ * 30), (20 + (($_ * $i * 7) % 60)) }) -join ' ')""/></svg><img src=""$($images[$i % 4])"" width=""240"" style=""opacity:.8;filter:blur(1px) drop-shadow(4px 4px 6px #000);mix-blend-mode:multiply;border-radius:20px;transform:rotate($($i % 7)deg)""><div style=""backdrop-filter:blur(6px);background:rgba(255,255,255,.4);height:20px;transform:skewX(-8deg)""></div><table border=""1"" cellpadding=""4"" style=""border-collapse:collapse;margin-top:8px""><tr><td>a</td><td>b</td><td>c</td></tr><tr><td>$i</td><td>$($i * 2)</td><td>$($i * 3)</td></tr></table></section>"
}
$html = Join-Path $dir 'page.html'
"<!doctype html><meta charset=utf-8><body style=""background:#eee"">$($blocks -join "`n")</body>" | Set-Content $html -Encoding UTF8
$pdf = Join-Path $dir 'complex.pdf'
# A throwaway profile, or Edge hands the job to the browser already running and prints nothing.
$profile = Join-Path $dir 'edge-profile'
$job = Start-Process $edge -ArgumentList '--headless', '--disable-gpu', '--no-first-run', '--no-pdf-header-footer', "--user-data-dir=`"$profile`"", "--print-to-pdf=`"$pdf`"", "file:///$($html -replace '\\','/')" -PassThru -WindowStyle Hidden
$deadline = (Get-Date).AddSeconds(30)
while (-not (Test-Path $pdf) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 300 }
Start-Sleep -Milliseconds 500
if (-not $job.HasExited) { Stop-Process -Id $job.Id -Force -ErrorAction SilentlyContinue }
if (-not (Test-Path $pdf) -or (Get-Item $pdf).Length -lt 20000) { throw 'Edge did not print the test PDF.' }
$md = Join-Path $dir 'notes.md'
"# Notes`n`nSome **text**, a list:`n`n- one`n- two`n`n| a | b |`n|---|---|`n| 1 | 2 |`n" | Set-Content $md -Encoding UTF8

# Peep must be running (started at sign-in); start it if not. An installed Peep's resident is peep-uia.exe.
$since = Get-Date
function Peep { Get-Process peep-uia, peep -ErrorAction SilentlyContinue | Select-Object -First 1 }
$started = $null
if (-not (Peep)) { $started = Start-Process $Exe -WindowStyle Hidden -PassThru; Start-Sleep -Milliseconds 800 }
$pid0 = (Peep).Id
$start0 = (Peep).StartTime
$fail = $null
foreach ($round in 1..$Rounds) {
    foreach ($file in $pdf, $md) {
        & $Exe open $file
        Start-Sleep -Milliseconds 1500
        # `peep open` is a short-lived process of its own, so ask about the running Peep by its id.
        $now = Get-Process -Id $pid0 -ErrorAction SilentlyContinue
        if (-not $now -or $now.StartTime -ne $start0) { $fail = "Peep (pid $pid0) crashed or was replaced after opening $(Split-Path $file -Leaf) (round $round)."; break }
    }
    if ($fail) { break }
}
$crash = Get-WinEvent -FilterHashtable @{ LogName = 'Application'; Id = 1000; StartTime = $since } -ErrorAction SilentlyContinue | Where-Object { $_.Message -match 'peep(-uia)?\.exe' }
if ($crash) { $fail = "An Application error for Peep was logged: $(($crash | Select-Object -First 1).Message -split "`n" | Select-Object -First 5)" }
if ($started -and -not $started.HasExited) { & $Exe quit }
if ($fail) { "FAIL  $fail"; exit 1 }
"PASS  opened the complex PDF ($([int]((Get-Item $pdf).Length / 1KB)) KB) and a Markdown file $($Rounds * 2) times, Peep never changed or crashed"
