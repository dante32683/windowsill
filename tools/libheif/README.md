# Windowsill libheif

This recipe builds libheif 1.23.7 as a Windows x86-64 UCRT DLL for Flip. The
official MSYS2 libheif DLL imports all of its packaged codec backends, including
the GPL x264 and x265 encoders, so this recipe builds libheif from source with
only the required codec backends enabled.

| Format | Backend | Build mode |
| --- | --- | --- |
| HEIC / HEVC | libde265 1.1.3 | Built into `libheif.dll` |
| AVIF / AV1 decode | dav1d 1.5.4 | Built into `libheif.dll` |
| AVIF / AV1 encode | AOM 3.15.1 | Built into `libheif.dll` |

Plugin loading is disabled. There is no plugin directory or `LIBHEIF_PLUGIN_PATH`
to set. The three codec libraries remain separate DLL dependencies beside
`libheif.dll`; the build script copies their complete non-Windows import closure
into the output directory.

## Build

Run from an MSYS2 **UCRT64** shell. The MSYS2 environment must already have
`gcc`, `g++`, curl, tar, zstd, pkgconf, binutils, and coreutils.
The recipe downloads pinned, hash-checked CMake 4.2.1 and Ninja 1.13.2 packages
and their additional runtime packages into `build-tools/` under scratch. It
does not install packages into MSYS2. Downloads keep using the original curl,
so the relocated build tools cannot change its certificate configuration.
Visual Studio CMake and Ninja are not used.

```sh
JOBS=2 bash tools/libheif/build.sh
```

Run the command from the workspace root. Downloads, extracted packages, temporary files, and build outputs
stay under `target/libheif` by default. Set `LIBHEIF_BUILD_ROOT` to a dedicated scratch folder to build elsewhere. The output bundle is `out/`; `libheif.dll` and its codec/runtime DLLs are
all in the same directory. Flip resolves sibling dependencies from the selected
DLL directory, including when `FLIP_HEIF_LIBRARY` selects the DLL explicitly.

The recipe pins and SHA-256 checks each MSYS2 binary package and source package.
It extracts only the libheif upstream source archive from the MSYS2 source
package, then verifies that archive against the hash in MSYS2's PKGBUILD. The
build uses `Release` (`-O3 -DNDEBUG`), disables examples, tests, plugin loading, and every
unrequested codec, and enables exactly these CMake options:

```text
-DWITH_LIBDE265=ON -DWITH_LIBDE265_PLUGIN=OFF
-DWITH_DAV1D=ON -DWITH_DAV1D_PLUGIN=OFF
-DWITH_AOM_ENCODER=ON -DWITH_AOM_ENCODER_PLUGIN=OFF
-DWITH_AOM_DECODER=OFF
```

The script also sets every other external libheif backend to `OFF`, including
x265, x264, Kvazaar, OpenH264, SVT-AV1, rav1e, FFmpeg, JPEG, and OpenJPEG. It
checks the final PE import closure for the required codecs and rejects GPL video
codec DLL imports or an unclassified dependency. The full CMake output, package
archives, import lists, build environment, DLL hashes, license notices, and
source archives remain under the scratch build root. Keep the license notices
with redistributed DLLs, and publish `out/sources/` as the matching source download
alongside the release. Retain the build logs, import lists, and hashes as release
audit records.

