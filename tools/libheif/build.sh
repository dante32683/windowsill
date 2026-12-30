#!/usr/bin/env bash
# Run in MSYS2 UCRT64. Downloads, extracted dependencies, builds, and outputs stay in the build folder.
set -euo pipefail

[[ ${MSYSTEM:-} == UCRT64 ]] || { echo 'Use the MSYS2 UCRT64 environment.' >&2; exit 1; }

root=$(realpath -m "${LIBHEIF_BUILD_ROOT:-$PWD/target/libheif}")

mkdir -p "$root"/{downloads,deps,tmp,source,build,build-tools,out/sources}
export TMPDIR="$root/tmp" TEMP="$root/tmp" TMP="$root/tmp"
jobs=${JOBS:-2}
[[ $jobs =~ ^[1-9][0-9]*$ ]] || { echo 'JOBS must be a positive integer.' >&2; exit 1; }

for tool in curl tar zstd sha256sum gcc g++ pkgconf objdump strip; do
    command -v "$tool" >/dev/null || { echo "Missing MSYS2 UCRT64 build tool: $tool" >&2; exit 1; }
done
[[ $(gcc -dumpmachine) == x86_64-w64-mingw32 ]] || {
    echo 'Use the x86-64 UCRT64 GCC toolchain.' >&2
    exit 1
}

download_tool=$(command -v curl)
fetch() {
    local url=$1 hash=$2 dest="$root/downloads/${1##*/}"
    if [[ ! -f $dest ]]; then
        "$download_tool" --fail --location --retry 3 "$url" -o "$dest.part"
        mv "$dest.part" "$dest"
    fi
    printf '%s  %s\n' "$hash" "$dest" | sha256sum --check
}

# Build tools and their additional runtime dependencies stay in scratch. Hashes
# come from the MSYS2 repository database; none of these tools ships with Flip.
while read -r name version hash; do
    file="mingw-w64-ucrt-x86_64-$name-$version-any.pkg.tar.zst"
    fetch "https://repo.msys2.org/mingw/ucrt64/$file" "$hash"
    tar -xf "$root/downloads/$file" -C "$root/build-tools" ucrt64
done <<'BUILD_TOOLS'
cppdap 1.65-1 8824b4c5b0e35a514df34b5e5b447d49b2a052d9e3e9584fdff704ea3ce04b0b
c-ares 1.34.6-1 4e0f6ca5a815959598ce1a3ee3a154edad3087a5aa3185efc0dc72b1605f7f12
brotli 1.2.0-1 9cc89665496ea504751476eafba15c71c554aaf3004babc2004f7c07ffd60514
libunistring 1.3-1 cdfaf9b6f0be8801f179ad951e9804f8943997e2ec3ffd45b594037d46248485
libidn2 2.3.8-4 d5f4b5e9d99ff7b2a986d1dc0c73da2bcd93ba68462be7b1debbd6ef76371f57
libpsl 0.21.5-3 d96e0bb50ac3f8b6e44a39ea8de8d186f7b08f6938b0676eb69a7ba1f127bcf4
libtasn1 4.20.0-1 70e001ad48eaeb210e6db13a8176a4e4dbb0c726780568d707fc905e0c65df46
p11-kit 0.25.10-1 2db79ca97d3ca8feec276dae2b7d3a6c5470bd1f22e5dec2107d67a53b542bc6
ca-certificates 20250419-1 9abb53d5d8fdc4f4fb6ff34a36fb62e1c9f52a714da1a1234fa0ebc7b575a5f1
libssh2 1.11.1-1 1a934e55c58309af1926b732424906f2a032d5206f79721116be0701beb25879
nghttp2 1.68.0-1 9c99c580a25b821bc0fa027c3152eb62ec57adfeb58f12ac2162a24e7bb00238
nettle 3.10.2-1 327faada434bf35a8201d750e806d5232fef62a21467c5822d6340ee7bcdfe2d
gnutls 3.8.11-1 1c0e33b324c535e2a895c8042eb21ae88ef1acd5671e3077d4a68aa44795edaf
ngtcp2 1.18.0-1 89e3464b489217186a77c99c8b8dfef556ce0187a0c2e0b171a805ced1d6f357
nghttp3 1.13.1-1 4e7aaad736bf2ae50f6f8038d88b79992a84255251c2fbd8ece5db4b2b541a24
curl 8.17.0-1 59b0f5ac85f2478a756c5ff3a55ea3608995b29be26733609ff4fc6b85a3fde7
jsoncpp 1.9.6-3 e9184189ff2d81f1947a3d890213e5eb27fc6ac71f0661a3debaf374838101c8
libb2 0.98.1-3 dfb554635119d3c46adb00c9d0c589bb38d1cb0781b10ecf31de07ce388bd0c0
lz4 1.10.0-1 00a807df81a4b7e82445178b8625962ed592cf1f0a08a8e04c8b9338c4362638
libarchive 3.8.4-1 702e8ed9fa639f9c1d3c758638922922436d1398d7a17d4c6a0949004507901e
libuv 1.51.0-1 b1d44e3c2819f6a3cc48ecd2367aac7932fe3edcaa620d0f3244edd7d620cd0f
ninja 1.13.2-1 514685563a84a6ebddbbeee7bbafae5f3994e363c49364fc4507fabcaa049f2b
rhash 1.4.6-1 56f4a05b85f066795f2c8d6a4d822bf4b25a8dbf9f4c5b1bb2f7e10f812ad73e
cmake 4.2.1-1 cfce07e358bf14866a8c31a75324b9385e5686003f4f5931accf273442eee8cc
BUILD_TOOLS
export PATH="$root/build-tools/ucrt64/bin:$PATH"
cmake --version
ninja --version

