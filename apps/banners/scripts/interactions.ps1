# Live check of card interactions with the real mouse, with Banners running: swipe right
# (completes), a short swipe (springs back), middle-click, the right-click menu (screenshot, then Esc), and a
# hovered fanned card and collapse on pointer leave. Toasts' native popups are suppressed. The cursor is put back
# after each step. Screenshots go to docs\screenshots; results to logs\interactions.log. Exits 1 on failure.
# UI Automation finds the card and dismiss button. This check exercises real mouse hit targets.
# If UI Automation cannot see the window names "Banners card" and "Dismiss notification", the checks fail explicitly.
# Run with Windows PowerShell 5.1:
#   C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe -ExecutionPolicy Bypass -File scripts\interactions.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
New-Item -ItemType Directory -Force (Join-Path $root 'logs'), (Join-Path $root 'docs\screenshots') | Out-Null
$log = Join-Path $root 'logs\interactions.log'
Set-Content $log "$(Get-Date -Format s) interactions"
function Say($m) { $l = "$(Get-Date -Format 'HH:mm:ss.fff') $m"; $l; Add-Content $log $l }

Add-Type @'
using System.Runtime.InteropServices;
public static class Mouse {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, uint d, System.IntPtr e);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, System.IntPtr e);
    public static void Button(uint flag) { mouse_event(flag, 0, 0, 0, System.IntPtr.Zero); }
    // Injected input (SetCursorPos alone doesn't produce the pointer moves XAML reads).
    public static bool MoveTo(int x, int y) {
        int w = System.Windows.Forms.Screen.PrimaryScreen.Bounds.Width, h = System.Windows.Forms.Screen.PrimaryScreen.Bounds.Height;
        mouse_event(0x8001, x * 65535 / (w - 1), y * 65535 / (h - 1), 0, System.IntPtr.Zero);
        return true;
    }
    public static void Key(byte vk) { keybd_event(vk, 0, 0, System.IntPtr.Zero); keybd_event(vk, 0, 2, System.IntPtr.Zero); }
    public static void Esc() { Key(0x1B); }
}
'@ -ReferencedAssemblies System.Windows.Forms, System.Drawing
[Mouse]::SetProcessDPIAware() | Out-Null
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing
$LEFTDOWN, $LEFTUP, $RIGHTDOWN, $RIGHTUP, $MIDDOWN, $MIDUP = 0x2, 0x4, 0x8, 0x10, 0x20, 0x40

