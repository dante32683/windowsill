# windowsill

Six small apps for Windows 11. Install all of them or only the ones you want.

| App | What it does | How to open it |
| --- | --- | --- |
| [Stash](apps/stash/README.md) | Clipboard history | Win+V |
| [Scout](apps/scout/README.md) | File search | Win+F |
| [Glimpse](apps/glimpse/README.md) | Screenshots and screen recording | Win+Shift+S, Win+Shift+R |
| [Peep](apps/peep/README.md) | File previews | Space in Explorer |
| [Flip](apps/flip/README.md) | File conversion | Right-click a file |
| [Banners](apps/banners/README.md) | Notifications as cards, grouped by app | Tray icon |

| | |
| --- | --- |
| <a href="apps/stash/README.md"><img src="docs/images/stash.webp" alt="Stash's panel over Notepad, listing copied text, a file, a picture, and a color" width="400"></a><br>Stash | <a href="apps/scout/README.md"><img src="docs/images/scout.webp" alt="Scout's popup finding files named harbor" width="400"></a><br>Scout |
| <a href="apps/glimpse/README.md"><img src="docs/images/glimpse.webp" alt="Glimpse's editor with a price circled in red and an arrow to it" width="400"></a><br>Glimpse | <a href="apps/peep/README.md"><img src="docs/images/peep.webp" alt="Peep's card showing a photo" width="400"></a><br>Peep |
| <a href="apps/flip/README.md"><img src="docs/images/flip.webp" alt="Flip's menu in Explorer, with formats to convert a photo to" width="400"></a><br>Flip | <a href="apps/banners/README.md"><img src="docs/images/banners.webp" alt="Two Banners cards, one for mail and one for a calendar" width="400"></a><br>Banners |

## Install

windowsill is in beta. You need Windows 11 24H2 or later on an Intel or AMD PC, and an administrator has to approve
Setup. Banners and Flip only install if you're signed in as one.

1. Download the setup file from the [Releases page](https://github.com/dante32683/windowsill/releases) and run it.
2. It isn't signed yet, so Windows will warn you. Click **More info**, then **Run anyway**. Smart App Control may block
   it completely.
3. Pick your apps.

Banners shows nothing until you pick apps in its tray menu. You can change the keys for Stash, Scout, and Glimpse in
their [settings files](docs/settings.md).

To uninstall, go to Settings > Apps > Installed apps. Your settings and history stay unless you check **Also remove my
settings and history**.

## Good to know

- The apps start when you sign in, except Flip. You can turn that off in Settings > Apps > Startup.
- Stash saves your clipboard history on your PC, unencrypted. It skips API keys and tokens it recognizes, but a password
  you copy could end up in there.
- Scout runs a background service as SYSTEM to index your C: drive. It can also search USB drives, if you turn that on,
  and phones and cameras plugged in over USB. It doesn't search other internal drives yet.
- Setup adds a certificate for each app to the ones Windows trusts. [Here's why](docs/install.md#certificates).
- The apps check GitHub for updates once a day. They don't send anything else.

## Known problems

- Screen readers can't read the cards and popups yet.
- If you sign out while drawing on a preview, you lose the drawing but not the original file.
- If Windows or Glimpse crashes while recording, the video may not play.

If you find another one, please open an [issue](https://github.com/dante32683/windowsill/issues).

## Build and contribute

[docs/install.md](docs/install.md) covers building from source, and [CONTRIBUTING.md](CONTRIBUTING.md) how to send a
pull request. AI agents, mostly Claude, wrote the code.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), whichever you prefer.

The installer includes [FFmpeg](https://github.com/dante32683/windowsill/releases/tag/bundles-2026-12-21)
(GPL-3.0-or-later) and
[libheif and libde265](https://github.com/dante32683/windowsill/releases/tag/bundles-2026-11-16) (LGPL-3.0-or-later),
with their source at those links. You may replace libheif and libde265 with your own builds and debug them with Flip. The
other licenses are in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
