#!/usr/bin/env bash
# Run in MSYS2 UCRT64. All downloads, dependencies, temp files, and builds stay on D:.
set -euo pipefail
[[ ${MSYSTEM:-} == UCRT64 ]] || { echo 'Use the MSYS2 UCRT64 environment.' >&2; exit 1; }
root=${FFMPEG_BUILD_ROOT:-/d/ffmpeg-build}
[[ $root == /d/* ]] || { echo 'FFMPEG_BUILD_ROOT must be on D:.' >&2; exit 1; }
mkdir -p "$root"/{downloads,deps,tmp,out,build}
export TMPDIR="$root/tmp" TEMP="$root/tmp" TMP="$root/tmp"
jobs=${JOBS:-8}
version=8.0.3

fetch() {
    local url=$1 hash=$2 dest="$root/downloads/${1##*/}"
    if [[ ! -f $dest ]]; then
        curl --fail --location --retry 3 "$url" -o "$dest.part"
        mv "$dest.part" "$dest"
    fi
    echo "$hash  $dest" | sha256sum --check --status
}

# Pinned MSYS2 UCRT64 static libraries and vendor headers. Extract locally rather
# than depending on whichever codec packages happen to be installed globally.
# Keep downloads: MSYS2 mirrors may eventually retire old package revisions.
while read -r package hash; do
    file="mingw-w64-ucrt-x86_64-$package-any.pkg.tar.zst"
    fetch "https://repo.msys2.org/mingw/ucrt64/$file" "$hash"
    tar -xf "$root/downloads/$file" -C "$root/deps" ucrt64
done <<'PACKAGES'
libx264-0.165.r3222.b35605a-2 498d41dec4dafbf886fc4e554f94c70e2f63d7a088df5853a181a332df164c92
lame-3.100-3 6bc4bf7d2f39a941a695b228818a8c846a53c43c20117e0707e08977b0dd0da9
opus-1.5.2-1 20cf54f8348239133c0d0737386d75c4ac9216f1155ff1f835ea77e947e7e2ca
dav1d-1.5.2-1 965a1f82fbb0ac5c2696b043f0754769909581167af9a52731763a4bc84a5899
libvpx-1.15.2-1 d5475385a552231e7692c6225b51f368d0676388fd80cea8554bd07df98b2744
libvpl-2.15.0-1 5702f55759d0072dbab648f86159c17fdbfd1d5f73cf7f9316fc642f61b47b07
amf-headers-1.4.36.0-1 d23c1df34ca8c63c73bbda89c97f14ab8302dabd66fed122ba14a99161e88efc
ffnvcodec-headers-13.0.19.0-1 e0bc995b1be487c6288b4d780d3c7e5325d476c8a6c4932ee0210f9177c3f493
zlib-1.3.1-1 b0288e983af4d3f949976f4f226249eb20119f7b1bfd3d1beee943b2baca28fb
PACKAGES

fetch "https://ffmpeg.org/releases/ffmpeg-$version.tar.xz" \
    6136812ea6d4e68bdba27e33c2a94382711cdf4f8602ffef056ff792bd6f9818
[[ -d $root/ffmpeg-$version ]] || tar -xf "$root/downloads/ffmpeg-$version.tar.xz" -C "$root"
deps="$root/deps/ucrt64"
export PKG_CONFIG_LIBDIR="$deps/lib/pkgconfig"
unset PKG_CONFIG_PATH
# Relocate the packages' /ucrt64 prefixes to our private extraction directory.
export PKG_CONFIG='pkg-config --define-prefix'
# Preserve complete matching dependency sources (including MSYS2 patches and
# PKGBUILDs) for redistribution. No compilation is needed for these archives.
mkdir -p "$root/out/sources"
while read -r package hash; do
    file="mingw-w64-$package.src.tar.zst"
    fetch "https://repo.msys2.org/mingw/sources/$file" "$hash"
    cp "$root/downloads/$file" "$root/out/sources/"
