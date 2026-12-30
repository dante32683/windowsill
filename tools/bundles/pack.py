#!/usr/bin/env python3
"""Pack a native bundle's build output into the two release assets that tools/bundles.json pins.

    python tools/bundles/pack.py <name> <build-out-dir> <dest-dir> --version <version> --tag <release-tag>

<name> is a key of LAYOUTS (libheif or ffmpeg); <build-out-dir> is the `out/` folder its recipe wrote
(tools/<name>/build.sh). It writes <name>-<version>-win-x64.zip (the binaries, a SHA256SUMS of them by bare
file name, their license notices, and SOURCE.txt pointing at the source asset) and <name>-<version>-sources.zip
(the recipe's `out/sources/`, plus tools/<name>/README.md when the recipe didn't keep one there), then prints
the manifest entry to paste into tools/bundles.json. Upload both to the release (docs/install.md, Native bundles).

Zip entries are sorted and stamped with one fixed time, so packing the same files twice gives the same bytes.
"""

import argparse
import hashlib
import json
from pathlib import Path
import sys
import zipfile

ROOT = Path(__file__).resolve().parents[2]
REPO = "dante32683/windowsill"
# Any fixed date works; zip can't store times before 1980.
STAMP = (2026, 1, 1, 0, 0, 0)

# Per bundle: the binaries an app runs (hashed into SHA256SUMS and the manifest), and the other files and folders
# copied from the build output (license notices and build records), relative to `out/`.
LAYOUTS = {
    "libheif": {
        "binaries": "*.dll",
        "keep": ["DLL-LICENSES.md", "build-environment.txt", "licenses"],
        "license": "libheif and libde265 LGPL-3.0-or-later; dav1d and aom BSD-2-Clause; libgcc and libstdc++ "
        "GPL-3.0-or-later WITH GCC-exception-3.1; libwinpthread MIT AND BSD-3-Clause (DLL-LICENSES.md)",
    },
    "ffmpeg": {
        "binaries": "*.exe",
        "keep": ["FFmpeg-COPYING.GPLv3.txt", "licenses", "buildconf.txt", "toolchain-packages.txt",
                 "ffmpeg.exe.imports.txt", "ffprobe.exe.imports.txt"],
        "license": "GPL-3.0-or-later (--enable-gpl --enable-version3, no --enable-nonfree); redistributable "
        "with its notices and the matching source asset",
    },
}


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def add(archive, name, data):
    info = zipfile.ZipInfo(name, STAMP)
    info.compress_type = zipfile.ZIP_DEFLATED
    info.external_attr = 0o644 << 16
    archive.writestr(info, data)


def tree(folder, base):
    """Every file under folder, as (archive name, path), sorted."""
    return sorted((p.relative_to(base).as_posix(), p) for p in folder.rglob("*") if p.is_file())


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("name", choices=sorted(LAYOUTS))
    parser.add_argument("out", type=Path)
    parser.add_argument("dest", type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--repo", default=REPO, help="release repository as OWNER/NAME")
    args = parser.parse_args()
    layout = LAYOUTS[args.name]
    out = args.out.resolve()
    binaries = sorted(out.glob(layout["binaries"]))
    if not binaries:
        sys.exit(f"No {layout['binaries']} in {out}")
    sources = out / "sources"
    readme = ROOT / "tools" / args.name / "README.md"
    for needed in [out / k for k in layout["keep"]] + [sources, readme]:
        if not needed.exists():
            sys.exit(f"Missing {needed}")

    stem = f"{args.name}-{args.version}"
    asset, source_asset = f"{stem}-win-x64.zip", f"{stem}-sources.zip"
    base_url = f"https://github.com/{args.repo}/releases/download/{args.tag}"
    args.dest.mkdir(parents=True, exist_ok=True)

    hashes = {p.name: sha256(p) for p in binaries}
    with zipfile.ZipFile(args.dest / source_asset, "w") as archive:
        entries = tree(sources, sources)
        for name, path in entries:
            add(archive, name, path.read_bytes())
        # libheif's recipe keeps the README it ran with; ffmpeg's doesn't, so the current one goes in.
        if "README.md" not in {name for name, _ in entries}:
            add(archive, "README.md", readme.read_bytes())

    with zipfile.ZipFile(args.dest / asset, "w") as archive:
        for path in binaries:
            add(archive, path.name, path.read_bytes())
        add(archive, "SHA256SUMS", "".join(f"{h} *{n}\n" for n, h in hashes.items()))
        for keep in layout["keep"]:
            path = out / keep
            entries = tree(path, out) if path.is_dir() else [(keep, path)]
            for name, file in entries:
                add(archive, name, file.read_bytes())
        add(archive, "SOURCE.txt", (
            f"{args.name} {args.version} for windowsill, built by tools/{args.name}/build.sh in "
            f"https://github.com/{args.repo}.\nCorresponding source (the sources, recipe, patches, and hashes): "
            f"{base_url}/{source_asset}\n"))

    entry = {
        "version": args.version,
        "recipe": f"tools/{args.name}/build.sh",
        "license": layout["license"],
        "tag": args.tag,
        "asset": asset,
        "url": f"{base_url}/{asset}",
        "sha256": sha256(args.dest / asset),
        "source_asset": source_asset,
        "source_url": f"{base_url}/{source_asset}",
        "source_sha256": sha256(args.dest / source_asset),
        "files": hashes,
    }
    print(json.dumps({args.name: entry}, indent=2))


if __name__ == "__main__":
    main()
