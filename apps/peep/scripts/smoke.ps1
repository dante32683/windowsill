# Real-input smoke test for Peep in File Explorer. Run it before installing a new build:
#   pwsh -NoProfile -File scripts/smoke.ps1 [-Exe path\to\peep.exe] [-Video path\to\clip.mp4] [-SkipDesktops] [-Dwell ms]
#
# It makes a folder of sample files (an image, a PDF, a video, a .rs file, and one of each developer viewer: a
# binary, a program, an ELF object, an MSIX package, and Intel HEX), opens it in Explorer, and uses
# the real mouse and keyboard for about 40 seconds: Space on each type, the arrows, F, Ctrl+C, Esc, Space while
# renaming, in the address bar, and during type-ahead, and Space on a second virtual desktop. Every key first
# checks that the test's Explorer window or the preview is in front, and the run stops if not. Run it while
# nobody is using the keyboard or mouse. Your cursor and front window are put back; the clipboard is not.
# -Dwell keeps each preview up that long before the next key, the way a person looks at it, so a screen recording
# of the run shows every card settled (the default closes each card about 0.2 s after it opens).
param(
    [string]$Exe = "$PSScriptRoot\..\..\..\target\release\peep.exe",
    [string]$Video = '',
    [switch]$SkipDesktops,
    [int]$Dwell = 0
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing, System.Windows.Forms, System.IO.Compression.FileSystem, UIAutomationClient, UIAutomationTypes
Add-Type -ReferencedAssemblies System.Drawing.Common, System.Drawing.Primitives, System.Private.Windows.GdiPlus, System.Private.Windows.Core @'
using System; using System.Text; using System.Drawing; using System.Runtime.InteropServices;
[ComImport, Guid("a5cd92ff-29be-454c-8d04-d82879fb3f1b"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IVirtualDesktopManager {
 [PreserveSig] int IsWindowOnCurrentVirtualDesktop(IntPtr hwnd, out int on);
 [PreserveSig] int GetWindowDesktopId(IntPtr hwnd, out Guid id);
 [PreserveSig] int MoveWindowToDesktop(IntPtr hwnd, ref Guid id);
}
public static class W {
 [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L,T,R,B; }
 [DllImport("user32")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr c);
 [DllImport("user32")] public static extern void keybd_event(byte k,byte s,uint f,UIntPtr e);
 [DllImport("user32")] public static extern void mouse_event(uint f,int x,int y,uint d,UIntPtr e);
 [DllImport("user32")] public static extern bool SetCursorPos(int x,int y);
 [DllImport("user32")] public static extern bool GetCursorPos(out RECT p);
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c,string t);
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowExW(IntPtr p,IntPtr after,string c,string t);
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
 [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; public POINT(int x, int y) { X = x; Y = y; } }
 [DllImport("user32")] public static extern IntPtr WindowFromPoint(POINT p);
 [DllImport("user32")] public static extern IntPtr GetAncestor(IntPtr h, uint f);
 [DllImport("user32")] public static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32")] public static extern bool IsWindow(IntPtr h);
 [DllImport("user32")] public static extern bool GetWindowRect(IntPtr h,out RECT r);
 [DllImport("user32")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32")] public static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
 [DllImport("kernel32")] public static extern uint GetCurrentThreadId();
 [DllImport("user32")] public static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);
 [DllImport("user32")] public static extern bool AttachThreadInput(uint a,uint b,bool on);
 public static void Bring(IntPtr h){ keybd_event(0xE8,0,0,UIntPtr.Zero); keybd_event(0xE8,0,2,UIntPtr.Zero); uint p; uint t=GetWindowThreadProcessId(GetForegroundWindow(),out p); uint me=GetCurrentThreadId(); AttachThreadInput(me,t,true); SetForegroundWindow(h); AttachThreadInput(me,t,false); }
 public static string Class(IntPtr h) { var s = new StringBuilder(64); GetClassNameW(h, s, 64); return s.ToString(); }
 public static string Title(IntPtr h) { var s = new StringBuilder(260); GetWindowTextW(h, s, 260); return s.ToString(); }
 public static IntPtr FindTitled(string c, string suffix) { IntPtr h = IntPtr.Zero; while ((h = FindWindowExW(IntPtr.Zero, h, c, null)) != IntPtr.Zero) { if (Title(h).EndsWith(suffix)) return h; } return IntPtr.Zero; }
 static IVirtualDesktopManager vdm = (IVirtualDesktopManager)Activator.CreateInstance(Type.GetTypeFromCLSID(new Guid("aa509086-5ca9-4c25-8f95-589d3c07b48a")));
 public static bool OnCurrentDesktop(IntPtr h) { int on; return vdm.IsWindowOnCurrentVirtualDesktop(h, out on) == 0 && on != 0; }
}
'@
[W]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null

# --- Sample files ---
$dir = Join-Path ([IO.Path]::GetTempPath()) "peep-smoke"
Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $dir | Out-Null
$bitmap = New-Object Drawing.Bitmap 1200, 800
$g = [Drawing.Graphics]::FromImage($bitmap)
$g.Clear([Drawing.Color]::FromArgb(70, 130, 180))
$g.FillEllipse([Drawing.Brushes]::Gold, 400, 200, 400, 400)
$g.Dispose(); $bitmap.Save("$dir\1-image.png"); $bitmap.Dispose()

# A one-page PDF with a correct cross-reference table.
$objects = @(
    '<< /Type /Catalog /Pages 2 0 R >>',
    '<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>',
    "<< /Length 46 >>`nstream`nBT /F1 36 Tf 72 690 Td (Peep smoke test) Tj ET`nendstream",
    '<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>'
)
$pdf = "%PDF-1.4`n"; $offsets = @()
for ($i = 0; $i -lt $objects.Count; $i++) { $offsets += $pdf.Length; $pdf += "$($i + 1) 0 obj`n$($objects[$i])`nendobj`n" }
$xref = $pdf.Length
$pdf += "xref`n0 $($objects.Count + 1)`n0000000000 65535 f `n"
# Double quotes: in single quotes `n stays a literal backtick-n, which broke every entry and made Windows reject the file.
foreach ($o in $offsets) { $pdf += ("{0:D10} 00000 n `n" -f $o) }
$pdf += "trailer`n<< /Size $($objects.Count + 1) /Root 1 0 R >>`nstartxref`n$xref`n%%EOF`n"
[IO.File]::WriteAllText("$dir\2-doc.pdf", $pdf, [Text.Encoding]::ASCII)

if (-not $Video) { $Video = Get-ChildItem "$env:USERPROFILE\Downloads\*.mp4", "$env:USERPROFILE\Videos\*.mp4" -ErrorAction SilentlyContinue | Sort-Object Length | Select-Object -First 1 -ExpandProperty FullName }
if (-not $Video) { throw 'Pass -Video with a short .mp4 to test video.' }
Copy-Item $Video "$dir\3-clip.mp4"
Set-Content "$dir\4-code.rs" "fn main() {`n    // Peep smoke test`n    println!(`"hello`");`n}`n"

# One file for each developer viewer (hex, program details, object details, package details, Intel HEX). Their names
# sort after the files above, so the arrow-key checks below, which step between those four, are unaffected.
[IO.File]::WriteAllBytes("$dir\5-data.bin", [byte[]](0..255 + 0..255))
Copy-Item "$env:SystemRoot\System32\notepad.exe" "$dir\6-prog.exe"
# A 64-byte ELF64 header (little-endian x86-64, a relocatable object, no sections).
$elf = New-Object byte[] 64
[Array]::Copy([byte[]](0x7F, 0x45, 0x4C, 0x46, 2, 1, 1), $elf, 7)
$elf[16] = 1; $elf[18] = 0x3E; $elf[20] = 1; $elf[52] = 64; $elf[54] = 56; $elf[58] = 64
[IO.File]::WriteAllBytes("$dir\7-obj.elf", $elf)
# An MSIX package is a zip whose AppxManifest.xml names it.
$manifest = '<?xml version="1.0" encoding="utf-8"?><Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"><Identity Name="Peep.Smoke" Publisher="CN=Peep" Version="1.2.3.4" ProcessorArchitecture="x64"/><Properties><DisplayName>Peep smoke</DisplayName></Properties></Package>'
$zip = [IO.Compression.ZipFile]::Open("$dir\8-pkg.msix", 'Create')
$entry = $zip.CreateEntry('AppxManifest.xml')
$writer = New-Object IO.StreamWriter ($entry.Open())
$writer.Write($manifest); $writer.Dispose(); $zip.Dispose()
# Intel HEX: an extended-address record, one data record, and the end record.
[IO.File]::WriteAllText("$dir\9-fw.hex", ":020000040800F2`n:10010000214601360121470136007EFE09D2190140`n:00000001FF`n", [Text.Encoding]::ASCII)

# --- Helpers ---
$script:failed = 0
$script:explorer = [IntPtr]::Zero
$samples = '1-image.png', '2-doc.pdf', '3-clip.mp4', '4-code.rs', '5-data.bin', '6-prog.exe', '7-obj.elf', '8-pkg.msix', '9-fw.hex'
function Pass($name) { "PASS  $name" }
# A window's class and process, for saying what was in the way when a check fails.
function Who([IntPtr]$h) {
    if ($h -eq [IntPtr]::Zero) { return 'none' }
    $root = [W]::GetAncestor($h, 2)
    $id = [uint32]0; [W]::GetWindowThreadProcessId($root, [ref]$id) | Out-Null
    $name = (Get-Process -Id $id -ErrorAction SilentlyContinue).ProcessName
    "$([W]::Class($root)) ($name)"
}
function Fail($name) {
    "FAIL  $name"
    $script:failed++
    $at = New-Object W+RECT; [W]::GetCursorPos([ref]$at) | Out-Null
    $under = [W]::WindowFromPoint((New-Object W+POINT $at.L, $at.T))
    "      in front: $(Who ([W]::GetForegroundWindow())); under the cursor at $($at.L),$($at.T): $(Who $under)"
}
function Check($ok, $name) { if ($ok) { Pass $name } else { Fail $name } }
# The shared preview card's input window (`crates/preview-card`). Scout's and Stash's cards use the same class, so
# Peep's is the one whose title ends in ' - Peep' ("<name> - <app>").
$CardClass = 'WindowsillCardInput'
$CardTitleSuffix = ' - Peep'
function Card { [W]::FindTitled($CardClass, $CardTitleSuffix) }
function Guard {
    $front = [W]::GetForegroundWindow()
    if ($front -ne $script:explorer -and -not ([W]::Class($front) -eq $CardClass -and [W]::Title($front).EndsWith($CardTitleSuffix))) {
        throw "Something else came to the front ($([W]::Class($front)) '$([W]::Title($front))'); stopped sending input."
    }
}
# A sample file vanishing means a key did something other than intended; stop at the key that did it.
function SamplesIntact($what) {
    foreach ($f in $samples) {
        if (-not (Test-Path (Join-Path $dir $f))) { throw "$f disappeared after $what; stopped." }
    }
}
function Key([byte]$vk) { Guard; [W]::keybd_event($vk, 0, 0, [UIntPtr]::Zero); [W]::keybd_event($vk, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 120; SamplesIntact ('key 0x{0:X2}' -f $vk) }
function Chord([byte[]]$mods, [byte]$vk) {
    foreach ($m in $mods) { [W]::keybd_event($m, 0, 0, [UIntPtr]::Zero) }
    [W]::keybd_event($vk, 0, 0, [UIntPtr]::Zero); [W]::keybd_event($vk, 0, 2, [UIntPtr]::Zero)
    foreach ($m in $mods) { [W]::keybd_event($m, 0, 2, [UIntPtr]::Zero) }
    Start-Sleep -Milliseconds 300
    SamplesIntact ('chord {0} + 0x{1:X2}' -f (($mods | ForEach-Object { '0x{0:X2}' -f $_ }) -join '+'), $vk)
}
function WaitFor([scriptblock]$test, [int]$ms = 1500) {
    $until = (Get-Date).AddMilliseconds($ms)
    while ((Get-Date) -lt $until) { if (& $test) { return $true }; Start-Sleep -Milliseconds 30 }
    return [bool](& $test)
}
function Shown { $c = Card; $c -ne [IntPtr]::Zero -and [W]::IsWindowVisible($c) }
function WaitClosed { WaitFor { (Card) -eq [IntPtr]::Zero } 1500 }
function ShownFile { [W]::Title((Card)) -replace ' - Peep$', '' }

function ExplorerWindow {
    $shell = New-Object -ComObject Shell.Application
    foreach ($w in $shell.Windows()) {
        try { if ($w.Document.Folder.Self.Path -eq $dir -and [W]::OnCurrentDesktop([IntPtr]$w.HWND)) { return $w } } catch {}
    }
    return $null
}
function OpenExplorer {
    Start-Process explorer.exe $dir
    $ok = WaitFor { $null -ne (ExplorerWindow) } 6000
    if (-not $ok) { throw 'The test folder never opened in Explorer.' }
    Start-Sleep -Milliseconds 700
    $w = ExplorerWindow
    $script:explorer = [IntPtr]$w.HWND
    [W]::Bring($script:explorer)
    Start-Sleep -Milliseconds 300
    return $w
}
function ItemCenter($name) {
    $root = [Windows.Automation.AutomationElement]::FromHandle($script:explorer)
    $cond = New-Object Windows.Automation.AndCondition (
        (New-Object Windows.Automation.PropertyCondition ([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::ListItem)),
        (New-Object Windows.Automation.PropertyCondition ([Windows.Automation.AutomationElement]::NameProperty, $name)))
    $item = $root.FindFirst([Windows.Automation.TreeScope]::Descendants, $cond)
    if (-not $item) { return $null }
    $r = $item.Current.BoundingRectangle
    return @([int]($r.X + 20), [int]($r.Y + $r.Height / 2))
}
function ItemClear($name) {
    $c = ItemCenter $name
    if (-not $c) { return $false }
    $at = [W]::WindowFromPoint((New-Object W+POINT $c[0], $c[1]))
    return [W]::GetAncestor($at, 2) -eq $script:explorer
}
function ClickItem($name) {
    $root = [Windows.Automation.AutomationElement]::FromHandle($script:explorer)
    $cond = New-Object Windows.Automation.AndCondition (
        (New-Object Windows.Automation.PropertyCondition ([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::ListItem)),
        (New-Object Windows.Automation.PropertyCondition ([Windows.Automation.AutomationElement]::NameProperty, $name)))
    $item = $root.FindFirst([Windows.Automation.TreeScope]::Descendants, $cond)
    if (-not $item) {
        $names = @($root.FindAll([Windows.Automation.TreeScope]::Descendants, (New-Object Windows.Automation.PropertyCondition ([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::ListItem))) | ForEach-Object { $_.Current.Name }) -join ', '
        throw "Couldn't find $name in Explorer (window '$([W]::Title($script:explorer))'; list items: $names)."
    }
    $r = $item.Current.BoundingRectangle
    Guard
    # Never click a point that isn't clearly on the item inside the test window (the command bar with "New"
    # sits at the top): an empty or offscreen rectangle would otherwise click wherever it points.
    $win = New-Object W+RECT
    [W]::GetWindowRect($script:explorer, [ref]$win) | Out-Null
    $cx = [int]($r.X + 20); $cy = [int]($r.Y + $r.Height / 2)
    if ($item.Current.IsOffscreen -or $r.Width -lt 10 -or $r.Height -lt 10 -or $cx -lt $win.L + 5 -or $cx -gt $win.R - 5 -or $cy -lt $win.T + 150 -or $cy -gt $win.B - 5) {
        throw "Refusing to click $name at ($cx, $cy): it isn't clearly inside the list of the test window ($($win.L),$($win.T) to $($win.R),$($win.B))."
    }
    [W]::SetCursorPos($cx, $cy) | Out-Null
    [W]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 250
    SamplesIntact "click on $name"
}
function SelectedInExplorer($w) { @($w.Document.SelectedItems()) | ForEach-Object { $_.Name } }

# --- Run ---
$front = [W]::GetForegroundWindow()
$cursor = New-Object W+RECT; [W]::GetCursorPos([ref]$cursor) | Out-Null
$started = $null
if (-not (Test-Path $Exe)) { throw "No build at $Exe" }
# Another Peep resident (the installed uiAccess copy) would take every key, and this build would only hand off to it,
# so the smoke would test that copy instead: quit it first, and start it again at the end (a 2026-11-27 laptop
# smoke left Peep off, so the journeys after it found no card).
$exePath = (Resolve-Path $Exe).Path
$others = @(Get-Process peep, peep-uia -ErrorAction SilentlyContinue | Where-Object { $_.Path -ne $exePath })
if ($others) {
    # A resident at High integrity (the uiAccess install, started for an admin account) hides its path from a
    # normal shell, and that one is the installed copy.
    $otherExe = $others[0].Path ?? (Join-Path $env:ProgramFiles 'Peep\peep-uia.exe')
    "INFO  quitting the running Peep ($otherExe) so the smoke tests $exePath"
    # Its own front copy: a copy counts another as running only when the host window belongs to its own exe.
    & (Join-Path (Split-Path $otherExe) 'peep.exe') quit
    # By ID, since a normal shell can't wait on a High-integrity process or read whether it exited.
    $ids = @($others.Id); $deadline = (Get-Date).AddSeconds(10)
    while (@(Get-Process -Id $ids -ErrorAction SilentlyContinue).Count -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 200 }
    if (@(Get-Process -Id $ids -ErrorAction SilentlyContinue).Count) { throw 'the running Peep did not quit' }
}
if ([W]::FindWindowW('PeepHost', [NullString]::Value) -eq [IntPtr]::Zero) {
    $started = Start-Process $Exe -WindowStyle Hidden -PassThru
    Start-Sleep -Milliseconds 800
}
$log = "$env:LOCALAPPDATA\Peep\peep.log"
$logStart = if (Test-Path $log) { (Get-Content $log).Count } else { 0 }

try {
    $w = OpenExplorer
    foreach ($file in $samples) {
        ClickItem $file
        Key 0x20
        $ok = WaitFor { Shown }
        $inFront = WaitFor { [W]::GetForegroundWindow() -eq (Card) } 1000
        Check ($ok -and $inFront -and (ShownFile) -eq $file) "Space opens $file in front (shown: '$(ShownFile)', front: $([W]::Class([W]::GetForegroundWindow())))"
        if ($file -eq '1-image.png') { Check ([W]::OnCurrentDesktop((Card))) 'the preview is on the current desktop' }
        if ($file -eq '3-clip.mp4') { Start-Sleep -Milliseconds 800 }
        Start-Sleep -Milliseconds $Dwell
        Key 0x20
        Check (WaitClosed) "Space closes $file"
        Check ([W]::GetForegroundWindow() -eq [IntPtr]$w.HWND) "Explorer has the keyboard after closing $file"
    }

    ClickItem '1-image.png'
    Key 0x20; WaitFor { Shown } | Out-Null
    Start-Sleep -Milliseconds $Dwell
    Key 0x27
    Check (WaitFor { (ShownFile) -eq '2-doc.pdf' }) 'Right moves to the next file'
    Check ((SelectedInExplorer $w) -contains '2-doc.pdf') "Explorer's selection follows"
    Start-Sleep -Milliseconds $Dwell
    Key 0x28
    Check (WaitFor { (ShownFile) -eq '3-clip.mp4' }) 'Down moves on too'
    Start-Sleep -Milliseconds $Dwell
    Key 0x25
    Check (WaitFor { (ShownFile) -eq '2-doc.pdf' }) 'Left moves back'
    Check ([W]::GetForegroundWindow() -eq (Card)) 'the preview keeps the keyboard while stepping'

    # Compares the card's window with the monitor, not a corner pixel: what that pixel shows depends on the file
    # and on the frame it lands on, so the pixel check failed now and then on a card that went full screen fine.
    function CardRect { $c = New-Object W+RECT; [W]::GetWindowRect((Card), [ref]$c) | Out-Null; "$($c.L),$($c.T),$($c.R),$($c.B)" }
    # The card is still morphing from the last file's size when the title changes, so wait for two equal reads
    # (at most 20, 4 s) before taking the size F must come back to.
    $windowed = CardRect
    for ($i = 0; $i -lt 20; $i++) {
        Start-Sleep -Milliseconds 200
        $previous = $windowed; $windowed = CardRect
        if ($windowed -eq $previous) { break }
    }
    $m = [Windows.Forms.Screen]::FromHandle((Card)).Bounds
    $monitor = "$($m.Left),$($m.Top),$($m.Right),$($m.Bottom)"
    Key 0x46; Start-Sleep -Milliseconds (400 + $Dwell)
    Check ((CardRect) -eq $monitor) "F fills the screen (card $(CardRect), monitor $monitor)"
    Key 0x46; Start-Sleep -Milliseconds (400 + $Dwell)
    Check ((CardRect) -eq $windowed) "F again goes back (card $(CardRect), before $windowed)"

    # The clipboard can be held by another app for a moment, so retry.
    foreach ($try in 1..5) {
        try { [Windows.Forms.Clipboard]::SetText('peep-smoke'); break } catch { Start-Sleep -Milliseconds 200 }
    }
    Guard; Chord @(0x11) 0x43
    # Peep copies on its own thread, and clipboard watchers like Stash open the clipboard right after, so poll.
    $files = @()
    foreach ($i in 1..20) {
        try { $files = [Windows.Forms.Clipboard]::GetFileDropList() } catch { }
        if (@($files).Count) { break }
        Start-Sleep -Milliseconds 50
    }
    Check (@($files | ForEach-Object { Split-Path $_ -Leaf }) -contains '2-doc.pdf') 'Ctrl+C copies the file'

    Key 0x1B
    Check (WaitClosed) 'Esc closes'
    Check ([W]::GetForegroundWindow() -eq [IntPtr]$w.HWND) 'Explorer has the keyboard after Esc'

    ClickItem '1-image.png'
    Key 0x20; WaitFor { Shown } | Out-Null
    [W]::Bring($script:explorer); Start-Sleep -Milliseconds 300
    Check (Shown) 'the preview stays up when Explorer is clicked'
    # Click a file the card isn't covering (the card sits over the middle of the screen and takes clicks).
    $other = $null
    foreach ($n in '4-code.rs', '3-clip.mp4', '2-doc.pdf') {
        if ((ItemClear $n) -and $n -ne (ShownFile)) { $other = $n; break }
    }
    if ($other) {
        ClickItem $other
        Check (WaitFor { (ShownFile) -eq $other }) "clicking another file switches the preview ($other; shown: '$(ShownFile)', selected: $(SelectedInExplorer $w))"
    } else {
        Pass 'clicking another file switches the preview (skipped: the card covers every other file)'
    }
    Key 0x20
    Check (WaitClosed) 'Space in Explorer closes it'

    ClickItem '1-image.png'
    Key 0x71; Start-Sleep -Milliseconds 300   # F2: rename
    Key 0x20
    Check (-not (WaitFor { Shown } 500)) 'Space while renaming types a space'
    Key 0x1B; Start-Sleep -Milliseconds 300   # cancel the rename

    Guard; Chord @(0x11) 0x4C; Start-Sleep -Milliseconds 200   # Ctrl+L: address bar (Alt+D deleted the sample image here)
    Key 0x20
    Check (-not (WaitFor { Shown } 500)) 'Space in the address bar types a space'
    Key 0x1B; Key 0x1B

    ClickItem '1-image.png'
    Key 0x34; Key 0xBD   # "4-": type-ahead
    Key 0x20
    Check (-not (WaitFor { Shown } 500)) 'Space during type-ahead is part of the name'
    Start-Sleep -Milliseconds 1200

    if (-not $SkipDesktops) {
        $first = $script:explorer
        # Ctrl+D deletes the selected file in Explorer, and Win+Ctrl+D could reach it too (Alt+D recycled
        # the sample image), so put the keyboard in the address bar first, where Ctrl+D does nothing.
        Guard; Chord @(0x11) 0x4C; Start-Sleep -Milliseconds 200
        Guard; Chord @(0x5B, 0x11) 0x44   # Win+Ctrl+D: new desktop
        Start-Sleep -Milliseconds 800
        $w2 = OpenExplorer
        ClickItem '1-image.png'
        Key 0x20
        Check ((WaitFor { Shown }) -and [W]::OnCurrentDesktop((Card)) -and [W]::GetForegroundWindow() -eq (Card)) 'Space on a second desktop opens there, in front'
        Key 0x1B; WaitClosed | Out-Null
        [W]::PostMessageW($script:explorer, 0x10, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
        Start-Sleep -Milliseconds 500
        Chord @(0x5B, 0x11) 0x73   # Win+Ctrl+F4: close this desktop
        Start-Sleep -Milliseconds 800
        $script:explorer = $first
        [W]::Bring($first); Start-Sleep -Milliseconds 300
        ClickItem '2-doc.pdf'
        Key 0x20
        Check ((WaitFor { Shown }) -and [W]::OnCurrentDesktop((Card)) -and [W]::OnCurrentDesktop($first)) 'back on the first desktop it opens there and stays'
        Key 0x1B; WaitClosed | Out-Null
    }
}
catch { Fail $_.Exception.Message }
finally {
    if ($script:explorer -ne [IntPtr]::Zero -and [W]::IsWindow($script:explorer)) { [W]::PostMessageW($script:explorer, 0x10, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null }
    [W]::SetCursorPos($cursor.L, $cursor.T) | Out-Null
    Start-Sleep -Milliseconds 300
    [W]::Bring($front)
    if ($started) { & $Exe quit }
    if ($others) {
        # The front copy beside the installed resident starts it at normal rights, as the Start menu would.
        if ($started) { [void]$started.WaitForExit(10000) }
        Start-Process (Join-Path (Split-Path $otherExe) 'peep.exe')
        "INFO  started the installed Peep again ($otherExe)"
    }
}
if (Test-Path $log) { Get-Content $log | Select-Object -Skip $logStart | Where-Object { $_ -like 'open *' } | ForEach-Object { "      $_" } }
if ($script:failed) { "$($script:failed) failed"; exit 1 } else { 'All passed' }