The shipped bundle is pinned in [`tools/bundles.json`](../bundles.json) (bundle `libheif`, version `1.23.7-1`,
this 2026-11-12 Release build): `tools/bundles/pack.py` zipped `out/`'s DLLs, a `SHA256SUMS` by bare file name,
the notices, and a `SOURCE.txt` that links the matching `out/sources/` zip in the same release.
`apps/flip/scripts/install.ps1` fetches and verifies it through `scripts/bundles.psm1`
([Native bundles](../../docs/install.md#native-bundles)), so a machine without this build needs neither MSYS2 nor
the scratch folder.

## Pinned packages

Binary package and MSYS2 source-archive hashes are recorded in
[build.sh](build.sh). The package source archives preserve the matching
PKGBUILDs and patches. The upstream libheif tarball hash is
`f7483e818503ea6224c8863e4a56ac02c7089021a98472c811c12aa19faf2475`.

| Package | Version | Binary package SHA-256 | MSYS2 source archive SHA-256 |
| --- | --- | --- | --- |
| libheif | 1.23.7-1 | Source build; the packaged DLL was rejected | `020e879ec4708a0724d790c638eec562e5fc9740aa940bfb90099c958818583b` |
| libde265 | 1.1.3-1 | `2d722373ff26d4f281cbfa49e4518ee00aa5d9ccbba0e6cbde7cade50124e9fa` | `53afb489bf59cc6f31630cee418179394d4047d5a60be1315db523a1a357b162` |
| dav1d | 1.5.4-1 | `ccf26c6f29fd36f5692d57fd5e0fe3becec492e0b875fd5e04f47a9582eb8b37` | `dd7bdbd140996eb26e857c2cfe80d0952641c997a5826c15d5bb204571d2518e` |
| aom | 3.15.1-1 | `b0a3489bdb62585becedee834884c03eef2e23d07406d91b98888b49c1787d27` | `91b771852d87e5ee67a0d0efb16a0554481de1903c25e3da9113d1b14c5561f3` |
| libgcc | 16.2.0-6 | `80b2497f019977dd9528b1abc8621b1328a0115ab1f724047ccbb56bf323f11d` | `a901d8afb78438abcff9ed020cd9aa9431db76de1992171c2454c3c07ad289e8` |
| libstdc++ | 16.2.0-6 | `33c5e58a85a538cf843a8672991cce591f0231d66da3b66a57629712d64be17f` | `a901d8afb78438abcff9ed020cd9aa9431db76de1992171c2454c3c07ad289e8` |
| libwinpthread | 14.0.0.r598.ge3d18511f-1 | `c35d6be83d141c8cfbb61f1637dd4b53aac8f5562d766aa26d0741c40bad4e4d` | `1da3dad4f6916d0c23e8fe76c38ed79946fb32078f94047c0475229b8112a1db` |

The source-built DLL links with `-static-libgcc -static-libstdc++`. Prebuilt
codec dependencies can still require the shared runtimes, which remain in the
import closure when needed. The libgcc and libstdc++ DLLs are GCC runtime support under GPL-3.0-or-later
with the GCC Runtime Library Exception 3.1, which allows distributing them
with MIT code. They are not GPL codec backends. The
bundle includes the runtime exception and license texts. The `out/sources/`
directory retains the corresponding GCC source package as well as the codec and
libheif source packages.

CMake and Ninja binary package pins (all additional build-tool package hashes
are also in `build.sh`; these tools are not part of the shipped DLL set):

| Build tool | Version | Binary package SHA-256 |
| --- | --- | --- |
| CMake | 4.2.1-1 | `cfce07e358bf14866a8c31a75324b9385e5686003f4f5931accf273442eee8cc` |
| Ninja | 1.13.2-1 | `514685563a84a6ebddbbeee7bbafae5f3994e363c49364fc4507fabcaa049f2b` |

The library licenses are LGPL-3.0-or-later for both libheif and libde265.
Their sample programs have separate MIT licenses; that is not an MIT option
for either DLL.

## DLL licenses and size

The build writes `out/DLL-LICENSES.md` with every bundled DLL, its byte size,
license, and the exact total. `out/licenses/` contains the notices listed below.
Windows system DLLs and UCRT API-set imports are not bundled.

| DLL | Bytes | License | Notice files in `out/licenses/` |
| --- | ---: | --- | --- |
| `libheif.dll` | 3,113,130 | LGPL-3.0-or-later | `libheif-COPYING.txt` |
| `libde265-0.dll` | 964,082 | LGPL-3.0-or-later | `libde265-COPYING.txt` |
| `libdav1d-7.dll` | 1,929,830 | BSD-2-Clause | `dav1d-COPYING.txt`, `dav1d-PATENTS.txt` |
| `libaom.dll` | 9,679,990 | BSD-2-Clause | `aom-LICENSE.txt`, `aom-PATENTS.txt` |
| `libgcc_s_seh-1.dll` | 150,537 | GPL-3.0-or-later with GCC-exception-3.1 | `gcc-runtime-COPYING.RUNTIME.txt`, `gcc-runtime-COPYING3.txt` |
| `libstdc++-6.dll` | 2,659,194 | GPL-3.0-or-later with GCC-exception-3.1 | `libstdc++-COPYING.RUNTIME.txt`, `libstdc++-COPYING3.txt` |
| `libwinpthread-1.dll` | 73,308 | MIT and BSD-3-Clause | `libwinpthread-COPYING.txt` |

**Total DLL size: 18,570,071 bytes (17.71 MiB).** This is a stripped Release
libheif build with the pinned prebuilt codec DLLs, measured on 2026-11-12.
The source-built `libheif.dll` does not import shared libgcc or libstdc++;
prebuilt `libde265-0.dll` imports both, so they remain in the complete bundle.
The measured build used UCRT64 GCC 15.2.0-8, CMake 4.2.1-1, and Ninja 1.13.2-1.
The pinned prebuilt GCC runtime DLLs are 16.2.0-6.

The Release rebuild reduces libheif by 1,377,413 bytes (30.7%) and the complete
bundle by 6.9% compared with the prior Debug build. The other six pinned DLLs
are unchanged. SHA-256 of the actual files in `out/`:

| DLL | SHA-256 |
| --- | --- |
| `libaom.dll` | `13e651628932728e53ed927d49fba57fa9168ec9df7f87f56c89db602bf5f37f` |
| `libdav1d-7.dll` | `bbe67862f77c22f6f509684207b5363542e5b52c1a1faa354e12a11d072ad766` |
| `libde265-0.dll` | `2f68bea90a116aec63c6d5c5db6ef483166fdc2a09156986f23c90964c33a5d8` |
| `libgcc_s_seh-1.dll` | `791ebf66e99c7c1b4ed3666468cec45a0172b4c8942ac6c84c3e9cab3e1b5270` |
| `libheif.dll` | `c829cd3dc286265c918039323f10e74751b372e55de2703cd60dac238ae41da8` |
| `libstdc++-6.dll` | `4e4822dc4aaa99383f581dae7ab9464ae89346c5ca742f7efbcdebe20b0fe7b5` |
| `libwinpthread-1.dll` | `94a9a4e2fe27b4bc827a4b209e9deb4cc3dc34bc025df06b849144f9d4c588f8` |
