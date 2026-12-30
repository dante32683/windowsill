# Settings

Each app's menu has the common settings. The rest are in a JSON file. Choose **Edit settings…** in the app's menu to open
it (for Flip, open **Flip settings** from the Start menu). Anything missing from a file uses its default.

Keys are written like `"Win+V"`, `"Ctrl+Alt+S"`, or `"F20"`, and `"none"` turns a key off.

## Stash

`%APPDATA%\Stash\settings.json`. Restart Stash after changing it. If Stash can't read the file, it says so and keeps the
last settings that worked.

| Setting | Default | What it does |
| --- | --- | --- |
| `hotkey` | `"Win+V"` | Opens the panel |
| `maxEntries` | `500` | How many entries to keep besides pins (10 to 5000) |
| `keyMinutes` | `60` | How long a recognized key or token stays in the list, in minutes |
| `neverSave` | none | Programs whose copies are never saved, like `["notepad.exe"]` |
| `pasteWith` | `{ "mintty.exe": "shift+insert" }` | The keys Stash uses to paste into a program, `"ctrl+v"` or `"shift+insert"` |

## Scout

`%APPDATA%\Scout\settings.json`. Restart Scout after changing `hotkey` or `preferredFolders`.

| Setting | Default | What it does |
| --- | --- | --- |
| `hotkey` | `"Win+F"` | Opens the popup |
| `index` | `"native"` | `"native"` uses Scout's own index, and `"everything"` uses Everything 1.5 |
| `searchRemovable` | `false` | Include [removable drives](../apps/scout/README.md#removable-drives) in native popup name searches while the popup is open |
| `keepSearchSeconds` | `90` | How long Scout remembers your search after you close it without opening a file. `0` always starts empty, and `-1` keeps it until you clear it |
| `preferredFolders` | Documents, dev, Downloads, Desktop, and Pictures | Folders whose files are listed a little higher. Use full paths, or paths inside your user folder |
| `defenderExclusionForSearch` | `false` | See below |

Searching inside files can be slow the first time, usually because Microsoft Defender scans each file as Scout opens it.
With `defenderExclusionForSearch` set to `true`, Defender skips the files `scout.exe` reads. Leave it off unless the search
is too slow for you. It takes effect when you run Setup again, or when you run
`C:\Program Files\windowsill\payload\apps\scout\scripts\defender-exclusion.ps1` as an administrator. Setting it back to
`false` doesn't remove the exclusion. Run that script with `-Remove` for that.

## Glimpse

`%APPDATA%\Glimpse\config.json`. Restart Glimpse after changing it.

| Setting | Default | What it does |
| --- | --- | --- |
| `screenshotKey` | `"Win+Shift+S"` | Takes a screenshot |
| `printScreen` | `true` | Print Screen takes a screenshot too |
| `recordKey` | `"Win+Shift+R"` | Records the screen |
| `timerKey` | `"Ctrl+PrintScreen"` | Takes a screenshot after 3 seconds |
| `colorPickerKey` | `"Alt+Shift+C"` | Picks a color from the screen |
| `saveFolder` | your Screenshots folder | Where screenshots are saved |
| `recordingFolder` | `Videos\Screen Recordings` | Where recordings are saved |
| `previewSeconds` | `3.5` | How long the preview stays after a screenshot (0.5 to 120) |
| `recordingPreviewSeconds` | `5` | The same, after a recording |
| `mostCompatibleRecording` | `false` | Records H.264 video, which plays on more devices but makes larger files |

## Flip

`%APPDATA%\Flip\settings.json`. These apply to the command line's presets (`flip convert --help`), not to the menu in
Explorer.

| Setting | Default | What it does |
| --- | --- | --- |
| `typeChanges` | `"everywhere"` | `"never"` stops the `lossless` preset from changing a file's type, like PNG to WebP |
| `sharingMegabytes` | `20` | The largest file the `sharing` preset makes, in MB |

## Banners

`%LOCALAPPDATA%\Banners\settings.json`. Changes apply when you save the file. The tray menu covers which apps it shows,
pausing, and which monitor to use.

| Setting | Default | What it does |
| --- | --- | --- |
| `maxCards` | `3` | How many cards can be on screen at once |
| `resumeDelaySeconds` | `3` | How long to wait before showing cards after the PC wakes from sleep |
| `placement.edgeGapPx` | `9` | The gap between the cards and the edge of the screen |
| `placement.stackGapPx` | `9` | The gap between cards |

Peep has no settings file to edit.
