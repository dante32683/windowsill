# Windowsill FFmpeg

An x86-64 Windows UCRT build of **FFmpeg 8.0.3**, for Flip and Peep. Ship
`ffmpeg.exe` and **`ffprobe.exe`**: `apps/flip/src/media.rs::probe` calls ffprobe
before and after conversion. Codec libraries and the QSV dispatcher link statically;
no redistributable DLLs accompany the executables. Windows system DLLs and installed
GPU drivers remain runtime dependencies. The shipped build is pinned in
[`tools/bundles.json`](../bundles.json) and published as a release asset
([Native bundles](../../docs/install.md#native-bundles)).

## Allowlist

Derived from `apps/flip/src/media.rs` (`hardware`, `encoding_args`, `fits`, and
`convert`) and `apps/flip/src/plan.rs` (media formats). The exact configure command,
including the complete PCM decoder list, lives in [build.sh](build.sh). Its group
comments explain each app's use. Configure component names differ from CLI names:
`libvpx_vp9` becomes `libvpx-vp9`, and `movtext` becomes `mov_text`.

| Group | Enabled components and reason |
| --- | --- |
| Flip video encoders | `libx264`, `h264_nvenc`, `h264_qsv`, `h264_amf`, and `libvpx-vp9` (WebM). For "Smallest", which keeps an HEVC or AV1 source's codec: `hevc_nvenc`, `av1_nvenc`, `hevc_qsv`, `av1_qsv`, `hevc_amf`, and `av1_amf`. No software HEVC or AV1 encoder. |
| Flip audio encoders | `libmp3lame`, `libopus`, `aac`, `flac`, and `pcm_s24le` (WAV). `pcm_s32le` feeds the audio hash that verifies "no loss" audio. |
| Scoring and hashing | `wrapped_avframe` (the encoder `-f null` selects, so a `-lavfi libvmaf` run can end in `-f null -`), the `hash` and `framehash` muxers (audio hash; remux compare), and the `libvmaf`, `setpts`, and `fps` filters through `--enable-libvmaf` (libvmaf 3.2.1 with its built-in models, from source, below). |
| Flip subtitle encoders | `mov_text` (MP4/MOV), `srt` (MKV), and `webvtt` (WebM). |
| Peep encoder | `rawvideo`, for decoded frames on stdout. |
| Video decoders | H.264, HEVC, AV1 through `libdav1d`, VP8, VP9, MPEG-4 Part 2, and ProRes; also DNxHD, MJPEG, and PNG for Flip's MOV/cover-art policy. MPEG-4 decoding selects the H.263 decoder internally. `wrapped_avframe` carries frames from Flip's `lavfi` probe. |
| Audio decoders | AAC, AAC LATM, MP3, Opus, Vorbis, FLAC, ALAC, and PCM (integer, float, endian, planar, A-law, mu-law, and container variants); AC-3 and E-AC-3 also occur in Flip's copy policy. |
| Subtitle decoders | `ass`, `ssa`, `subrip`, `srt`, `webvtt`, `mov_text`, and `text`, matching Flip's text-subtitle conversion policy. |
| Demuxers | `mov` (MOV/MP4/M4A), `matroska` (MKV/WebM), `avi`, `mpegts`, `flv`, `ogg`, `wav`, `flac`, `mp3`, and `aac`. Trim: `concat` joins the pieces of a cut. |
| Muxers | `mp4`, `mov`, `ipod` (M4A), `matroska`, `webm`, `mp3`, `wav`, `flac`, and `opus` (selects `ogg`); `null` for Flip's hardware probe, and `rawvideo` for Peep; `hash` and `framehash` for verification. |
| Filters | Flip: `pad`, `scale`, `setsar`, and `color`; `format`, `aformat`, and `aresample` for implicit conversion; `transpose`, `hflip`, and `vflip` for automatic orientation. Peep: `scale` and `format`. Smart presets: `libvmaf` scores a candidate against its source, `setpts` and `fps` align the two inputs and cap sharing at 30 fps. `null`/`anull` support identity graphs. FFmpeg's CLI additionally selects `crop`, `rotate`, `trim`, and `atrim`, and the buffer endpoints. |
| Bitstream filters | `aac_adtstoasc` (ADTS AAC into MP4/MKV), `extract_extradata` (in-band headers into container metadata), `h264_mp4toannexb`, `hevc_mp4toannexb`, `vp9_superframe`, and `pgs_frame_merge` (copied PGS in MKV). VP9 decoding additionally selects `vp9_superframe_split`. |
| Parsers | `h264`, `hevc`, `av1`, `vp8`, `vp9`, `mpeg4video`, `aac`, `aac_latm`, `mpegaudio`, `opus`, `vorbis`, `flac`, `ac3`, `dnxhd`, `mjpeg`, and `png`, for probing, packet boundaries, and remuxing. |
| Protocols | Only `file` (Flip inputs/outputs) and `pipe` (Flip progress and Peep frames). |

`--disable-everything --disable-autodetect` starts the allowlist. libvmaf carries libsvm's C++, so
`-static` with `-static-libstdc++` and `-lstdc++` keeps `libstdc++` and `libwinpthread` inside the
executables; `build.sh` fails if either executable imports a GCC runtime DLL. No networking,
capture/output devices, ffplay, docs, or shared libraries are built. The sole device
exception is **`lavfi`**, an in-process virtual input required by Flip's actual
`-f lavfi -i color=s=320x240:d=0.04 ... -f null -` hardware availability test.
Removing it would silently disable Flip's hardware selection. D3D11/DXVA2 APIs
support QSV device setup; no hardware decoders are enabled. zlib supports PNG cover
art and compressed container metadata. libvpx is needed even though it was absent
from the initial dependency shortlist: Flip explicitly encodes WebM with it.

The remux path uses `-map 0 -map_metadata 0 -map_chapters 0 -c copy` and, for
MP4/MOV/M4A, `-movflags +faststart+use_metadata_tags`. Copying an already compatible
stream does not need its encoder or decoder. Matroska's `fits` policy accepts any
known codec, so a finite minimal decoder set cannot promise transcoding every codec
it can copy. Unsupported input codecs still fail through Flip's existing error path.

## Rebuild on Windows

All source, dependency extraction, temporary files, and build products stay in
`D:\ffmpeg-build`. Allow roughly 2 GB, keep the download cache, and use eight jobs
by default (`JOBS=4` lowers resource use). The reference toolchain is MSYS2 UCRT64:
GCC 15.2.0-8, binutils 2.45.1-1, NASM 3.01-1, pkgconf 2.5.1-1, and GNU make 4.4.1-2.
`out/toolchain-packages.txt` records the full installed toolchain. Source and codec
package hashes are pinned; changing the compiler may change the executable bytes. libvmaf is the
exception to "MSYS2 binary packages": see below.

MSYS2 prerequisites, installed only within MSYS2:

```sh
pacman -S --needed make curl tar xz zstd coreutils \
  mingw-w64-ucrt-x86_64-gcc mingw-w64-ucrt-x86_64-binutils \
  mingw-w64-ucrt-x86_64-nasm mingw-w64-ucrt-x86_64-pkgconf
```

Copy this script to `D:\ffmpeg-build\build.sh`, then run from a **UCRT64** shell:

```sh
bash /d/ffmpeg-build/build.sh
```

The script downloads and verifies exact MSYS2 codec packages, extracts their static
libraries and headers into its private `deps/ucrt64`, and relocates pkg-config
prefixes. It also preserves the matching MSYS2 source archives with patches and
PKGBUILDs. Versions: x264 0.165.r3222.b35605a-2, LAME 3.100-3, Opus 1.5.2-1,
dav1d 1.5.2-1, libvpx 1.15.2-1, libvpl 2.15.0-1, AMF headers 1.4.36.0-1,
ffnvcodec headers 13.0.19.0-1, and zlib 1.3.1-1. These are MSYS2 package revisions,
including their upstream patches.

**libvmaf 3.2.1 is built from source, not taken as a package.** MSYS2's `vmaf` 3.2.1-1 binary package has no
built-in models (it was built without `xxd`, so libvmaf's `built_in_models` option silently turned off), and
`libvmaf=model=version=vmaf_v0.6.1` fails with "no such built-in model". `build.sh` instead unpacks the upstream
tarball inside MSYS2's `mingw-w64-vmaf-3.2.1-1.src.tar.zst` (SHA-256 `5df73869...8092`, from that package's
PKGBUILD) and builds it with meson (`--default-library=static -Dbuilt_in_models=true`, tests, docs, and tools
off). meson 1.12.1-2, ninja 1.13.2-1, and `xxd` (from MSYS2's `vim` 9.2.1252-2 package) are extracted privately
into `D:\ffmpeg-build\tools` with pinned hashes, so the MSYS2 install itself gains nothing; `build.sh` fails
if the built library lacks `VMAF_BUILT_IN_MODELS`. `make` also doesn't relink when only a static library
changed, so `build.sh` deletes the linked executables before it runs `make`. Old mirror artifacts can disappear; retain
`downloads/` to rebuild offline with those exact packages. Subsequent runs reuse
the verified downloads and incremental build tree.

For SSH, use a temporary scheduled task so the job survives disconnection. Run this
PowerShell on the build machine after copying the script (do not start a second build):

```powershell
$runner = @'
$env:MSYSTEM = 'UCRT64'
$env:CHERE_INVOKING = '1'
$env:HOME = 'D:\ffmpeg-build\home'
$env:TEMP = 'D:\ffmpeg-build\tmp'
$env:TMP = $env:TEMP
& C:\msys64\usr\bin\bash.exe -c 'export PATH=/ucrt64/bin:/usr/bin; bash /d/ffmpeg-build/build.sh' *> D:\ffmpeg-build\build.log
$LASTEXITCODE | Set-Content D:\ffmpeg-build\exit.txt
'@
New-Item -ItemType Directory -Force D:\ffmpeg-build\home, D:\ffmpeg-build\tmp | Out-Null
Set-Content D:\ffmpeg-build\run.ps1 $runner
Remove-Item D:\ffmpeg-build\exit.txt -ErrorAction SilentlyContinue
$action = New-ScheduledTaskAction -Execute powershell.exe -Argument '-NoProfile -ExecutionPolicy Bypass -File D:\ffmpeg-build\run.ps1' -WorkingDirectory D:\ffmpeg-build
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Hours 4)
Register-ScheduledTask Windowsill-FFmpeg-Build -Action $action -Settings $settings -User SYSTEM -RunLevel Highest -Force
Start-ScheduledTask Windowsill-FFmpeg-Build
# In later SSH sessions:
Get-Content D:\ffmpeg-build\build.log -Tail 20
Get-Content D:\ffmpeg-build\exit.txt  # 0 means success; absent means still running
# After completion:
Unregister-ScheduledTask Windowsill-FFmpeg-Build -Confirm:$false
```

Outputs in `out/`: both stripped executables, SHA256SUMS, license texts, source
archives and the recipe, configure logs/component headers, the expanded configure
line in `buildconf.txt`, the package manifest, and each executable's DLL imports.
Pack the two executables and license material into the release bundle with `tools/bundles/pack.py`
([Native bundles](../../docs/install.md#native-bundles)); retain the other files as build evidence. For a clean rebuild, choose a new D: root with
`FFMPEG_BUILD_ROOT=/d/ffmpeg-build-clean bash /d/ffmpeg-build/build.sh`.

## Redistribution

This build is **GPL-3.0-or-later** (`--enable-gpl --enable-version3`). x264 requires
GPL; libvpl uses Apache-2.0, so this recipe explicitly chooses GPLv3 compatibility.
It never enables `--enable-nonfree`. FFmpeg runs as a separate process from the
Windowsill applications. See [FFmpeg's licensing page](https://ffmpeg.org/legal.html).

libvmaf is BSD-2-Clause-Patent (`licenses/libvmaf-LICENSE.txt`), GPL-compatible. The executables also
carry static libstdc++ (GPLv3 with the GCC Runtime Library Exception) and libwinpthread (its notice is in
`licenses/libwinpthread`; GCC's is in `licenses/gcc-libs`).

Ship `FFmpeg-COPYING.GPLv3.txt`, the `licenses/` notices, and an attribution/source
link alongside the executables. Publish the **matching** `out/sources/` contents
(including build.sh, hashes, FFmpeg, dependency sources, and MSYS2 patches/recipes)
as a companion source asset in the same Windowsill release, and link to that asset
from the binary download. Include this README there as well. Upstream links alone
are not a substitute for preserving the corresponding sources. Do not publish the
temporary Gyan fixture generator as part of this bundle. `tools/bundles/pack.py` does both: the binary zip carries
the notices and a `SOURCE.txt` that links the sources zip, uploaded beside it (`source_url` in
`tools/bundles.json`).

Upstream FFmpeg source: [ffmpeg-8.0.3.tar.xz](https://ffmpeg.org/releases/ffmpeg-8.0.3.tar.xz).
Matching dependency source URLs and their hashes are in build.sh under `SOURCES`;
they use the [MSYS2 source archive](https://repo.msys2.org/mingw/sources/).
The script copies MSYS2 notices, the x264 GPLv2 text, LAME's license, and libvpx's
license/patent notices into `out/licenses/`.
