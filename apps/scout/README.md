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

## Install

Use the [windowsill installer](../../README.md#install), or [build it from source](../../docs/install.md).

## License

Licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), whichever you prefer.
