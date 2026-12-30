# Screenshots of real cards for review (docs/screenshots). With Banners running, sends test toasts
# (native popups suppressed), finds the cards by UI Automation, and saves only card, sheet, and chip
# window rectangles. Moves the cursor for the requested interactions, and puts it back.
# Run with Windows PowerShell 5.1:
#   C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe -ExecutionPolicy Bypass -File scripts\shots.ps1 -Name dark-single
#   ... -Group 7 -Name group-collapsed [-Expand -Name2 group-expanded]   ... -Hover -Name hover
#   ... -Group 4 -Zone -Name stack-hover   (pointer on a group card's expand zone: the sheets spring down)
#   ... -CloseHover -Name chip-hover       (pointer on the card, then on the close chip: brighter fill)
#   ... -Hover -Name chip-hover-card       (pointer on the card body: the close chip shows at the top-right corner)
# Sheets and the overhanging close chip are captured separately, without surrounding desktop pixels.
# UI Automation finds card windows and the named Dismiss notification button. This check exercises mouse hit targets.
param([string]$Name = 'card', [int]$Group = 1, [switch]$Expand, [string]$Name2 = 'expanded', [switch]$Hover, [switch]$Zone,
      [switch]$CloseHover, [switch]$Source, [string]$Picture)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$outDir = Join-Path $root 'docs\screenshots'
New-Item -ItemType Directory -Force $outDir | Out-Null

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing 'using System.Runtime.InteropServices; public static class ShotWin { [DllImport("user32.dll")] public static extern bool SetProcessDPIAware(); [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y); [DllImport("user32.dll")] static extern void mouse_event(uint f, int dx, int dy, uint d, System.IntPtr e); public static void MoveTo(int x, int y) { int w = System.Windows.Forms.Screen.PrimaryScreen.Bounds.Width, h = System.Windows.Forms.Screen.PrimaryScreen.Bounds.Height; mouse_event(0x8001, x * 65535 / (w - 1), y * 65535 / (h - 1), 0, System.IntPtr.Zero); } public static void Button(uint f) { mouse_event(f, 0, 0, 0, System.IntPtr.Zero); } }'
[ShotWin]::SetProcessDPIAware() | Out-Null

$AE = [System.Windows.Automation.AutomationElement]
$cardTitle = if ($Source) { 'Notify Banners card' } else { 'Banners card' }
$chipTitle = 'Dismiss notification'
$sheetTitle = if ($Source) { 'Notify Banners sheet' } else { 'Banners sheet' }
$byTitle = [System.Windows.Automation.PropertyCondition]::new($AE::NameProperty, $cardTitle)
function Visible-Windows($condition) { @($AE::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $condition) | Where-Object {
    $b = $_.Current.BoundingRectangle
    $screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $b.Width -gt 0 -and $b.Height -gt 0 -and $b.Right -gt $screen.Left -and $b.Left -lt $screen.Right -and
        $b.Bottom -gt $screen.Top -and $b.Top -lt $screen.Bottom
}) }
function Get-Cards { @(Visible-Windows $byTitle) }
# The close chip is its own top-level window (shown only while its card is hovered), not part of the card.
$byChip = [System.Windows.Automation.PropertyCondition]::new($AE::NameProperty, $chipTitle)
$bySheet = [System.Windows.Automation.PropertyCondition]::new($AE::NameProperty, $sheetTitle)
function Get-Chips { @(Visible-Windows $byChip) }
function Wait-Chip { $w = [Diagnostics.Stopwatch]::StartNew(); do { $c = @(Get-Chips | Where-Object { -not $_.Current.IsOffscreen }); if ($c.Count) { return $c[0] }; Start-Sleep -Milliseconds 50 } while ($w.ElapsedMilliseconds -lt 3000); throw 'The Banners dismiss window did not appear; UI Automation must expose its top-level window name.' }
function Save-Window($card, $file) {
    $b = $card.Current.BoundingRectangle
    $bmp = New-Object System.Drawing.Bitmap ([int]$b.Width), ([int]$b.Height)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen([int]$b.X, [int]$b.Y, 0, 0, $bmp.Size)
    $path = Join-Path $outDir "$file.png"
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
    "saved $path ($b)"
}
function Save-Card($card, $file) {
    Save-Window $card $file
    $i = 0
    foreach ($sheet in @(Visible-Windows $bySheet)) { Save-Window $sheet "$file-sheet-$i"; $i++ }
    $i = 0
    foreach ($chip in @(Get-Chips)) { Save-Window $chip "$file-chip-$i"; $i++ }
}