# The official MSYS2 libheif DLL imports every packaged codec, including x264/x265.
# Build libheif from source and link only the three allowed codec packages.
while read -r name version hash; do
    file="mingw-w64-ucrt-x86_64-$name-$version-any.pkg.tar.zst"
    fetch "https://repo.msys2.org/mingw/ucrt64/$file" "$hash"
    tar -xf "$root/downloads/$file" -C "$root/deps" ucrt64
done <<'PACKAGES'
libde265 1.1.3-1 2d722373ff26d4f281cbfa49e4518ee00aa5d9ccbba0e6cbde7cade50124e9fa
dav1d 1.5.4-1 ccf26c6f29fd36f5692d57fd5e0fe3becec492e0b875fd5e04f47a9582eb8b37
aom 3.15.1-1 b0a3489bdb62585becedee834884c03eef2e23d07406d91b98888b49c1787d27
libgcc 16.2.0-6 80b2497f019977dd9528b1abc8621b1328a0115ab1f724047ccbb56bf323f11d
libstdc++ 16.2.0-6 33c5e58a85a538cf843a8672991cce591f0231d66da3b66a57629712d64be17f
libwinpthread 14.0.0.r598.ge3d18511f-1 c35d6be83d141c8cfbb61f1637dd4b53aac8f5562d766aa26d0741c40bad4e4d
PACKAGES

# Preserve exact MSYS2 source packages, including their PKGBUILDs and patches.
while read -r file hash; do
    fetch "https://repo.msys2.org/mingw/sources/$file" "$hash"
    cp "$root/downloads/$file" "$root/out/sources/"
done <<'SOURCES'
mingw-w64-libheif-1.23.7-1.src.tar.zst 020e879ec4708a0724d790c638eec562e5fc9740aa940bfb90099c958818583b
mingw-w64-libde265-1.1.3-1.src.tar.zst 53afb489bf59cc6f31630cee418179394d4047d5a60be1315db523a1a357b162
mingw-w64-dav1d-1.5.4-1.src.tar.zst dd7bdbd140996eb26e857c2cfe80d0952641c997a5826c15d5bb204571d2518e
mingw-w64-aom-3.15.1-1.src.tar.zst 91b771852d87e5ee67a0d0efb16a0554481de1903c25e3da9113d1b14c5561f3
mingw-w64-gcc-16.2.0-6.src.tar.zst a901d8afb78438abcff9ed020cd9aa9431db76de1992171c2454c3c07ad289e8
mingw-w64-winpthreads-14.0.0.r598.ge3d18511f-1.src.tar.zst 1da3dad4f6916d0c23e8fe76c38ed79946fb32078f94047c0475229b8112a1db
SOURCES
cp "$(realpath "$0")" "$root/out/sources/build.sh"
cp "$(dirname "$(realpath "$0")")/README.md" "$root/out/sources/README.md"

source_archive="$root/source/libheif-1.23.7.tar.gz"
tar -xOf "$root/downloads/mingw-w64-libheif-1.23.7-1.src.tar.zst" \
    mingw-w64-libheif/libheif-1.23.7.tar.gz > "$source_archive"
printf '%s  %s\n' \
    f7483e818503ea6224c8863e4a56ac02c7089021a98472c811c12aa19faf2475 \
    "$source_archive" | sha256sum --check
tar -xf "$source_archive" -C "$root/source"
cp "$source_archive" "$root/out/sources/"
source="$root/source/libheif-1.23.7"
deps="$root/deps/ucrt64"
# Native Windows pkgconf/CMake read these paths without a Bash conversion layer.
deps_native=$(cygpath -m "$deps")

