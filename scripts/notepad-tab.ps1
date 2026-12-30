# A Notepad tab of the test's own. Notepad reopens the tabs a person left, saved files included, so typing into a new
# window's front tab edits their file: until 2026-12-29 the tests typed over, and then emptied, a script a person had
# open (its saved copy was fine). Open-Notepad (run.ps1, apps/stash/scripts/smoke.ps1) calls
# New-OwnNotepadTab before it hands the window out, and only that tab is ever cleared or closed.
# Needs the K helper (apps/stash/scripts/smoke.ps1) and UIAutomationClient. Both functions want the window in front.

$script:ownNotepadTabs = @{}  # window handle -> the UI Automation runtime ID of the tab made in it

function Get-SelectedNotepadTab([IntPtr]$hwnd) {
    $tabs = [Windows.Automation.AutomationElement]::FromHandle($hwnd).FindAll('Descendants',
        [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty,
            [Windows.Automation.ControlType]::TabItem))
    foreach ($tab in $tabs) {
        if ($tab.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Current.IsSelected) {
            return ($tab.GetRuntimeId() -join '.')
        }
    }
}

# The document's text. By control type, since a tab's tooltip (its file's full path) has a text pattern too.
function Get-NotepadText([IntPtr]$hwnd) {
    $e = [Windows.Automation.AutomationElement]::FromHandle($hwnd).FindFirst('Descendants',
        [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty,
            [Windows.Automation.ControlType]::Document))
    if ($e) { $e.GetCurrentPattern([Windows.Automation.TextPattern]::Pattern).DocumentRange.GetText(-1).Trim() } else { '' }
}

function New-OwnNotepadTab([IntPtr]$hwnd) {
    $restored = $null
    $end = (Get-Date).AddSeconds(5)
    while (-not $restored -and (Get-Date) -lt $end) { $restored = Get-SelectedNotepadTab $hwnd; Start-Sleep -Milliseconds 50 }
    if (-not $restored) { throw 'Notepad shows no tab; nothing was typed' }
    if ([K]::GetForegroundWindow() -ne $hwnd) { throw 'Notepad is not in front; nothing was typed' }
    [K]::Chord(0x11, 0x4E)  # Ctrl+N: a new tab
    $end = (Get-Date).AddSeconds(5)
    while ((Get-Date) -lt $end) {
        $own = Get-SelectedNotepadTab $hwnd
        if ($own -and $own -ne $restored -and (Get-NotepadText $hwnd) -eq '') { $script:ownNotepadTabs["$hwnd"] = $own; return }
        Start-Sleep -Milliseconds 50
    }
    throw 'Notepad opened no empty tab of its own; nothing was typed'
}

# Empties and closes the test's own tab (an empty unsaved tab closes without asking), then the window. The person's
# tabs stay as they were, for Notepad to reopen next time.
function Close-OwnNotepadTab([IntPtr]$hwnd) {
    $own = $script:ownNotepadTabs["$hwnd"]
    if ($own -and [K]::GetForegroundWindow() -eq $hwnd -and (Get-SelectedNotepadTab $hwnd) -eq $own) {
        [K]::Chord(0x11, 0x41); [K]::Tap(0x2E); Start-Sleep -Milliseconds 200  # Ctrl+A, Delete
        if ((Get-NotepadText $hwnd) -eq '') { [K]::Chord(0x11, 0x57); Start-Sleep -Milliseconds 300 }  # Ctrl+W
    } else {
        Write-Warning "left the test's text in Notepad: its own tab wasn't in front"
    }
    $script:ownNotepadTabs.Remove("$hwnd")
    [K]::PostMessageW($hwnd, [K]::WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
}

# Notepad's saved session (the tabs it reopens). Closing two test windows drops the person's tabs from it even though
# nothing typed in them, so a run keeps the session's files at its start and puts them back once Notepad has exited.
$script:notepadSession = Join-Path $env:LOCALAPPDATA 'Packages\Microsoft.WindowsNotepad_8wekyb3d8bbwe\LocalState'

# Returns the session's files as path -> bytes, or null while Notepad is open: its own exit then writes the session.
function Save-NotepadSession {
    if (Get-Process notepad -ErrorAction SilentlyContinue) { return $null }
    $kept = @{}
    foreach ($folder in 'TabState', 'WindowState') {
        foreach ($file in Get-ChildItem -LiteralPath (Join-Path $script:notepadSession $folder) -File -ErrorAction SilentlyContinue) {
            $kept[$file.FullName] = [IO.File]::ReadAllBytes($file.FullName)
        }
    }
    $kept
}

function Restore-NotepadSession($kept) {
    if ($null -eq $kept) { return }
    $open = @(Get-Process notepad -ErrorAction SilentlyContinue)
    if ($open.Count) { $open | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue }
    if (Get-Process notepad -ErrorAction SilentlyContinue) { throw "Notepad is still open, so its saved tabs weren't put back" }
    foreach ($folder in 'TabState', 'WindowState') {
        Get-ChildItem -LiteralPath (Join-Path $script:notepadSession $folder) -File -ErrorAction SilentlyContinue |
            Where-Object { -not $kept.ContainsKey($_.FullName) } | Remove-Item
    }
    foreach ($path in $kept.Keys) { [IO.File]::WriteAllBytes($path, $kept[$path]) }
}