$AE = [System.Windows.Automation.AutomationElement]
$byTitle = [System.Windows.Automation.PropertyCondition]::new($AE::NameProperty, 'Banners card')
$byChip = [System.Windows.Automation.PropertyCondition]::new($AE::NameProperty, 'Dismiss notification')
function Get-Cards { @($AE::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $byTitle) | Where-Object {
    $b = $_.Current.BoundingRectangle
    $screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $b.Right -gt $screen.Left -and $b.Left -lt $screen.Right -and
        $b.Bottom -gt $screen.Top -and $b.Top -lt $screen.Bottom
}) }
function Get-Chips { @($AE::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, $byChip)) }
function New-Card($count = 1) {
    [void][Mouse]::MoveTo(200, 300) # Arrivals must not queue under the pointer.
    Start-Sleep -Milliseconds 250
    for ($i = 0; $i -lt $count; $i++) {
        & (Join-Path $PSScriptRoot 'toast.ps1') -Title "Row $($i + 1)" -Body "Interaction check line $($i + 1)" -SuppressPopup
        Start-Sleep -Milliseconds 150
    }
    $w = [Diagnostics.Stopwatch]::StartNew()
    do { Start-Sleep -Milliseconds 50; $c = @(Get-Cards) } while (-not $c.Count -and $w.ElapsedMilliseconds -lt 5000)
    if (-not $c.Count) { throw 'No card appeared.' }
    Start-Sleep -Milliseconds 400
    $c[0]
}
function Wait-Gone($ms) {
    $w = [Diagnostics.Stopwatch]::StartNew()
    do { if (-not @(Get-Cards).Count) { return $w.ElapsedMilliseconds }; Start-Sleep -Milliseconds 10 } while ($w.ElapsedMilliseconds -lt $ms)
    -1
}
function Shot($rect, $file) {
    $bmp = New-Object System.Drawing.Bitmap ([int]$rect.Width), ([int]$rect.Height)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen([int]$rect.X, [int]$rect.Y, 0, 0, $bmp.Size)
    $bmp.Save((Join-Path $root "docs\screenshots\$file.png"), [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
}
function Drag($b, $distance, $pauseBeforeRelease = 0) {
    $x = [int]($b.X + $b.Width * 0.4); $y = [int]($b.Y + $b.Height * 0.5)
    [void][Mouse]::MoveTo($x, $y); Start-Sleep -Milliseconds 100
    [Mouse]::Button($LEFTDOWN)
    for ($d = 0; $d -le [Math]::Abs($distance); $d += 15) { [void][Mouse]::MoveTo($x + [Math]::Sign($distance) * $d, $y); Start-Sleep -Milliseconds 12 }
    if ($pauseBeforeRelease) { Start-Sleep -Milliseconds $pauseBeforeRelease }
    [Mouse]::Button($LEFTUP)
}
# The close chip is its own native window, shown only while its card is hovered. The Rust window also has a UIA button
# provider; this check clicks its center with injected mouse input.
function Dismiss-All { foreach ($c in @(Get-Cards)) {
    $b = $c.Current.BoundingRectangle
    [void][Mouse]::MoveTo([int]($b.X + $b.Width * 0.45), [int]($b.Y + $b.Height * 0.6))
    $w = [Diagnostics.Stopwatch]::StartNew()
    do { $chip = @(Get-Chips | Where-Object { -not $_.Current.IsOffscreen }) | Select-Object -First 1; if ($chip) { break }; Start-Sleep -Milliseconds 50 } while ($w.ElapsedMilliseconds -lt 3000)
    if (-not $chip) { throw 'The Banners dismiss window did not appear; UI Automation must expose its top-level window name.' }
    $r = $chip.Current.BoundingRectangle
    [void][Mouse]::MoveTo([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2))
    Start-Sleep -Milliseconds 75
    [Mouse]::Button($LEFTDOWN); [Mouse]::Button($LEFTUP)
    Start-Sleep -Milliseconds 250
} }

$saved = [System.Windows.Forms.Cursor]::Position
try {
    if (-not (Get-Process banners -ErrorAction SilentlyContinue)) { throw 'Banners is not running.' }
    if (@(Get-Cards).Count) { throw 'A card is already showing; dismiss it first.' }

    # Swipe right past a third of the width: dismissed.
    $card = New-Card; $b = $card.Current.BoundingRectangle
    Drag $b ([int]($b.Width * 0.5)); [void][Mouse]::MoveTo($saved.X, $saved.Y)
    $t = Wait-Gone 1000; if ($t -lt 0) { throw 'A long swipe did not dismiss the card.' }
    Say "long swipe dismissed the card ($t ms after release)"

    # Short swipe: springs back to its slot and stays.
    $card = New-Card; $b = $card.Current.BoundingRectangle
    Drag $b ([int]($b.Width * 0.15)) 200; [void][Mouse]::MoveTo($saved.X, $saved.Y)
    Start-Sleep -Milliseconds 400
    $after = $card.Current.BoundingRectangle
    if ($after.X -ne $b.X) { throw "A short swipe left the card at x=$($after.X), expected $($b.X)." }
    Say "short swipe sprang back to x=$($after.X)"

    # Leftward resistance returns on STRETCH.
    Drag $b -60 200; [void][Mouse]::MoveTo($saved.X, $saved.Y)
    Start-Sleep -Milliseconds 500
    $after = $card.Current.BoundingRectangle
    if ($after.X -ne $b.X) { throw "A resisted left drag left the card at x=$($after.X), expected $($b.X)." }
    Say "resisted left drag returned to x=$($after.X)"

    # Middle click: dismissed.
    [void][Mouse]::MoveTo([int]($b.X + 100), [int]($b.Y + 40)); Start-Sleep -Milliseconds 100
    [Mouse]::Button($MIDDOWN); [Mouse]::Button($MIDUP); [void][Mouse]::MoveTo($saved.X, $saved.Y)
    $t = Wait-Gone 1000; if ($t -lt 0) { throw 'Middle click did not dismiss the card.' }
    Say "middle click dismissed the card ($t ms)"

    # Right-click menu: screenshot it, then Esc closes it and the card stays.
    $card = New-Card; $b = $card.Current.BoundingRectangle
    [void][Mouse]::MoveTo([int]($b.X + 120), [int]($b.Y + 40)); Start-Sleep -Milliseconds 150
    [Mouse]::Button($RIGHTDOWN); [Mouse]::Button($RIGHTUP); Start-Sleep -Milliseconds 600
    Shot $b 'card-menu-open'
    [Mouse]::Esc(); Start-Sleep -Milliseconds 300; [void][Mouse]::MoveTo($saved.X, $saved.Y)
    if (-not @(Get-Cards).Count) { throw 'The card closed when the menu was dismissed.' }
    Say 'right-click menu shown, Esc closed it, card kept (only the card rectangle was captured)'
    Dismiss-All; Start-Sleep -Milliseconds 300

    # Expanded group with the pointer on a fanned card.
    $card = New-Card 6
    $b = $card.Current.BoundingRectangle
    # The source expand target is a 12-DIP zone along the card's bottom edge; click it directly.
    [void][Mouse]::MoveTo([int]($b.X + $b.Width / 2), [int]($b.Y + $b.Height - 6))
    [Mouse]::Button($LEFTDOWN); [Mouse]::Button($LEFTUP); Start-Sleep -Milliseconds 400
    $fanned = @(Get-Cards)
    if ($fanned.Count -lt 2) { throw 'The group did not fan out into card windows.' }
    $b = $fanned[1].Current.BoundingRectangle
    [void][Mouse]::MoveTo([int]($b.X + $b.Width / 2), [int]($b.Y + $b.Height / 2))
    Start-Sleep -Milliseconds 500
    Say "expanded group has $($fanned.Count) fanned card windows; hovered a card"
    [void][Mouse]::MoveTo(200, 300)
    Start-Sleep -Milliseconds 1000 # 400 ms collapse delay plus spring completion
    if (@(Get-Cards).Count -ne 1) { throw 'The fanned group did not collapse on pointer leave.' }
    Say 'fanned group collapsed on pointer leave'
    Dismiss-All; Start-Sleep -Milliseconds 300

    # Mute for 1 hour from the menu (keyboard: first item), then a new toast gets no card. Mutes are in memory:
    # restart the app afterwards to clear it.
    $card = New-Card; $b = $card.Current.BoundingRectangle
    [void][Mouse]::MoveTo([int]($b.X + 120), [int]($b.Y + 40)); Start-Sleep -Milliseconds 150
    [Mouse]::Button($RIGHTDOWN); [Mouse]::Button($RIGHTUP); Start-Sleep -Milliseconds 500
    [Mouse]::Key(0x28); [Mouse]::Key(0x0D); [void][Mouse]::MoveTo($saved.X, $saved.Y)
    if ((Wait-Gone 1000) -lt 0) { throw 'Mute did not dismiss the card.' }
    & (Join-Path $PSScriptRoot 'toast.ps1') -Title 'Muted' -Body 'Should get no card' -SuppressPopup
    Start-Sleep -Milliseconds 2500
    if (@(Get-Cards).Count) { throw 'A muted app still got a card.' }
    Say 'Mute for 1 hour dismissed the card and the next toast got none (restart the app to clear the mute)'
    Say 'PASS'
} catch {
    [void][Mouse]::MoveTo($saved.X, $saved.Y)
    Say "FAIL: $_"
    exit 1
}


