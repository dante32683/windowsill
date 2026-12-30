# Real-input smoke test for the markup editor (`glimpse edit`, the preview card with edit mode on) and a short
# recording. Run it before installing a new build:
#   pwsh -NoProfile -File scripts/smoke.ps1 [-Exe path\to\glimpse.exe]
#
# It opens the editor on a generated image and uses the real mouse and keyboard for about 10 seconds.
# Every input first checks that the editor's card is in front, and the run stops if it isn't. It never sends Esc.
# Run it while nobody is using the keyboard or mouse: Windows refuses to bring it forward during other input.
# Windows also drops the input an unelevated run sends to an elevated window (UIPI). So when an elevated window (an
# elevated terminal or agent app) is in front, the editor comes forward only once there has been no user input for
# the foreground lock timeout (200 s by default), and the run checks that no modifier key is left held.
# Saved results go to a temp folder. Your markup settings, cursor, and front window are put back.
# Clipboard text is put back too, but a clipboard image is replaced by the test image.
param([string]$Exe = "$PSScriptRoot\..\..\..\target\release\glimpse.exe")

Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing.Common, System.Drawing.Primitives @'
using System; using System.Drawing; using System.Runtime.InteropServices;
public static class W {
 [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L,T,R,B; }
 [DllImport("user32")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr c);
 [DllImport("user32")] public static extern void keybd_event(byte k,byte s,uint f,UIntPtr e);
 [DllImport("user32")] public static extern void mouse_event(uint f,int x,int y,uint d,UIntPtr e);
 [DllImport("user32")] public static extern bool SetCursorPos(int x,int y);
 [DllImport("user32")] public static extern bool GetCursorPos(out RECT p);
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c,string t);
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowExW(IntPtr parent,IntPtr after,string c,string t);
 [DllImport("user32")] public static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32")] public static extern bool GetWindowRect(IntPtr h,out RECT r);
 [DllImport("user32")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32")] public static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("kernel32")] public static extern uint GetCurrentThreadId();
 [DllImport("user32")] public static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);
 [DllImport("user32")] public static extern uint GetDpiForWindow(IntPtr h);
 [DllImport("user32")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
 [DllImport("user32",SetLastError=true)] public static extern bool PostMessageW(IntPtr h,uint m,UIntPtr w,IntPtr l);
 [DllImport("user32")] public static extern bool AttachThreadInput(uint a,uint b,bool on);
 [DllImport("user32")] public static extern bool GetWindowDisplayAffinity(IntPtr h,out uint a);
 [DllImport("user32")] public static extern short GetAsyncKeyState(int k);
 [StructLayout(LayoutKind.Sequential)] public struct LASTINPUTINFO { public uint cb; public uint time; }
 [DllImport("user32")] public static extern bool GetLastInputInfo(ref LASTINPUTINFO i);
 public static uint IdleMs(){ LASTINPUTINFO i = new LASTINPUTINFO(); i.cb = 8; GetLastInputInfo(ref i); return (uint)Environment.TickCount - i.time; }
 public static void Bring(IntPtr h){ keybd_event(0xE8,0,0,UIntPtr.Zero); keybd_event(0xE8,0,2,UIntPtr.Zero); uint p; uint t=GetWindowThreadProcessId(GetForegroundWindow(),out p); uint me=GetCurrentThreadId(); AttachThreadInput(me,t,true); SetForegroundWindow(h); AttachThreadInput(me,t,false); }
 public static int Diff(Bitmap a, Bitmap b, int margin) {
  int n = 0;
  for (int y = margin; y < a.Height - margin; y++)
   for (int x = margin; x < a.Width - margin; x++)
    if (a.GetPixel(x,y) != b.GetPixel(x,y)) n++;
  return n;
 }
 public static int Border(Bitmap a, Bitmap b, int margin) {
  int n = 0;
  for (int y = 0; y < a.Height; y++)
   for (int x = 0; x < a.Width; x++)
    if ((x < margin || y < margin || x >= a.Width - margin || y >= a.Height - margin) && a.GetPixel(x,y) != b.GetPixel(x,y)) n++;
  return n;
 }
}
'@
[W]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null

