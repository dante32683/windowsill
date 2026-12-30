# Building and installing from source

If you just want to use windowsill, download the installer from the
[Releases page](https://github.com/dante32683/windowsill/releases). This page is for building it yourself.

## Install one app

You need Windows 11 24H2 or later, Rust, the MSVC build tools, and
[PowerShell 7](https://learn.microsoft.com/powershell/scripting/install/installing-powershell-on-windows). Flip and
Banners also need the Windows SDK, and Flip needs the [native bundles](#native-bundles).

Open PowerShell 7 as an administrator in the root of the repository and run the app's install script. It builds the app,
installs it, and starts it:

```powershell
pwsh -NoProfile -File apps/stash/scripts/install.ps1
pwsh -NoProfile -File apps/glimpse/scripts/install.ps1
pwsh -NoProfile -File apps/peep/scripts/install.ps1
pwsh -NoProfile -File apps/flip/scripts/install.ps1
pwsh -NoProfile -File apps/banners/scripts/install.ps1
```

Scout has a second script for its index service. Without the service, Scout needs Everything 1.5, and it can only search
names.

```powershell
pwsh -NoProfile -File apps/scout/scripts/install.ps1
pwsh -NoProfile -File apps/scout/scripts/install-index.ps1
```

Add `-NoBuild` to install what is already in `target\release`.

To remove an app, run its script with `-Uninstall`. Flip has a separate script, `apps/flip/scripts/uninstall.ps1`. For
Scout, run `install-index.ps1 -Uninstall` first, since the service runs from Scout's folder. Add `-Purge` to delete the
index too.

Stash, Scout, Glimpse, and Peep go in `C:\Program Files`, for everyone who uses the PC. Flip and Banners go in
`%LOCALAPPDATA%\Programs`, for your account only. You don't need Developer Mode.

### Certificates

Setup and the install scripts create a certificate on your PC for each app, tell Windows to trust it, and sign the app
with it. The certificate's private key is deleted right after that.

- Stash, Scout, Glimpse, and Peep need it to work over windows that run as administrator. Each is installed as two
  copies of the same program, and only the second one is signed, so the app itself has normal rights.
- Flip needs it to show up in Explorer's menu, and Banners to read notifications. It signs a small MSIX package that
  gives them an identity in Windows.

You can also run an app straight from `target\release` after `cargo build --release`, but it won't see keys pressed over
windows that run as administrator. Flip has to be installed to show up in Explorer's menu.

## The suite installer

`installer/build.ps1` builds all six apps and makes `windowsill-<version>-setup.exe` in `installer\out`. It needs the
Windows SDK, Inno Setup 6 (`winget install --id JRSoftware.InnoSetup -e`), and `vc_redist.x64.exe`, which it looks for in
your Visual Studio folder (or pass its path with `-VcRedist`):

```powershell
pwsh -NoProfile -File installer/build.ps1
```

Setup unpacks to `C:\Program Files\windowsill` and runs the same install scripts as above for each app you pick. Its log
is `setup.log` in that folder. If Banners or Flip is picked by someone whose account isn't an administrator, Setup skips
those two and says so. Running Setup again with an app unchecked doesn't remove that app.

Uninstalling removes all the windowsill apps, including any you installed from source, but Banners and Flip only for the
account that does it. If another administrator has them too, quit Banners in that account first. It runs each app's uninstall script and restores Windows' notification settings for the apps Banners was
handling. Its log is `%TEMP%\windowsill-uninstall.log`.

Both work silently with Inno Setup's usual switches, such as `/VERYSILENT`. Setup exits with 9 if an app didn't install,
and `/REMOVEDATA=1` makes a silent uninstall remove the settings and history too. Test an installer you built in a
virtual machine, since it replaces the copies you have installed.

## Native bundles

Flip uses libheif for HEIC and AVIF files, and ffmpeg for audio and video. The video previews in Peep, Scout, and Stash
use ffmpeg too. Both are built ahead of time and attached to a release in this repository. [tools/bundles.json](../tools/bundles.json) lists the exact files with their SHA-256 hashes.

The install scripts download them, check the hashes, and keep them in
`%LOCALAPPDATA%\windowsill\bundles`. To use your own build, pass `-HeifDirectory <folder>` or `-FfmpegDirectory <folder>`
to Flip's install script. The build recipes are in [tools/libheif](../tools/libheif/README.md) and
[tools/ffmpeg](../tools/ffmpeg/README.md).
