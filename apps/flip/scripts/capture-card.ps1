<#
Captures the corner card in each state into target/flip-screenshots/card-*.png.

Runs the built flipw on disposable files in a temp folder with an isolated undo store, finds the card's own
window, and copies only that window's rectangle from the screen (the tooltip shot adds the tooltip window).
Nothing is installed or registered, and Explorer is not involved. It moves the pointer onto the card to
show Undo and its tooltip, so don't touch the mouse while it runs. Needs ffmpeg for the test media.

  pwsh -NoProfile -File scripts/capture-card.ps1 [-Exe ..\..\target\debug\flipw.exe] [-OutDir ..\..\target\flip-screenshots]
#>
param(
    [string]$Exe = (Join-Path $PSScriptRoot '..\..\..\target\debug\flipw.exe'),
    [string]$OutDir = (Join-Path $PSScriptRoot '..\..\..\target\flip-screenshots')
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type @'
using System; using System.Collections.Generic; using System.Runtime.InteropServices; using System.Text;
public static class Win {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc p, IntPtr l);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] static extern void mouse_event(uint f, uint x, uint y, uint d, UIntPtr e);
  public static void Click() { mouse_event(2, 0, 0, 0, UIntPtr.Zero); mouse_event(4, 0, 0, 0, UIntPtr.Zero); }
  // The visible window of `cls` that belongs to process `pid`, or zero.
  public static IntPtr Find(uint pid, string cls) {
    IntPtr found = IntPtr.Zero;
    EnumWindows((h, l) => {
      uint p; GetWindowThreadProcessId(h, out p);
      var sb = new StringBuilder(64); GetClassName(h, sb, 64);
      if (p == pid && sb.ToString() == cls && IsWindowVisible(h)) { found = h; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }
  public static RECT Rect(IntPtr h) { RECT r; GetWindowRect(h, out r); return r; }
}
'@
[void][Win]::SetProcessDPIAware()

$work = Join-Path $env:TEMP 'flip-card-capture'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item $work, "$work\undo" -ItemType Directory | Out-Null
# The conversions keep their undo store and their encoding ownership records (FLIP_ENCODING_ROOT, read by every
# build, apps/flip/src/encoding_temp.rs) here, never in %LOCALAPPDATA%\Flip.
$env:FLIP_UNDO_ROOT = "$work\undo"
$env:FLIP_ENCODING_ROOT = "$work\encoding"
New-Item $OutDir -ItemType Directory -Force | Out-Null

function Make-Media($name, [string[]]$ffArgs) {
    & ffmpeg -v error -y @ffArgs "$work\$name"
    if ($LASTEXITCODE) { throw "ffmpeg failed for $name" }
}
Make-Media 'screen.png' @('-f', 'lavfi', '-i', 'testsrc2=size=1280x917', '-frames:v', '1')
Make-Media 'photo.jpg' @('-f', 'lavfi', '-i', 'testsrc=size=1423x2267', '-frames:v', '1')
foreach ($n in 'a', 'b', 'c') { Copy-Item "$work\screen.png" "$work\$n.png" }
Make-Media 'clip.mp4' @('-f', 'lavfi', '-i', 'testsrc2=size=1280x720:rate=30', '-t', '8', '-pix_fmt', 'yuv420p', '-c:v', 'libx264')
Set-Content "$work\bad.png" 'this is not a png'

$home_x = 20; $home_y = 20
function Park { [void][Win]::SetCursorPos($home_x, $home_y) }

function Wait-For($what, [scriptblock]$test, $seconds = 20) {
    $until = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $until) {
        $v = & $test
        if ($v) { return $v }
        Start-Sleep -Milliseconds 50
    }
    throw "Timed out waiting for $what"
}

# A window handle that exists, or nothing (a zero IntPtr is still truthy in PowerShell).
function Find-Window($processId, $class) {
    $h = [Win]::Find($processId, $class)
    if ($h -ne [IntPtr]::Zero) { $h }
}

function Start-Card([string[]]$cardArgs) {
    Park
    $p = Start-Process $Exe -ArgumentList $cardArgs -PassThru
    $hwnd = Wait-For 'the card window' { Find-Window $p.Id 'FlipCard' }
    # The entry spring settles well inside this.
    Start-Sleep -Milliseconds 900
    [pscustomobject]@{ Proc = $p; Hwnd = $hwnd }
}

function Save-Rect($rects, $name) {
    $l = ($rects | ForEach-Object L | Measure-Object -Minimum).Minimum
    $t = ($rects | ForEach-Object T | Measure-Object -Minimum).Minimum
    $r = ($rects | ForEach-Object R | Measure-Object -Maximum).Maximum
    $b = ($rects | ForEach-Object B | Measure-Object -Maximum).Maximum
    $bmp = New-Object System.Drawing.Bitmap ([int]($r - $l)), ([int]($b - $t))
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($l, $t, 0, 0, $bmp.Size)
    $g.Dispose()
    $bmp.Save((Join-Path $OutDir $name), [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    "{0}: {1}x{2}" -f $name, ($r - $l), ($b - $t)
}

function Shot($card, $name) { Save-Rect @([Win]::Rect($card.Hwnd)) $name }

# The card's Undo button center, in screen pixels (Glimpse's inset from the right edge, vertically centered).
function Undo-Point($card) {
    $r = [Win]::Rect($card.Hwnd)
    $scale = [Win]::GetDpiForWindow($card.Hwnd) / 96.0
    $half = [math]::Round(30 * $scale)
    [pscustomobject]@{ X = $r.R - [math]::Round(10 * $scale) - $half; Y = [int](($r.T + $r.B) / 2) }
}
function Hover-Undo($card) {
    $pt = Undo-Point $card
    [void][Win]::SetCursorPos($pt.X, $pt.Y)
    Start-Sleep -Milliseconds 700
}
function Click-Undo($card) {
    Hover-Undo $card
    [Win]::Click()
    Start-Sleep -Milliseconds 1200
}
function Stop-Card($card) { Park; Stop-Process -Id $card.Proc.Id -Force -ErrorAction SilentlyContinue }

# Single PNG to WebP, then Undo.
$card = Start-Card @('convert', '--to', 'webp', "$work\screen.png")
Shot $card 'card-done.png'
Hover-Undo $card
Shot $card 'card-done-hover.png'
$tip = Wait-For 'the tooltip' { Find-Window $card.Proc.Id 'FlipTip' }
Save-Rect @([Win]::Rect($card.Hwnd), [Win]::Rect($tip)) 'card-tooltip.png'
Click-Undo $card
Shot $card 'card-restored.png'
Stop-Card $card

# A smaller JPEG, and a larger result.
$card = Start-Card @('convert', '--to', 'same', '--smaller', "$work\photo.jpg")
Shot $card 'card-smaller.png'
Stop-Card $card
$card = Start-Card @('convert', '--to', 'png', "$work\photo.jpg")
Shot $card 'card-larger.png'
Stop-Card $card

# A batch of three, then Undo.
$card = Start-Card @('convert', '--to', 'webp', "$work\a.png", "$work\b.png", "$work\c.png")
Wait-For 'the batch result' { Test-Path "$work\c.webp" } | Out-Null
Start-Sleep -Milliseconds 700
Shot $card 'card-batch.png'
Click-Undo $card
Shot $card 'card-batch-restored.png'
Stop-Card $card

# A failure stays up until dismissed, and a partial batch keeps Undo for what worked.
$card = Start-Card @('convert', '--to', 'webp', "$work\bad.png")
Shot $card 'card-failure.png'
Stop-Card $card
$card = Start-Card @('convert', '--to', 'webp', "$work\screen.png", "$work\bad.png")
Wait-For 'the partial result' { Test-Path "$work\screen.webp" } | Out-Null
Start-Sleep -Milliseconds 700
Shot $card 'card-partial.png'
Click-Undo $card
Shot $card 'card-partial-restored.png'
Stop-Card $card

# Video: real progress, then the result once the output exists.
Park
$p = Start-Process $Exe -ArgumentList @('convert', '--to', 'webm', "$work\clip.mp4") -PassThru
$hwnd = Wait-For 'the progress card' { Find-Window $p.Id 'FlipCard' }
Start-Sleep -Milliseconds 1500
$card = [pscustomobject]@{ Proc = $p; Hwnd = $hwnd }
Shot $card 'card-progress.png'
Wait-For 'the converted video' { Test-Path "$work\clip.webm" } 120 | Out-Null
Start-Sleep -Milliseconds 1500
Shot $card 'card-media-done.png'
Stop-Card $card