# The editor is the shared preview card: its input window's class, and its title "<file name> - Glimpse".
$cardClass = 'WindowsillCardInput'
if (-not (Test-Path $Exe)) { throw "No build at $Exe" }

$temp = Join-Path ([IO.Path]::GetTempPath()) "glimpse-smoke-$PID"
New-Item -ItemType Directory $temp | Out-Null
$input1 = "$temp\input.png"
$bitmap = New-Object Drawing.Bitmap 1600, 1000
$g = [Drawing.Graphics]::FromImage($bitmap)
$g.Clear([Drawing.Color]::FromArgb(236, 240, 244))
$g.Dispose(); $bitmap.Save($input1); $bitmap.Dispose()

$prefs = "$env:APPDATA\Glimpse\markup.json"
$prefsCopy = "$temp\markup.json"
$hadPrefs = Test-Path $prefs
if ($hadPrefs) { Copy-Item $prefs $prefsCopy }
$clip = Get-Clipboard -Raw
$front = [W]::GetForegroundWindow()
$cursor = New-Object W+RECT
[W]::GetCursorPos([ref]$cursor) | Out-Null

$script:failed = 0
$script:proc = $null
$script:ed = [IntPtr]::Zero
$script:x = 0; $script:y = 0; $script:w = 0; $script:h = 0

