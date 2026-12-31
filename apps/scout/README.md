# Scout

Scout is a file search popup. Press Win+F, type part of a name, and press Enter to open the file. It searches its own
index of your C: drive, which a background service keeps up to date. Scout doesn't search other internal drives.
You can also turn on removable drive search.

![Scout's popup finding files named harbor](../../docs/images/scout.webp)

- Tab previews the selected file, and Ctrl+Enter shows it in its folder.
- Files you picked before, changed recently, or keep in your usual folders are listed higher.
- `*.rs` finds names that end in .rs, and `-word` leaves a word out.
- Start with `today`, `yesterday`, `week`, or `month` to only see files changed since then, like `week budget`.
- `budget > rent` looks for "rent" inside the files whose names match "budget".

Press Ctrl+M and choose **Keyboard shortcuts** to see the rest. In the [settings file](../../docs/settings.md#scout) you
can change the key, or have Scout use Everything 1.5 to find names (searching inside files needs Scout's own index).

There is also a command for scripts:

```powershell
& "$env:ProgramFiles\Scout\scout.com" query "example README.md" --plain
```

## Removable drives

Set `"searchRemovable": true` in [settings.json](../../docs/settings.md#scout) and reopen the native popup. Start typing
as usual. Indexed results appear first. Names from mounted removable drives and USB disks join them when a
background scan finishes. `report` finds names on all of them. Use `E:\ report` to narrow the search to one drive.

Scout reads directory entries with your permissions. It skips hidden, system, offline and reparse entries, network
shares and optical discs. It reads no file contents for the scan. Name, folder, type, date and size filters work.
Ordinary terms ignore case and accents. For example, `cafe` finds `Café.pdf`.
Content search and `scout files` still use the service. The temporary list has an 8 MiB budget, so large drives can
give incomplete results. Close and reopen the popup to pick up file changes. Connecting or removing a drive
refreshes the list. Closing the popup discards it. Files you choose still go into normal pick history.

Scripts can request a one-time scan with `scout.com query "report" --removable --plain`. This waits for the scan.

## Install

Use the [windowsill installer](../../README.md#install), or [build it from source](../../docs/install.md).

## License

Licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), whichever you prefer.