# Relocate package prefixes for pkgconf and CMake.
for pc in libde265 dav1d aom; do
    file="$deps/lib/pkgconfig/$pc.pc"
    [[ -f $file ]] || { echo "Missing pinned pkg-config file: $file" >&2; exit 1; }
    sed -i "s|^prefix=/ucrt64$|prefix=$deps_native|" "$file"
done
export PKG_CONFIG_LIBDIR="$deps_native/lib/pkgconfig"
unset PKG_CONFIG_PATH

cmake -S "$source" -B "$root/build" -GNinja \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_SHARED_LINKER_FLAGS="-static-libgcc -static-libstdc++" \
    -DCMAKE_INSTALL_PREFIX="$root/stage" \
    -DCMAKE_PREFIX_PATH="$deps_native" \
    -DBUILD_SHARED_LIBS=ON \
    -DBUILD_TESTING=OFF -DBUILD_DEVELOPMENT_TOOLS=OFF -DBUILD_DOCUMENTATION=OFF \
    -DWITH_EXAMPLES=OFF -DWITH_EXAMPLE_HEIF_THUMB=OFF \
    -DWITH_EXAMPLE_HEIF_VIEW=OFF -DWITH_GDK_PIXBUF=OFF \
    -DENABLE_PLUGIN_LOADING=OFF \
    -DWITH_LIBDE265=ON -DWITH_LIBDE265_PLUGIN=OFF \
    -DWITH_DAV1D=ON -DWITH_DAV1D_PLUGIN=OFF \
    -DWITH_AOM_ENCODER=ON -DWITH_AOM_ENCODER_PLUGIN=OFF \
    -DWITH_AOM_DECODER=OFF \
    -DWITH_X265=OFF -DWITH_KVAZAAR=OFF -DWITH_UVG266=OFF \
    -DWITH_VVDEC=OFF -DWITH_VVENC=OFF \
    -DWITH_X264=OFF -DWITH_OpenH264_DECODER=OFF \
    -DWITH_SvtEnc=OFF -DWITH_RAV1E=OFF \
    -DWITH_JPEG_DECODER=OFF -DWITH_JPEG_ENCODER=OFF \
    -DWITH_OpenJPEG_DECODER=OFF -DWITH_OpenJPEG_ENCODER=OFF \
    -DWITH_FFMPEG_DECODER=OFF -DWITH_OPENJPH_ENCODER=OFF \
    -DWITH_UNCOMPRESSED_CODEC=OFF -DWITH_WEBCODECS=OFF -DWITH_LIBSHARPYUV=OFF \
    -DWITH_HEADER_COMPRESSION=OFF \
    2>&1 | tee "$root/build-configure.log"
cmake --build "$root/build" --parallel "$jobs" 2>&1 | tee "$root/build.log"

libheif_dll=$(find "$root/build" -type f -name libheif.dll -print -quit)
[[ -n $libheif_dll ]] || { echo 'The source build did not produce libheif.dll.' >&2; exit 1; }
cp "$libheif_dll" "$root/out/libheif.dll"
strip --strip-unneeded "$root/out/libheif.dll"

# Copy the complete non-system PE import closure beside libheif.dll. Unknown DLLs
# fail closed so new dependencies cannot ship without a reviewed license entry.
is_system_dll() {
    local lower=${1,,}
    [[ $lower == api-ms-win-*.dll || $lower == ext-ms-win-*.dll ]] && return 0
    case "$lower" in
        kernel32.dll|ntdll.dll|ucrtbase.dll|msvcrt.dll|advapi32.dll|bcrypt.dll|bcryptprimitives.dll|combase.dll|gdi32.dll|ole32.dll|oleaut32.dll|rpcrt4.dll|user32.dll|version.dll|ws2_32.dll) return 0 ;;
        *) return 1 ;;
    esac
}