done <<'SOURCES'
x264-0.165.r3222.b35605a-2 e40be604f1961138c1eed85f47c7a40977960f5e49cdf5fb6d22fab6646552e5
lame-3.100-3 dfd51143ea25aa0b67f5d355127b8a89a27379b1b128f0b2f9eed7c3327656ab
opus-1.5.2-1 118a0f6bdf6f9add1f36d0d4cd30fe2c28913d8c72f856c509ee16d3455b4e02
dav1d-1.5.2-1 a573b2e5087d41d05bc8ae5cf6311c54bead40d5664781bd9553e823a0986d04
libvpx-1.15.2-1 c2b06363774def22520c58d3dab29476cb2fe81e94c001ead887e51dd91f815d
libvpl-2.15.0-1 4c7f26c869ef86b5c2955e5de4b3a8ba1911c7ed2fed61edde5aaf93c828c85e
amf-headers-1.4.36.0-1 b80ca860dce6f501ff1fd197627103db24466403e3f3bb29abeb97d47b9ca5ee
ffnvcodec-headers-13.0.19.0-1 bbfe8b4bab915e862b6ea6f8a5a43e9d6a95348fc5a4efc71ffece5b349673ee
zlib-1.3.1-1 9f274086ee2aa74e449908443f5e225855a4fe20f2abddadb4d18c0194c1ceff
vmaf-3.2.1-1 104c1428ff793584b23f7c649b87b01c41d0e6abff7303ef18610116d1da03d1
SOURCES
# libvmaf is built here, from the source in the MSYS2 vmaf 3.2.1-1 source package, because MSYS2's binary
# package has no built-in models: it was built without xxd, and `libvmaf=model=version=vmaf_v0.6.1` then
# fails with "no such built-in model". meson, ninja, and xxd are extracted privately like the libraries above,
# so the MSYS2 install is untouched (MSYS2's own meson is built for a newer python than the installed one).
tools="$root/tools"
mkdir -p "$tools"
while read -r file hash url members; do
    fetch "$url/$file" "$hash"
    tar -xf "$root/downloads/$file" -C "$tools" $members
done <<'TOOLS'
mingw-w64-ucrt-x86_64-meson-1.12.1-2-any.pkg.tar.zst 4a822c2a247cb98e915f5e926c2a2df73a97d9fa346fe427eaffc23943c71552 https://repo.msys2.org/mingw/ucrt64 ucrt64
mingw-w64-ucrt-x86_64-ninja-1.13.2-1-any.pkg.tar.zst 514685563a84a6ebddbbeee7bbafae5f3994e363c49364fc4507fabcaa049f2b https://repo.msys2.org/mingw/ucrt64 ucrt64
vim-9.2.1252-2-x86_64.pkg.tar.zst 160c5c13240ba3c2c024e83bd5790ccc0b9777462b563ecc5206a3bfdd77af6e https://repo.msys2.org/msys/x86_64 usr/bin/xxd.exe
TOOLS
vmaf_version=3.2.1
vmaf_source="$root/vmaf-$vmaf_version"
if [[ ! -f $root/vmaf-$vmaf_version.installed ]]; then
    # The upstream tarball nested in the source package; its hash is the one in MSYS2's PKGBUILD.
    tar -xOf "$root/out/sources/mingw-w64-vmaf-$vmaf_version-1.src.tar.zst" \
        "mingw-w64-vmaf/vmaf-$vmaf_version.tar.gz" > "$root/downloads/vmaf-$vmaf_version.tar.gz"
    echo "5df7386911bc15fd1ca783132528748d219768ae4fc5f8e0b61184f041648092  $root/downloads/vmaf-$vmaf_version.tar.gz" \
        | sha256sum --check --status
    rm -rf "$vmaf_source" "${root:?}/vmaf-build"
    tar -xzf "$root/downloads/vmaf-$vmaf_version.tar.gz" -C "$root"
    # Remove the model-less MSYS2 binary package's files, if an earlier run extracted them.
    rm -rf "${deps:?}"/lib/libvmaf* "${deps:?}"/bin/libvmaf.dll "${deps:?}"/bin/vmaf.exe "${deps:?}"/include/libvmaf \
        "$deps"/lib/pkgconfig/libvmaf.pc "$deps"/share/licenses/vmaf
    (
        export PATH="$tools/ucrt64/bin:$tools/usr/bin:$PATH"
        export PYTHONPATH
        PYTHONPATH=$(cygpath -m "$(echo "$tools"/ucrt64/lib/python3.*/site-packages)")
        meson() { python -m mesonbuild.mesonmain "$@"; }
        meson setup "$(cygpath -m "$root/vmaf-build")" "$(cygpath -m "$vmaf_source/libvmaf")" \
            --prefix="$(cygpath -m "$deps")" --libdir=lib --buildtype=release --default-library=static \
            --wrap-mode=nodownload -Dbuilt_in_models=true -Denable_tests=false -Denable_docs=false \
            -Denable_tools=false
        meson compile -C "$(cygpath -m "$root/vmaf-build")" -j"$jobs"
        meson install -C "$(cygpath -m "$root/vmaf-build")"
    )
    # A build without xxd would silently drop the built-in models; fail now instead of at the first score.
    grep -q 'VMAF_BUILT_IN_MODELS 1' "$root/vmaf-build/src/config.h" || { echo 'libvmaf has no built-in models.' >&2; exit 1; }
    touch "$root/vmaf-$vmaf_version.installed"
