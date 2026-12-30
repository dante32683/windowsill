# Real-input smoke test for the installed Stash. For each app it copies a marker, opens the app, presses Win+V, pastes
# with Enter, and checks the marker arrived. The panel never takes focus, so every key is sent only while the app
# under test is still in front and the panel is showing, and Esc is never sent (it would reach whatever is focused).
# Don't use the keyboard while it runs (about 15 seconds per app).
#   pwsh -NoProfile -File scripts/smoke.ps1 [-App Notepad|Console|Explorer|Chrome|Word|All] [-Shot file.png] [-Instant]
# Explorer renames a file with F2 and pastes into the rename box, which must stay open until Enter commits it.
# -Instant releases Win+V at once, as a macro or a remapper does, instead of holding each key like a person.
# Run from an elevated shell: Console then checks an elevated window, which only an elevated Stash can paste into.
# Afterward each run deletes its own history entry (the marker, or the console's echo line) through the panel, only
# when the run passed and it is the newest saved entry; see Remove-SmokeEntry.
param([ValidateSet('Notepad', 'Console', 'Explorer', 'Chrome', 'Word', 'All')][string]$App = 'Notepad', [string]$Shot, [switch]$Instant)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class K {
 [DllImport("user32")] public static extern void keybd_event(byte k,byte s,uint f,UIntPtr e);
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c,string t);
 [DllImport("user32")] public static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
 [DllImport("user32")] public static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32")] public static extern void mouse_event(uint f,int dx,int dy,uint d,UIntPtr e);
 public static void Tap(byte k){ keybd_event(k,0,0,UIntPtr.Zero); keybd_event(k,0,2,UIntPtr.Zero); }
 public static void Chord(byte m, byte k){ keybd_event(m,0,0,UIntPtr.Zero); keybd_event(k,0,0,UIntPtr.Zero); keybd_event(k,0,2,UIntPtr.Zero); keybd_event(m,0,2,UIntPtr.Zero); }
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowExW(IntPtr parent,IntPtr after,string c,string t);
 [DllImport("user32")] public static extern bool PostMessageW(IntPtr h,uint m,IntPtr w,IntPtr l);
 public const uint WM_CLOSE = 0x0010;
 // Every top-level window of a class, so a new one can be told apart from those already open.
 public static IntPtr[] OfClass(string c){ var all = new System.Collections.Generic.List<IntPtr>(); var h = IntPtr.Zero;
  while ((h = FindWindowExW(IntPtr.Zero, h, c, null)) != IntPtr.Zero) all.Add(h); return all.ToArray(); }
}
'@
. (Join-Path $PSScriptRoot '..\..\..\scripts\notepad-tab.ps1')
$notepadKept = Save-NotepadSession
function Panel { [K]::FindWindowW('StashPanel', [NullString]::Value) }
function Wait-Until([scriptblock]$test, [int]$ms) {
  $end = (Get-Date).AddMilliseconds($ms)
  while ((Get-Date) -lt $end) { if (& $test) { return $true }; Start-Sleep -Milliseconds 20 }
  return $false
}
function New-Window([string]$process, [scriptblock]$launch) {
  # Launchers hand off to other processes, so find the new window by comparing against what was running.
  $script:before = @(Get-Process $process -ErrorAction SilentlyContinue | ForEach-Object Id)
  & $launch
  $script:found = $null
  $ok = Wait-Until {
    $script:found = Get-Process $process -ErrorAction SilentlyContinue | Where-Object { $script:before -notcontains $_.Id -and $_.MainWindowHandle -ne 0 } | Select-Object -First 1
    $null -ne $script:found
  } 25000
  if (-not $ok) { throw "$process never opened" }
  $script:found.MainWindowHandle
}
function Focus-Window($hwnd) {
  # An input event from this process is what lets it take the foreground from the window the user is in.
  [K]::mouse_event(1, 0, 0, 0, [UIntPtr]::Zero)
  [K]::SetForegroundWindow($hwnd) | Out-Null
  if (-not (Wait-Until { [K]::GetForegroundWindow() -eq $hwnd } 3000)) { throw 'The app never came to the front; not sending keys' }
}
function Edit-Text($hwnd) {
  $c = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::IsTextPatternAvailableProperty, $true)
  $e = [Windows.Automation.AutomationElement]::FromHandle($hwnd).FindFirst('Descendants', $c)
  if ($e) { $e.GetCurrentPattern([Windows.Automation.TextPattern]::Pattern).DocumentRange.GetText(-1) } else { '' }
}
function Press-WinV {
  if ($Instant) {
    # Released at once. Stash holds Win's release back until its mask thread has sent the mask key; without that,
    # Win's release reaches the shell first and opens Search, which takes the foreground.
    [K]::Chord(0x5B, 0x56)
    return
  }
  # Hold the keys the way a person does (about 60 ms each).
  [K]::keybd_event(0x5B, 0, 0, [UIntPtr]::Zero); [K]::keybd_event(0x56, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60
  [K]::keybd_event(0x56, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60; [K]::keybd_event(0x5B, 0, 2, [UIntPtr]::Zero)
}
function Foreground-Process {
  $procId = 0
  [K]::GetWindowThreadProcessId([K]::GetForegroundWindow(), [ref]$procId) | Out-Null
  (Get-Process -Id $procId -ErrorAction SilentlyContinue).ProcessName
}
function Paste-With-Stash($hwnd) {
  Focus-Window $hwnd
  Start-Sleep -Milliseconds 800
  $t0 = Get-Date
  Press-WinV
  $shown = Wait-Until { $p = Panel; $p -ne 0 -and [K]::IsWindowVisible($p) } 3000
  $ms = [int]((Get-Date) - $t0).TotalMilliseconds
  if (-not $shown) { throw 'The panel did not show after Win+V; not sending Enter' }
  # The panel never takes focus: the app under test must still be in front, which also means Enter goes to the hook.
  Start-Sleep -Milliseconds 400
  if ([K]::GetForegroundWindow() -ne $hwnd) { throw 'The app lost the foreground while the panel was open; not sending Enter' }
  if ($script:BeforeEnter) { & $script:BeforeEnter }
  [K]::Tap(0x0D)
  Wait-Until { -not [K]::IsWindowVisible((Panel)) } 2000 | Out-Null
  Start-Sleep -Milliseconds 700
  # Start or Search in front means Win's release got through, whatever the panel did first.
  $front = Foreground-Process
  if ($front -in 'SearchHost', 'StartMenuExperienceHost') { throw "Windows' $front took the foreground after Win+V" }
  "  panel in front after about $ms ms (includes script polling)"
}
function Screenshot { if ($Shot) { Add-Type -AssemblyName System.Drawing; $b = New-Object Drawing.Bitmap 1920, 1080; [Drawing.Graphics]::FromImage($b).CopyFromScreen(0, 0, 0, 0, $b.Size); $b.Save($Shot) } }

function Open-Notepad {
  # Windows 11 Notepad opens new windows inside a Notepad process that's already running, so the new window is found
  # by its handle (class "Notepad"), not by a new process, and closed by handle afterward.
  $before = [K]::OfClass('Notepad')
  Start-Process (Join-Path $env:WINDIR 'System32\notepad.exe')
  $script:found = [IntPtr]::Zero
  $opened = Wait-Until {
    $script:found = [K]::OfClass('Notepad') | Where-Object { $before -notcontains $_ -and [K]::IsWindowVisible($_) } | Select-Object -First 1
    $null -ne $script:found -and $script:found -ne [IntPtr]::Zero
  } 25000
  if (-not $opened) { throw 'notepad never opened' }
  $h = $script:found
  try { Focus-Window $h; New-OwnNotepadTab $h } catch { [K]::PostMessageW($h, [K]::WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null; throw }
  $h
}

function Test-Notepad($marker) {
  Set-Clipboard -Value $marker; Start-Sleep -Milliseconds 600
  $hwnd = Open-Notepad
  try {
    Paste-With-Stash $hwnd; Screenshot
    (Edit-Text $hwnd).Trim() -eq $marker
  } finally {
    try { Focus-Window $hwnd } catch { }
    Close-OwnNotepadTab $hwnd
  }
}

function Test-Console($marker) {
  # The pasted text is a command that writes the marker to a file, so the check doesn't depend on reading the console.
  $out = Join-Path $env:TEMP 'stash-smoke.txt'; Remove-Item $out -ErrorAction SilentlyContinue
  Set-Clipboard -Value "echo $marker> `"$out`""; Start-Sleep -Milliseconds 600
  Start-Process conhost.exe -ArgumentList 'cmd.exe /k title StashSmoke'
  $hwnd = [IntPtr]::Zero
  # An elevated console's title is prefixed with "Administrator:".
  if (-not (Wait-Until {
        $c = Get-Process cmd -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowTitle -like '*StashSmoke' } | Select-Object -First 1
        if ($c) { $script:hwnd = $c.MainWindowHandle }
        $null -ne $c } 15000)) { throw 'The console never opened' }
  $hwnd = $script:hwnd
  try {
    Paste-With-Stash $hwnd; Screenshot
    if ([K]::GetForegroundWindow() -ne $hwnd) { throw 'The console is not in front; not sending Enter' }
    [K]::Tap(0x0D); Start-Sleep -Milliseconds 800
    (Test-Path $out) -and ((Get-Content $out -Raw).Trim() -eq $marker)
  } finally {
    Get-CimInstance Win32_Process -Filter "Name='cmd.exe'" | Where-Object { $_.CommandLine -match 'StashSmoke' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
  }
}

$chrome = 'C:\Program Files\Google\Chrome\Application\chrome.exe'
# A file's rename box takes the paste: F2, Home for the caret at the start, Win+V, Enter. The box must still be open
# after the paste (the file keeps its name until Enter commits the rename), and the file ends up as marker + old name.
function Test-Explorer($marker) {
  Set-Clipboard -Value $marker; Start-Sleep -Milliseconds 600
  $dir = Join-Path $env:TEMP 'stash-smoke-explorer'
  Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
  New-Item -ItemType Directory $dir | Out-Null
  Set-Content (Join-Path $dir 'a.txt') 'x'
  Start-Process explorer.exe -ArgumentList "/select,`"$dir\a.txt`""
  $hwnd = [IntPtr]::Zero
  $opened = Wait-Until {
    foreach ($w in (New-Object -ComObject Shell.Application).Windows()) {
      if ($w.LocationURL -like '*stash-smoke-explorer*') { $script:hwnd = [IntPtr]$w.HWND; return $true }
    }
    $false
  } 15000
  if (-not $opened) { throw 'The Explorer window never opened' }
  $hwnd = $script:hwnd
  try {
    Start-Sleep -Milliseconds 1500
    Focus-Window $hwnd
    [K]::Tap(0x71); Start-Sleep -Milliseconds 1000   # F2: the rename box opens with the name selected
    [K]::Tap(0x24); Start-Sleep -Milliseconds 200    # Home: caret before the name
    $script:BeforeEnter = {
      Screenshot
      # Still renaming: the file keeps its name until the box is committed.
      if (-not (Test-Path (Join-Path $dir 'a.txt'))) { throw 'The rename already ended before Enter' }
    }
    Paste-With-Stash $hwnd
    $script:BeforeEnter = $null
    if ([K]::GetForegroundWindow() -ne $hwnd) { throw 'Explorer is not in front after the paste' }
    Start-Sleep -Milliseconds 300
    if (-not (Test-Path (Join-Path $dir 'a.txt'))) { throw 'The paste ended the rename instead of landing in the box' }
    [K]::Tap(0x0D); Start-Sleep -Milliseconds 1200   # commits the rename
    Test-Path (Join-Path $dir "${marker}a.txt")
  } finally {
    foreach ($w in (New-Object -ComObject Shell.Application).Windows()) { if ($w.LocationURL -like '*stash-smoke-explorer*') { $w.Quit() } }
    Start-Sleep -Milliseconds 500
    Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
  }
}

function Test-Chrome($marker) {
  Set-Clipboard -Value $marker; Start-Sleep -Milliseconds 600
  $profile = Join-Path $env:TEMP 'stash-smoke-chrome'
  # A throwaway profile, so the user's Chrome is never touched. The page copies the textarea into the window title.
  # Background networking stays off: Chrome on the test machine wasn't registered with Google's updater, and the update
  # check opens a "Can't update Chrome" bubble that takes the foreground while the panel is open.
  # The page titles itself "ready" once the textarea has focus: Chrome moves focus from its frame into the page only
  # when the page has loaded, and that move closes the panel if Win+V came first (seen 2026-11-14).
  $page = 'data:text/html,<textarea id=t autofocus></textarea><script>t.onfocus=()=>document.title=''ready'';if(document.activeElement===t)document.title=''ready'';t.oninput=()=>document.title=t.value</script>'
  $hwnd = New-Window chrome { Start-Process $chrome -ArgumentList "--user-data-dir=$profile --no-first-run --disable-background-networking --new-window `"$page`"" }
  try {
    if (-not (Wait-Until { (Get-Process -Id $script:found.Id).MainWindowTitle -like 'ready*' } 10000)) { throw 'The page never took focus' }
    Start-Sleep -Milliseconds 300
    Paste-With-Stash $hwnd; Screenshot
    (Get-Process -Id $script:found.Id).MainWindowTitle -like "$marker*"
  } finally {
    Get-CimInstance Win32_Process -Filter "Name='chrome.exe'" | Where-Object { $_.CommandLine -like '*stash-smoke-chrome*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    Remove-Item $profile -Recurse -Force -ErrorAction SilentlyContinue
  }
}

function Test-Word($marker) {
  Set-Clipboard -Value $marker; Start-Sleep -Milliseconds 600
  $word = New-Object -ComObject Word.Application
  try {
    $word.Visible = $true
    $doc = $word.Documents.Add()
    Start-Sleep -Milliseconds 1500
    Paste-With-Stash ([IntPtr]$word.ActiveWindow.Hwnd); Screenshot
    $doc.Content.Text.Trim() -eq $marker
  } finally {
    try { $doc.Close(0) } catch {}
    try { $word.Quit(0) } catch {}
  }
}

# The history file the installed Stash saves (about 400 ms after a change). Newest entry first.
$historyFile = Join-Path $env:LOCALAPPDATA 'Stash\history.json'
function Read-History {
  try { (Get-Content $historyFile -Raw -ErrorAction Stop | ConvertFrom-Json).entries } catch { @() }
}
# Deletes the history entry this run's marker made, so the user's Win+V list isn't left with smoke leftovers. The entry
# is the newest (a paste makes an entry the newest), which the panel selects when it opens, and Ctrl+Delete removes
# the selected row. Safe by construction: nothing is sent unless the newest saved entry holds the marker, and the
# result is checked against the saved file afterward (the count drops by one and no entry holds the marker). Any
# other entry is never touched. The keys go to a blank Notepad window the cleanup opens for itself, never to the
# window that started the smoke (an agent's own app: an Esc or Delete there can end its session).
function Remove-SmokeEntry([string]$marker) {
  $isMarker = { $e = @(Read-History)[0]; $null -ne $e -and $e.kind -eq 'text' -and $e.text -like "*$marker*" }
  if (-not (Wait-Until $isMarker 3000)) { return "  left in history: no newest entry holds '$marker'" }
  $count = @(Read-History).Count
  $blank = Open-Notepad
  try {
    Focus-Window $blank
    Start-Sleep -Milliseconds 300
    if ([K]::GetForegroundWindow() -ne $blank) { return '  left in history: the blank Notepad never came to the front; no keys sent' }
    Press-WinV
    if (-not (Wait-Until { $p = Panel; $p -ne 0 -and [K]::IsWindowVisible($p) } 3000)) { return '  left in history: the panel did not show' }
    Start-Sleep -Milliseconds 400
    if ([K]::GetForegroundWindow() -ne $blank) { return '  left in history: Notepad lost the foreground; no keys sent' }
    # The panel is open, so it has the keys: Ctrl+Delete removes the selected (newest) row.
    [K]::Chord(0x11, 0x2E)
    $gone = Wait-Until { $h = @(Read-History); $h.Count -eq $count - 1 -and -not ($h | Where-Object { $_.kind -eq 'text' -and $_.text -like "*$marker*" }) } 3000
    # Bringing the taskbar to the front closes the panel (a window other than the target came forward); Esc is never sent.
    Focus-Window ([K]::FindWindowW('Shell_TrayWnd', [NullString]::Value))
    Wait-Until { -not [K]::IsWindowVisible((Panel)) } 2000 | Out-Null
    if ($gone) { '  removed its history entry' } else { '  history entry not removed (or another entry changed): check the history' }
  } finally {
    try { Focus-Window $blank } catch { }
    Close-OwnNotepadTab $blank
  }
}

$apps = if ($App -eq 'All') { 'Notepad', 'Console', 'Explorer', 'Chrome', 'Word' } else { , $App }
$failed = $false
foreach ($name in $apps) {
  "$name"
  $marker = 'stash-smoke-' + [guid]::NewGuid().ToString('N').Substring(0, 8)
  if ($name -eq 'Chrome' -and -not (Test-Path $chrome)) { "  SKIP: Chrome isn't installed"; continue }
  $passed = $false
  try {
    if (& "Test-$name" $marker) { "  PASS"; $passed = $true } else { "  FAIL: '$marker' did not arrive"; $failed = $true }
  } catch { "  FAIL: $($_.Exception.Message)"; $failed = $true }
  # Only after a pass: it proves the panel's first row was the marker's entry, which is the row Ctrl+Delete removes.
  # Console's clipboard text is an echo line holding the marker, so the same lookup covers it.
  if ($passed) { try { Remove-SmokeEntry $marker } catch { "  history cleanup failed: $($_.Exception.Message)" } }
  else { "  history entry for '$marker' left in place (the run failed)" }
}
try { Restore-NotepadSession $notepadKept } catch { "  FAIL: $($_.Exception.Message)"; $failed = $true }
if ($failed) { exit 1 }