$originalCursor = [System.Windows.Forms.Cursor]::Position
try {
if (@(Get-Cards).Count) { throw 'A card is already showing; dismiss it first.' }
[ShotWin]::MoveTo(200, 300)
Start-Sleep -Milliseconds 250
$lines = @(
    @('Maya', 'are you coming to the lab tonight?'), @('Jordan', 'sent a reel'), @('Maya', 'bring the multimeter pls'),
    @('Sam', 'liked your story'), @('Jordan', 'lol that last one'), @('Priya', 'started following you'),
    @('Maya', 'ok see you at 7'))
for ($i = 0; $i -lt $Group; $i++) {
    $l = $lines[$i % $lines.Count]
    if ($Group -eq 1) { $l = @('Lab group', 'Meeting moved to 4 pm in Room 312. Bring your parts list and the updated wiring diagram.') }
    & (Join-Path $PSScriptRoot 'toast.ps1') -Title $l[0] -Body $l[1] -SuppressPopup -Picture $Picture
    Start-Sleep -Milliseconds 150
}
$watch = [Diagnostics.Stopwatch]::StartNew()
do { Start-Sleep -Milliseconds 100; $cards = @(Get-Cards) } while ($cards.Count -lt 1 -and $watch.ElapsedMilliseconds -lt 5000)
if (-not $cards.Count) { throw 'No card appeared.' }
Start-Sleep -Milliseconds 400 # entry animation and logo load
$card = $cards[0]

if ($Zone) {
    # Injected moves (SetCursorPos alone doesn't produce the pointer input XAML reads): in from the left, then onto the
    # bottom edge of the card, where the expand zone is.
    $saved = [System.Windows.Forms.Cursor]::Position
    $b = $card.Current.BoundingRectangle
    [ShotWin]::MoveTo([int]($b.X - 40), [int]($b.Y + $b.Height - 6))
    Start-Sleep -Milliseconds 100
    [ShotWin]::MoveTo([int]($b.X + $b.Width * 0.45), [int]($b.Y + $b.Height - 6))
    Start-Sleep -Milliseconds 600
    Save-Card $card $Name
    [ShotWin]::MoveTo($saved.X, $saved.Y)
} elseif ($CloseHover) {
    $saved = [System.Windows.Forms.Cursor]::Position
    $b = $card.Current.BoundingRectangle
    [ShotWin]::MoveTo([int]($b.X + $b.Width * 0.45), [int]($b.Y + $b.Height * 0.6))
    $chip = Wait-Chip
    Start-Sleep -Milliseconds 300
    $xb = $chip.Current.BoundingRectangle
    "chip $xb (card top-right $($b.X + $b.Width),$($b.Y))"
    [ShotWin]::MoveTo([int]($xb.X + $xb.Width / 2), [int]($xb.Y + $xb.Height / 2))
    Start-Sleep -Milliseconds 1200
    Save-Card $card $Name
    [ShotWin]::MoveTo($saved.X, $saved.Y)
} elseif ($Hover) {
    $saved = [System.Windows.Forms.Cursor]::Position
    $b = $card.Current.BoundingRectangle
    [ShotWin]::MoveTo([int]($b.X - 40), [int]($b.Y + $b.Height * 0.6))
    Start-Sleep -Milliseconds 100
    [ShotWin]::MoveTo([int]($b.X + $b.Width * 0.45), [int]($b.Y + $b.Height * 0.6))
    Start-Sleep -Milliseconds 600
    Save-Card $card $Name
    [ShotWin]::MoveTo($saved.X, $saved.Y)
} else {
    Save-Card $card $Name
}

if ($Expand) {
    $b = $card.Current.BoundingRectangle
    # The source expand target is a 12-DIP zone along the card's bottom edge.
    [ShotWin]::MoveTo([int]($b.X + $b.Width / 2), [int]($b.Y + $b.Height - 6))
    [ShotWin]::Button(0x2); [ShotWin]::Button(0x4)
    Start-Sleep -Milliseconds 500
    $i = 0
    foreach ($shown in @(Get-Cards)) { Save-Card $shown "$Name2-$i"; $i++ }
}

# Dismiss what's left. The chip is a separate native window that exists only while its card is hovered, so point at
# each card, wait for the named window, and click its center with injected mouse input.
$saved = [System.Windows.Forms.Cursor]::Position
foreach ($c in Get-Cards) {
    $b = $c.Current.BoundingRectangle
    [ShotWin]::MoveTo([int]($b.X + $b.Width * 0.45), [int]($b.Y + $b.Height * 0.6))
    $chip = Wait-Chip
    $r = $chip.Current.BoundingRectangle
    [ShotWin]::MoveTo([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2))
    [ShotWin]::Button(0x2); [ShotWin]::Button(0x4)
    Start-Sleep -Milliseconds 300
}
[ShotWin]::MoveTo($saved.X, $saved.Y)
} finally {
    [ShotWin]::MoveTo($originalCursor.X, $originalCursor.Y)
}


