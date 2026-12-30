# windowsill

windowsill is six small apps for Windows 11. They come in one installer, but each one works on its own, so you can
install only the ones you want.

- [Stash](apps/stash/README.md) keeps a clipboard history you can search. It opens with Win+V, where Windows' own
  clipboard panel used to be.
- [Scout](apps/scout/README.md) finds files by name, or by the text inside them. Press Win+F.
- [Glimpse](apps/glimpse/README.md) records the screen and takes screenshots, which you can draw on.
- [Peep](apps/peep/README.md) previews the file you selected in Explorer when you press Space.
- [Flip](apps/flip/README.md) converts images, audio, video, and text from Explorer's right-click menu.
- [Banners](apps/banners/README.md) shows notifications as cards grouped by app, instead of Windows' own banners.

| | |
| --- | --- |
| <a href="apps/stash/README.md"><img src="docs/images/stash.webp" alt="Stash's panel over Notepad, listing copied text, a file, a picture, and a color" width="400"></a><br>Stash | <a href="apps/scout/README.md"><img src="docs/images/scout.webp" alt="Scout's popup finding files named harbor" width="400"></a><br>Scout |
| <a href="apps/glimpse/README.md"><img src="docs/images/glimpse.webp" alt="Glimpse's editor with a price circled in red and an arrow to it" width="400"></a><br>Glimpse | <a href="apps/peep/README.md"><img src="docs/images/peep.webp" alt="Peep's card showing a photo" width="400"></a><br>Peep |
| <a href="apps/flip/README.md"><img src="docs/images/flip.webp" alt="Flip's menu in Explorer, with formats to convert a photo to" width="400"></a><br>Flip | <a href="apps/banners/README.md"><img src="docs/images/banners.webp" alt="Two Banners cards, one for mail and one for a calendar" width="400"></a><br>Banners |

## Install

windowsill is in beta. It needs Windows 11 24H2 or later and an Intel or AMD processor (it doesn't run on ARM PCs). Press
Win+R and run `winver` to see which version you have.

1. Download `windowsill-<version>-setup.exe` from the
   [Releases page](https://github.com/dante32683/windowsill/releases).
2. Run it. The installer isn't signed yet, so Windows may say it "protected your PC". Choose **More info**, then
   **Run anyway**. If Smart App Control is turned on it can block the installer completely, and Windows has no way to
   allow a single app.
3. Approve the administrator prompt and pick your apps. Installing takes a few minutes.

Stash, Scout, Glimpse, and Peep are installed for everyone who uses the PC. Banners and Flip are installed only for the
account that runs Setup, and it has to be an administrator account. Another administrator can run Setup again to get
them, but a standard account can't have them yet.

### First steps

| App | How to open it |
| --- | --- |
| Stash | Win+V |
| Scout | Win+F |
| Glimpse | Win+Shift+S or Print Screen for a screenshot, Win+Shift+R to record, Ctrl+Print Screen for a 3-second timer, Alt+Shift+C to pick a color |
| Peep | Select a file in Explorer, or in an Open or Save window, and press Space |
| Flip | Right-click a file in Explorer and choose **Flip** |
| Banners | Right-click its icon in the tray and choose **All apps**, or pick apps under **Apps shown by Banners** |

Some of these keys already do something in Windows (Win+F opens Feedback Hub, for example). The app takes them over while
it's running. You can change the keys for Stash, Scout, and Glimpse in their [settings files](docs/settings.md). Banners
shows nothing until you pick some apps.

### What it changes on your PC

- The first time you install an app other than Flip, Setup sets it to start when you sign in. You can turn that off in
  Settings > Apps > Startup.
- Scout adds a background service that keeps an index of your file names. It runs as SYSTEM.
- Setup creates a certificate on your PC for each app and tells Windows to trust it. Stash, Scout, Glimpse, and Peep need
  one to work over windows that run as administrator. Flip needs one to appear in Explorer's menu, and Banners to read
  notifications. Each certificate's private key is deleted right after it signs the app.
- The apps check GitHub for a new version once a day. They share one check, so to stop it, turn off **Check for updates
  daily** in the menu of each app you use (Flip doesn't check). Nothing else is sent, and there is no telemetry.
- Stash saves your clipboard history in `%LOCALAPPDATA%\Stash`, and the files aren't encrypted. It keeps your pins and
  the last 500 other entries. API keys and tokens that it recognizes are never saved, but it can't recognize every
  secret, so a password you copy may end up in there.

### Known problems

- Screen readers can't read the cards and popups yet.
- If you sign out while drawing on a preview, the drawing is lost. The original file is fine.
- If Windows or Glimpse crashes during a recording, the video may not play. With `"mostCompatibleRecording": true` in
  Glimpse's settings, most PCs save a kind of MP4 that still plays up to the crash, but the files are larger.
- Running Setup again with an app unchecked doesn't remove that app.
- Uninstalling removes Banners and Flip only for the account that does it. If another administrator installed them too,
  quit Banners in that account first.

### Uninstall

Go to Settings > Apps > Installed apps > windowsill. This removes all the windowsill apps, including any you installed
from source. Your settings, your Stash history, and the originals Flip saved for Undo are kept unless you check **Also
remove my settings and history**. That moves them to the Recycle Bin and deletes Scout's index.

Please report problems on the [Issues page](https://github.com/dante32683/windowsill/issues).

## Build

You need Windows, Rust, and the MSVC build tools. Build one app at a time from the root of the repository:

```powershell
cargo build --release -p peep
```

[docs/install.md](docs/install.md) explains how to install an app you built and how to build the installer.

AI agents, mostly Claude, wrote the code.

## License

windowsill is licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), whichever you prefer.

The installer also includes FFmpeg (GPL-3.0-or-later). Flip uses the libheif and libde265 libraries
(LGPL-3.0-or-later), which you may replace with your own builds and debug together with Flip. Their source code is on the
bundles releases: [FFmpeg](https://github.com/dante32683/windowsill/releases/tag/bundles-2026-12-21), and
[libheif and libde265](https://github.com/dante32683/windowsill/releases/tag/bundles-2026-11-16). Licenses for the other
dependencies are in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