declare -A visited=()
queue=("$root/out/libheif.dll")
visited[libheif.dll]=1
mkdir -p "$root/out/imports"
for ((index = 0; index < ${#queue[@]}; index++)); do
    dll=${queue[index]}
    name=${dll##*/}
    imports="$root/out/imports/$name.txt"
    objdump -p "$dll" | sed -n 's/.*DLL Name: //p' | sort -fu > "$imports"
    while IFS= read -r dependency; do
        [[ -n $dependency ]] || continue
        if is_system_dll "$dependency"; then continue; fi
        source_dll=$(find "$deps/bin" -maxdepth 1 -type f -iname "$dependency" -print -quit)
        [[ -n $source_dll ]] || {
            echo "Unresolved non-system DLL import from $name: $dependency" >&2
            exit 1
        }
        dependency_name=${source_dll##*/}
        if [[ ! -f $root/out/$dependency_name ]]; then
            cp "$source_dll" "$root/out/$dependency_name"
        fi
        if [[ -z ${visited[$dependency_name]+present} ]]; then
            visited[$dependency_name]=1
            queue+=("$root/out/$dependency_name")
        fi
    done < "$imports"
done

for required in libde265-0.dll libdav1d-7.dll libaom.dll; do
    grep -Fiqx "$required" "$root/out/imports/libheif.dll.txt" || {
        echo "libheif.dll does not import required codec $required." >&2
        exit 1
    }
done
if grep -Eiq '(lib)?(x264|x265|kvazaar|openh264|svtav1|rav1e)[^[:space:]]*\.dll' \
    "$root"/out/imports/*.txt; then
    echo 'A disallowed GPL or unrequested codec DLL entered the dependency closure.' >&2
    exit 1
fi

mkdir -p "$root/out/licenses"
cp "$source/COPYING" "$root/out/licenses/libheif-COPYING.txt"
cp "$source/examples/COPYING" "$root/out/licenses/libheif-examples-COPYING.txt"
cp "$deps/share/licenses/libde265/COPYING" "$root/out/licenses/libde265-COPYING.txt"
cp "$deps/share/licenses/dav1d/COPYING" "$root/out/licenses/dav1d-COPYING.txt"
cp "$deps/share/licenses/dav1d/PATENTS" "$root/out/licenses/dav1d-PATENTS.txt"
cp "$deps/share/licenses/aom/LICENSE" "$root/out/licenses/aom-LICENSE.txt"
cp "$deps/share/licenses/aom/PATENTS" "$root/out/licenses/aom-PATENTS.txt"
cp "$deps/share/licenses/libgcc/COPYING.RUNTIME" "$root/out/licenses/gcc-runtime-COPYING.RUNTIME.txt"
cp "$deps/share/licenses/libgcc/COPYING3" "$root/out/licenses/gcc-runtime-COPYING3.txt"
cp "$deps/share/licenses/libstdc++/COPYING.RUNTIME" "$root/out/licenses/libstdc++-COPYING.RUNTIME.txt"
cp "$deps/share/licenses/libstdc++/COPYING3" "$root/out/licenses/libstdc++-COPYING3.txt"
cp "$deps/share/licenses/libwinpthread/COPYING" "$root/out/licenses/libwinpthread-COPYING.txt"

license_for() {
    case "${1,,}" in
        libheif.dll) echo 'LGPL-3.0-or-later' ;;
        libde265-0.dll) echo 'LGPL-3.0-or-later' ;;
        libdav1d-7.dll|libaom.dll) echo 'BSD-2-Clause' ;;
        libgcc_s_seh-1.dll|libstdc++-6.dll) echo 'GPL-3.0-or-later WITH GCC-exception-3.1' ;;
        libwinpthread-1.dll) echo 'MIT AND BSD-3-Clause' ;;
        *) return 1 ;;
    esac
}

manifest="$root/out/DLL-LICENSES.md"
total=0
{
    echo '# DLL license inventory'
    echo
    echo '| DLL | Bytes | License |'
    echo '| --- | ---: | --- |'
    while IFS= read -r dll; do
        name=${dll##*/}
        license=$(license_for "$name") || { echo "No reviewed license entry for $name." >&2; exit 1; }
        bytes=$(wc -c < "$dll" | tr -d '[:space:]')
        total=$((total + bytes))
        printf '| `%s` | %s | %s |\n' "$name" "$bytes" "$license"
    done < <(find "$root/out" -maxdepth 1 -type f -iname '*.dll' -print | sort -f)
    echo
    printf '**Total DLL size: %s bytes.**\n' "$total"
    echo
    echo 'Windows system DLLs and UCRT API-set imports are not bundled.'
} > "$manifest"

{
    echo 'Build: libheif 1.23.7, Release, static GCC runtime linkage, plugin loading off.'
    echo 'Backends: libde265 HEVC decode, dav1d AV1 decode, and AOM AV1 encode.'
    echo 'GCC target: '"$(gcc -dumpmachine)"
    gcc --version | head -1
    cmake --version | head -1
    ninja --version
    pkgconf --version
    pacman -Q mingw-w64-ucrt-x86_64-gcc mingw-w64-ucrt-x86_64-cmake \
        mingw-w64-ucrt-x86_64-ninja mingw-w64-ucrt-x86_64-pkgconf 2>/dev/null || true
} > "$root/out/build-environment.txt"

sha256sum "$root/out"/*.dll > "$root/out/SHA256SUMS"
find "$root/out/sources" -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum \
    > "$root/out/sources/SHA256SUMS"
echo "Build complete: $root/out/libheif.dll"
echo "See $manifest for imports, per-DLL licenses, and total DLL bytes."