fi
mkdir -p "$root/out/licenses"
cp "$vmaf_source/LICENSE" "$root/out/licenses/libvmaf-LICENSE.txt"
cp "$root/downloads/ffmpeg-$version.tar.xz" "$root/out/sources/"
cp "$(realpath "$0")" "$root/out/sources/build.sh"
(cd "$root/out/sources"; sha256sum ./*.tar.* ./build.sh > SHA256SUMS)
cd "$root/build"

# Flip encoders, including WebM and text subtitles; Peep adds rawvideo output.
# The HEVC and AV1 hardware encoders are for Flip's "Smallest" preset (no software HEVC or AV1 encoder).
# pcm_s32le feeds the audio hash that verifies "no loss" audio.
encoders=libx264,h264_nvenc,h264_qsv,h264_amf,libvpx_vp9,libmp3lame,libopus,aac,flac,pcm_s24le,movtext,srt,webvtt,rawvideo
encoders+=,hevc_nvenc,av1_nvenc,hevc_qsv,av1_qsv,hevc_amf,av1_amf,pcm_s32le
# wrapped_avframe is what `-f null` selects to take the frames a `-lavfi libvmaf` run produces; without it
# ffmpeg stops with "Default encoder for format null ... is probably disabled" before scoring anything.
encoders+=,wrapped_avframe
# Peep's video/audio set, plus Flip's accepted MOV codecs, cover art, and text
# subtitle inputs. wrapped_avframe carries Flip's lavfi probe frames. PCM covers
# integer/float, endian, planar, and container forms.
decoders=h264,hevc,libdav1d,vp8,vp9,mpeg4,prores,aac,aac_latm,mp3,vorbis,opus,flac,alac,ac3,eac3,dnxhd,mjpeg,png,ass,ssa,subrip,srt,webvtt,movtext,text,wrapped_avframe
decoders+=,pcm_alaw,pcm_mulaw,pcm_bluray,pcm_dvd,pcm_f16le,pcm_f24le,pcm_f32be,pcm_f32le,pcm_f64be,pcm_f64le,pcm_lxf,pcm_s16be,pcm_s16be_planar,pcm_s16le,pcm_s16le_planar,pcm_s24be,pcm_s24daud,pcm_s24le,pcm_s24le_planar,pcm_s32be,pcm_s32le,pcm_s32le_planar,pcm_s64be,pcm_s64le,pcm_s8,pcm_s8_planar,pcm_sga,pcm_u16be,pcm_u16le,pcm_u24be,pcm_u24le,pcm_u32be,pcm_u32le,pcm_u8,pcm_vidc
# Flip output containers (ipod is .m4a), null for its hardware probe; rawvideo
# for Peep. Input aliases: mov includes MP4/M4A, matroska includes MKV/WebM.
muxers=mp4,mov,ipod,matroska,webm,mp3,wav,flac,opus,null,rawvideo
# hash and framehash verify "no loss" audio and remuxes (design.md, The ffmpeg build).
muxers+=,hash,framehash
demuxers=mov,matroska,avi,mpegts,flv,ogg,wav,flac,mp3,aac
# Trim joins the pieces of a smart cut with `-f concat` (crates/trim-win/src/ffmpeg.rs, `join`).
demuxers+=,concat
# Parsers needed for stream discovery in both apps and copy/remux paths.
parsers=h264,hevc,av1,vp8,vp9,mpeg4video,aac,aac_latm,mpegaudio,opus,vorbis,flac,ac3,dnxhd,mjpeg,png
# Flip: automatic muxer bitstream conversions, including AAC ADTS -> MP4,
# H.264/HEVC header extraction, VP9 framing, and copied PGS in Matroska.
bsfs=aac_adtstoasc,extract_extradata,h264_mp4toannexb,hevc_mp4toannexb,vp9_superframe,pgs_frame_merge
# Flip: pad, scale, setsar, color (hardware probe), rotation, and implicit audio
# format conversion. Peep: scale/format. Buffer endpoints are selected by FFmpeg.
filters=pad,scale,setsar,color,format,aformat,aresample,null,anull,transpose,hflip,vflip
# libvmaf scores a video candidate against its source; setpts and fps align the two inputs and cap sharing at 30 fps.
filters+=,libvmaf,setpts,fps,testsrc2,noise,trim
# testsrc2/noise generate calibration; trim bounds VMAF frame sync to each sample window.

# libvmaf carries libsvm's C++, so -static and -static-libstdc++ (with -lstdc++) keep libstdc++ and libwinpthread
# out of the import list (design.md, The ffmpeg build); the checks below fail the build if they appear.
../ffmpeg-$version/configure \
    --prefix="$root/install" --target-os=mingw32 --arch=x86_64 --cpu=x86-64 \
    --disable-everything --disable-autodetect --disable-shared --enable-static \
    --disable-debug --disable-doc --disable-network --disable-devices \
    --disable-ffplay --enable-ffmpeg --enable-ffprobe \
    --enable-gpl --enable-version3 \
    --enable-libx264 --enable-libmp3lame --enable-libopus --enable-libdav1d --enable-libvmaf \
    --enable-libvpx --enable-libvpl --enable-ffnvcodec --enable-nvenc --enable-amf \
    --enable-d3d11va --enable-dxva2 --enable-zlib \
    --pkg-config-flags=--static \
    --extra-cflags="-I$deps/include" \
    --extra-ldflags="-L$deps/lib -static -static-libgcc -static-libstdc++" \
    --extra-libs=-lstdc++ \
    --enable-encoder="$encoders" --enable-decoder="$decoders" \
    --enable-muxer="$muxers" --enable-demuxer="$demuxers" \
    --enable-parser="$parsers" --enable-bsf="$bsfs" \
    --enable-filter="$filters" \
    --enable-indev=lavfi --enable-protocol=file,pipe
# lavfi is an in-process source for Flip's hardware probe, not a capture device.
# file is for Flip, and pipe is for Flip progress and Peep raw frames. No network.
# make doesn't relink when only a static dependency (such as libvmaf) changed, so always relink.
rm -f ffmpeg.exe ffmpeg_g.exe ffprobe.exe ffprobe_g.exe
make -j"$jobs"
cp ffmpeg.exe ffprobe.exe "$root/out/"
strip "$root/out/ffmpeg.exe" "$root/out/ffprobe.exe"
cp config.h config_components.h ffbuild/config.log "$root/out/"
"$root/out/ffmpeg.exe" -hide_banner -buildconf > "$root/out/buildconf.txt" 2>&1
pacman -Q > "$root/out/toolchain-packages.txt"
cp "$root/ffmpeg-$version/COPYING.GPLv3" "$root/out/FFmpeg-COPYING.GPLv3.txt"
mkdir -p "$root/out/licenses"
cp -r "$deps/share/licenses/." "$root/out/licenses/"
# The executables carry static libstdc++ and libwinpthread (libvmaf's C++ part), so ship their notices too.
mkdir -p "$root/out/licenses/gcc-libs" "$root/out/licenses/libwinpthread"
cp -r /ucrt64/share/licenses/gcc-libs/. "$root/out/licenses/gcc-libs/"
cp -r /ucrt64/share/licenses/libwinpthread/. "$root/out/licenses/libwinpthread/"
# These three MSYS2 library packages keep their license texts in source only.
cp "$root/ffmpeg-$version/COPYING.GPLv2" "$root/out/licenses/x264-GPLv2.txt"
tar -xOf "$root/out/sources/mingw-w64-lame-3.100-3.src.tar.zst" \
    mingw-w64-lame/lame-3.100.tar.gz | tar -xzOf - lame-3.100/COPYING \
    > "$root/out/licenses/LAME-COPYING.txt"
for notice in LICENSE PATENTS; do
    tar -xOf "$root/out/sources/mingw-w64-libvpx-1.15.2-1.src.tar.zst" \
        mingw-w64-libvpx/libvpx-1.15.2.tar.gz | tar -xzOf - "libvpx-1.15.2/$notice" \
        > "$root/out/licenses/libvpx-$notice.txt"
done
for exe in "$root/out/ffmpeg.exe" "$root/out/ffprobe.exe"; do
    objdump -p "$exe" | sed -n 's/.*DLL Name: //p' > "$exe.imports.txt"
    if grep -qiE 'libstdc|libwinpthread|libgcc' "$exe.imports.txt"; then
        echo "$exe imports a GCC runtime DLL; link it statically." >&2
        exit 1
    fi
done
sha256sum "$root/out/ffmpeg.exe" "$root/out/ffprobe.exe" > "$root/out/SHA256SUMS"
echo 'Build complete. See out/ for executables, licenses, imports, and configuration.'
