# Stash

Stash is a clipboard history for Windows. Press Win+V and it opens at your text cursor with the text, images, links, and
files you copied. Start typing to search them, and press Enter to paste one.

![Stash's panel over Notepad, listing copied text, a file, a picture, and a color](../../docs/images/stash.webp)

- Tab previews the selected entry.
- If an entry can be pasted another way, Shift+Enter opens **Paste as**. Formatted text can become plain text, and a
  picture can become another format.
- Pinned entries stay when older ones are cleared.
- API keys and tokens that Stash recognizes are shown masked and are never saved to disk.
- Some apps mark what you copy as private, like password managers and private browser windows. Stash masks that text too,
  and forgets it after an hour.

Stash takes Win+V from Windows' own clipboard history while it runs. You can choose another key, or leave out the copies
from certain programs, in its [settings file](../../docs/settings.md#stash).

## Install

Use the [windowsill installer](../../README.md#install), or [build it from source](../../docs/install.md).

## License

Licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), whichever you prefer.