function Pass($name) { "PASS  $name" }
function Fail($name) { "FAIL  $name"; $script:failed++ }
function Guard {
    if ($script:proc.HasExited) { throw "Editor crashed or closed (exit code $($script:proc.ExitCode))" }
    if ([W]::GetForegroundWindow() -ne $script:ed) { throw 'Editor lost the foreground; stopped injecting input.' }
}
function Key($k) {
    Guard
    [W]::keybd_event($k, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 25
    [W]::keybd_event($k, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 120
}
# The whole chord goes out at once, releases included. A shortcut can close the card (Ctrl+S: a Save that lands
# closes it), and the foreground then falls back to the window behind it; when that one is elevated, Windows drops
# any release sent later and the key stays held system-wide, so the next steps (and the next run) type Ctrl+C,
# Ctrl+R, and Ctrl+V instead of C, R, and V.
function Ctrl($k) {
    Guard
    [W]::keybd_event(0x11, 0, 0, [UIntPtr]::Zero)
    [W]::keybd_event($k, 0, 0, [UIntPtr]::Zero)
    [W]::keybd_event($k, 0, 2, [UIntPtr]::Zero)
    [W]::keybd_event(0x11, 0, 2, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 145
}
# Shift, Ctrl, Alt, and both Windows keys, by their left and right codes, each with its name.
$modifiers = @{ 0xA0 = 'Left Shift'; 0xA1 = 'Right Shift'; 0xA2 = 'Left Ctrl'; 0xA3 = 'Right Ctrl'
    0xA4 = 'Left Alt'; 0xA5 = 'Right Alt'; 0x5B = 'Left Windows'; 0x5C = 'Right Windows' }
# The codes of the modifiers that read held now.
function Held-Modifiers { @($modifiers.Keys | Where-Object { [W]::GetAsyncKeyState($_) -lt 0 }) }
function Names($codes) { ($codes | ForEach-Object { $modifiers[$_] }) -join ', ' }
# A modifier left held (by an earlier run whose release Windows dropped) turns every key into a shortcut. Release it
# while the editor is in front, where the release lands, and stop if it still reads held (someone is holding it).
function Release-Modifiers {
    Guard
    $held = Held-Modifiers
    if (-not $held) { return }
    foreach ($code in $held) { [W]::keybd_event([byte]$code, 0, 2, [UIntPtr]::Zero) }
    Start-Sleep -Milliseconds 50
    $still = Held-Modifiers
    if ($still) { throw "$(Names $still) reads held; injected nothing." }
    "NOTE  released $(Names $held), left held before the run"
}
function Move-Pointer($fx, $fy) {
    [W]::SetCursorPos($script:x + [int]($script:w * $fx), $script:y + [int]($script:h * $fy)) | Out-Null
}
function Press-Pointer {
    Guard
    [W]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
    # Real input repaints between the press and the first movement.
    Start-Sleep -Milliseconds 90
}
function Release-Pointer {
    [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 120
}
function Click-At($fx, $fy) {
    Move-Pointer $fx $fy; Start-Sleep -Milliseconds 50; Press-Pointer; Release-Pointer
}
function Drag($x1, $y1, $x2, $y2) {
    Move-Pointer $x1 $y1; Start-Sleep -Milliseconds 50
    Press-Pointer
    try {
        foreach ($i in 1..10) { Move-Pointer ($x1 + ($x2 - $x1) * $i / 10) ($y1 + ($y2 - $y1) * $i / 10); Start-Sleep -Milliseconds 15 }
    } finally { Release-Pointer }
}
function Grab {
    $b = New-Object Drawing.Bitmap $script:w, $script:h
    $gfx = [Drawing.Graphics]::FromImage($b)
    $gfx.CopyFromScreen($script:x, $script:y, 0, 0, $b.Size)
    $gfx.Dispose()
    $b
}
function Changed($before, $name) {
    Start-Sleep -Milliseconds 80
    $after = Grab
    $n = [W]::Diff($before, $after, 12)
    $before.Dispose(); $after.Dispose()
    if ($n -gt 40) { Pass "$name changes the canvas ($n pixels)" } else { Fail "$name changed nothing ($n pixels)" }
}
# The card window that belongs to the editor under test (not another app's card).
function Find-Card {
    $card = [IntPtr]::Zero
    do {
        $card = [W]::FindWindowExW([IntPtr]::Zero, $card, $cardClass, [NullString]::Value)
        $owner = [uint32]0
        if ($card -ne [IntPtr]::Zero) { [W]::GetWindowThreadProcessId($card, [ref]$owner) | Out-Null }
    } while ($card -ne [IntPtr]::Zero -and $owner -ne $script:proc.Id)
    $card
}
function Open-Editor($saved) {
    Copy-Item $input1 $saved -Force
    $script:proc = Start-Process $Exe -ArgumentList @('edit', $saved) -PassThru
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt 4000) {
        $script:ed = Find-Card
        if ($script:ed -ne [IntPtr]::Zero -and [W]::GetForegroundWindow() -eq $script:ed) { break }
        if ($script:ed -ne [IntPtr]::Zero) { [W]::Bring($script:ed) }
        Start-Sleep -Milliseconds 5
    }
    if ([W]::GetForegroundWindow() -ne $script:ed) {
        $owner = [uint32]0
        [W]::GetWindowThreadProcessId([W]::GetForegroundWindow(), [ref]$owner) | Out-Null
        $name = (Get-Process -Id $owner -ErrorAction SilentlyContinue).Name
        throw ("Editor did not come to the front ($name is, and the last user input was $([W]::IdleMs()) ms ago); " +
            'injected nothing. If that window runs elevated, wait 200 s without input or run the smoke elevated.')
    }
    Start-Sleep -Milliseconds 350
    Release-Modifiers
    $r = New-Object W+RECT
    [W]::GetWindowRect($script:ed, [ref]$r) | Out-Null
    $script:x = $r.L; $script:y = $r.T; $script:w = $r.R - $r.L; $script:h = $r.B - $r.T
}
# A Save that lands ends edit mode and closes the card (`src/edit.rs`): wait for the file to change, then close the
# card as its Close does (WM_CLOSE, CardInput::Close), in case it's still open, and wait for the process to end.
function Wait-Saved($saved, $name) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $was = (Get-FileHash $input1).Hash
    while ($sw.ElapsedMilliseconds -lt 6000 -and (Get-FileHash $saved).Hash -eq $was) { Start-Sleep -Milliseconds 100 }
    if ((Get-FileHash $saved).Hash -ne $was) { Pass "$name writes the file" } else { Fail "$name wrote nothing" }
    # The save lands, then the card reloads the file; give it a moment before closing.
    Start-Sleep -Milliseconds 400
    $wmClose = 0x0010
    [W]::PostMessageW($script:ed, $wmClose, [UIntPtr]::Zero, [IntPtr]::Zero) | Out-Null
    if ($script:proc.WaitForExit(4000) -and $script:proc.ExitCode -eq 0) { Pass "$name, then Close, ends the editor cleanly" }
    else { Fail "$name, then Close, did not end the editor cleanly" }
}
# Save's center in the card's edit row, in DIPs from the card's right edge and top (markup::tool_row::layout_row
# with the card's metrics: 14 inset, Close 24, a 4 gap, Save's arrow 0.6 of 24, then Save 24; the row is 36 tall).
$saveFromRight = 68.4
$rowCenter = 18

try {
    # Every drawing tool, the lone press that once crashed the editor, text, the dropper, and undo.
    $saved = "$temp\marks.png"
    Open-Editor $saved
    Key 0x50
    $b = Grab; Click-At 0.8 0.5; Changed $b 'Pen press without moving'
    # Drags start inside the image: a mark must start on it. The editor fits the image to its window, so on a
    # 1920x1080 monitor the image's left edge sits at 15% of the window width; 0.22 clears it.
    $tools = @(
        @('Pen', 0x50, 0.22, 0.25, 0.30, 0.40),
        @('Highlighter', 0x48, 0.36, 0.25, 0.50, 0.30),
        @('Arrow', 0x41, 0.58, 0.25, 0.72, 0.40),
        @('Rectangle', 0x52, 0.22, 0.50, 0.30, 0.65),
        @('Oval', 0x4F, 0.36, 0.50, 0.50, 0.65),
        @('Black out', 0x42, 0.58, 0.50, 0.72, 0.65)
    )
    foreach ($t in $tools) {
        Key $t[1]
        $b = Grab; Drag $t[2] $t[3] $t[4] $t[5]; Changed $b $t[0]
    }
    Key 0x54
    Click-At 0.78 0.3
    $b = Grab; Key 0x41; Key 0x0D; Changed $b 'Text'
    Key 0x49; Click-At 0.65 0.58
    if ($script:proc.HasExited) { Fail 'Dropper' } else { Pass 'Dropper keeps the editor running' }
    $b = Grab; Key 0x09; Changed $b 'Tab focus ring'
    Key 0x09; Key 0x0D
    if ($script:proc.HasExited) { Fail 'Enter on a focused button saved instead of pressing it' } else { Pass 'Enter presses the focused button' }
    Click-At 0.8 0.3
    Key 0x56
    # Check while the button is still down: a mark that only repaints on release looks like it jumps.
    # The press itself repaints (selection handles), so the snapshot comes after it.
    # The press lands on the middle of the rectangle's top edge.
    Move-Pointer 0.26 0.50; Start-Sleep -Milliseconds 50; Press-Pointer
    try {
        Start-Sleep -Milliseconds 80; $b = Grab
        foreach ($i in 1..10) { Move-Pointer (0.26 + 0.035 * $i / 10) (0.50 + 0.03 * $i / 10); Start-Sleep -Milliseconds 15 }
        Changed $b 'Moving a mark with Select, before release,'
    } finally { Release-Pointer }
    $b = Grab; Key 0x2E; Changed $b 'Deleting a selected mark'
    $b = Grab; Ctrl 0x5A; Changed $b 'Undoing the delete'
    Key 0x50
    Start-Sleep -Milliseconds 150
    $b = Grab; Ctrl 0x5A; Changed $b 'Undo'
    Ctrl 0x59
    # Ctrl+S, not Enter: Enter would press the row button Tab focused above.
    Ctrl 0x53
    Wait-Saved $saved 'Save'
    $in = New-Object Drawing.Bitmap $input1
    $out = New-Object Drawing.Bitmap $saved
    if ($out.Width -eq $in.Width -and $out.Height -eq $in.Height) {
        $inside = [W]::Diff($in, $out, 0); $edge = [W]::Border($in, $out, 20)
        if ($inside -gt 1000) { Pass "Saved file has the marks ($inside pixels)" } else { Fail "Saved file is missing marks ($inside pixels)" }
        if ($edge -eq 0) { Pass 'Saved file is unchanged at the edges' } else { Fail "Saved file changed at the edges ($edge pixels)" }
    } else { Fail "Saved size is $($out.Width)x$($out.Height)" }
    $in.Dispose(); $out.Dispose()

    # Save straight from the toolbar with a crop still pending: it has to apply.
    $saved = "$temp\crop.png"
    Open-Editor $saved
    Key 0x43
    Drag 0.2 0.25 0.7 0.7
    Guard
    $s = [W]::GetDpiForWindow($script:ed) / 96.0
    [W]::SetCursorPos($script:x + $script:w - [int]($saveFromRight * $s), $script:y + [int]($rowCenter * $s)) | Out-Null
    Start-Sleep -Milliseconds 60
    Press-Pointer; Release-Pointer
    Wait-Saved $saved 'The row''s Save with a pending crop'
    $out = New-Object Drawing.Bitmap $saved
    if ($out.Width -lt 1600 -and $out.Height -lt 1000) { Pass "Pending crop applied ($($out.Width)x$($out.Height))" }
    else { Fail "Pending crop ignored ($($out.Width)x$($out.Height))" }
    $out.Dispose()
}
catch { Fail $_.Exception.Message }

# A short recording with the real pill: it has to appear outside the capture, Stop has to finish the file, and
# the file has to be an H.264 video at 60 fps with a sound track. The pill never takes focus, so there's no
# foreground guard. Send the button's mouse messages to this process's pill, rather than clicking whatever
# happens to cover its screen coordinates. This still exercises the pill's hit test and press/release handler.
try {
    $video = "$temp\clip.mp4"
    if ([W]::FindWindowW('GlimpsePill', [NullString]::Value) -ne [IntPtr]::Zero) { throw 'A recording pill is already open; stop that recording first.' }
    # The recorder's log line marks when frames start; a fixed wait pressed Stop before a cold recorder was ready
    # (about 1.9 s after the pick on a desktop PC, 2026-11-24) and got a one-frame file.
    $glimpseLog = Join-Path $env:LOCALAPPDATA 'Glimpse\glimpse.log'
    $logStart = if (Test-Path $glimpseLog) { (Get-Item $glimpseLog).Length } else { 0 }
    $rec = Start-Process $Exe -ArgumentList @('record-test', '200', '200', '400', '300', $video) -PassThru
    $pill = [IntPtr]::Zero
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($pill -eq [IntPtr]::Zero -and $sw.ElapsedMilliseconds -lt 5000) { Start-Sleep -Milliseconds 50; $pill = [W]::FindWindowW('GlimpsePill', [NullString]::Value) }
    if ($pill -eq [IntPtr]::Zero) { throw 'The recording pill never appeared.' }
    $owner = [uint32]0
    [W]::GetWindowThreadProcessId($pill, [ref]$owner) | Out-Null
    if ($owner -ne $rec.Id) { throw 'The recording pill belongs to another process; sent nothing.' }
    Pass 'Recording pill appears'
    $affinity = 0
    [W]::GetWindowDisplayAffinity($pill, [ref]$affinity) | Out-Null
    if ($affinity -eq 0x11) { Pass 'Pill is excluded from capture' } else { Fail "Pill display affinity is $affinity" }
    $readyBy = [Diagnostics.Stopwatch]::StartNew()
    $ready = $false
    while (-not $ready -and $readyBy.ElapsedMilliseconds -lt 10000) {
        Start-Sleep -Milliseconds 100
        if (Test-Path $glimpseLog) {
            $stream = [IO.File]::Open($glimpseLog, 'Open', 'Read', 'ReadWrite')
            try {
                [void]$stream.Seek([Math]::Min($logStart, $stream.Length), 'Begin')
                $ready = (New-Object IO.StreamReader($stream)).ReadToEnd() -match 'recorder ready \d+ ms after the pick'
            } finally { $stream.Dispose() }
        }
    }
    if ($ready) { Pass "Recorder ready $($readyBy.ElapsedMilliseconds) ms after the pill" } else { Fail 'The recorder never logged ready' }
    # A clip long enough to hold real frames once the recorder runs.
    Start-Sleep -Milliseconds 1500
    # pill.rs: Stop center = TIMER_LEFT + TIMER_W + TIMER_SLACK + BUTTON + GAP + BUTTON/2;
    # vertically HEIGHT/2. GetDpiForWindow uses the pill's DPI; Win32's default is 96 DPI.
    $defaultDpi = 96.0
    $stopCenterDip = 148
    $pillCenterDip = 22
    $dpi = [W]::GetDpiForWindow($pill)
    if ($dpi -eq 0) { throw 'The recording pill closed before Stop; sent nothing.' }
    $point = [IntPtr](([int]($pillCenterDip * $dpi / $defaultDpi) -shl 16) -bor [int]($stopCenterDip * $dpi / $defaultDpi))
    # Win32 WM_LBUTTONDOWN/UP and MK_LBUTTON, in client pixels, as the real Stop click delivers them.
    $buttonDown = 0x0201; $buttonUp = 0x0202; $leftButton = 1
    # DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: keep these client pixels unvirtualized even if
    # the host set process DPI awareness before our SetProcessDpiAwarenessContext call.
    $previousDpi = [W]::SetThreadDpiAwarenessContext([IntPtr](-4))
    if ($previousDpi -eq [IntPtr]::Zero) { throw "Couldn't set the Stop sender's DPI awareness." }
    try {
        foreach ($message in @(@($buttonDown, $leftButton), @($buttonUp, 0))) {
            if (-not [W]::PostMessageW($pill, $message[0], [UIntPtr]$message[1], $point)) {
                $reason = [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error()).Message
                throw "Couldn't send Stop to the recording pill: $reason. Run the smoke script at the same elevation as the test executable."
            }
        }
    } finally { [W]::SetThreadDpiAwarenessContext($previousDpi) | Out-Null }
    if ($rec.WaitForExit(8000) -and $rec.ExitCode -eq 0) { Pass 'Stop finishes the recording' } else { Fail 'Stop did not finish the recording' }
    if ((Test-Path $video) -and (Get-Item $video).Length -gt 10000) { Pass 'Recording file written' } else { Fail 'Recording file missing or tiny' }
    $probe = Get-Command ffprobe -ErrorAction SilentlyContinue
    if ($probe -and (Test-Path $video)) {
        # One line per stream; joined, so -match tests the whole text and fills $Matches (on an array it only filters).
        $info = (& ffprobe -v error -show_entries stream=codec_name,width,height,avg_frame_rate -of csv=p=0 $video) -join "`n"
        # AV1 first, then HEVC, then H.264, whichever the GPU encodes (design, recording).
        $codec = if ($info -match '(av1|hevc|h264),400,300,60/1') { $Matches[1] } else { $null }
        if ($codec -and $info -match 'aac') { Pass "Recording is 400x300 $codec at 60 fps with sound" } else { Fail "Unexpected streams: $info" }
    }
}
catch { Fail $_.Exception.Message }
finally {
    $held = Held-Modifiers
    if ($held) { Fail "$(Names $held) reads held after the run" }
    if ($rec -and -not $rec.HasExited) { Stop-Process -Id $rec.Id -Force }
    if ($script:proc -and -not $script:proc.HasExited) { Stop-Process -Id $script:proc.Id -Force }
    if ($hadPrefs) { Copy-Item $prefsCopy $prefs -Force } elseif (Test-Path $prefs) { Remove-Item $prefs }
    if ($clip) { Set-Clipboard -Value $clip }
    [W]::SetCursorPos($cursor.L, $cursor.T) | Out-Null
    [W]::SetForegroundWindow($front) | Out-Null
    Remove-Item $temp -Recurse -Force -ErrorAction SilentlyContinue
}

if ($script:failed) { "$($script:failed) check(s) failed"; exit 1 }
'All checks passed'
