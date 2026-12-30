# Scout

Scout is a file search popup. Press Win+F, type part of a name, and press Enter to open the file. It searches its own
index of your C: drive, which a background service keeps up to date. Other drives aren't indexed yet.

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

## Search a USB phone or camera

Unlock the device and allow USB file access. Use File Transfer on Android or a camera's MTP or PTP mode.
What you can search depends on what Windows exposes. On iPhone this generally means photos and videos.

- In Win+F, type `device: *.jpg`, `device: DCIM IMG_` or `device: *`. The first 100 matches appear as Scout reads names.
- Use a file type, `size:`, `-word` or a wildcard to narrow results. Folders, date filters and file contents are unavailable.
- Press Enter or click a result to **save a copy** in a new file on a local disk. Scout checks the device file's identity and size.
  Some devices omit those details. Their files are searchable but cannot be copied with Scout.
- Close the popup to discard the list. A device change clears the results. Edit the search to refresh them.
- In a terminal, run `scout.com devices "*.jpg"`. Add `--count` for totals without device or file names.

Only an explicit device search starts discovery. Scout reads metadata in the background and keeps a bounded snapshot in RAM.
Large, locked or inaccessible collections can return partial results. The service and search history never receive this list.
Connecting a device does not automatically copy files, and Scout never writes to a phone or camera.

## Install

Use the [windowsill installer](../../README.md#install), or [build it from source](../../docs/install.md).

## License

Licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), whichever you prefer.
