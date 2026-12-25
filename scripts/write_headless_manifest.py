#!/usr/bin/env python3
"""Write neodesk-headless-manifest.json, the manifest NeoDesk Headless's
updater checks (src/updater/release.rs), into a release folder.

    python3 scripts/write_headless_manifest.py dist/clean --version 1.7.2 --commit <sha>

It lists every Linux package of NeoDesk Headless in the folder with its
platform, arch, format, SHA-256 and size. Desktop's files, which the same
release carries, are left out, and so is Headless's zip for Windows, which
has no updater. Any other neodesk-headless file, or one of another version,
stops the release.

It writes no checksum file: SHA256SUMS covers the whole folder, this
manifest included, and its signature is what the updater trusts. So run it
before `collect_desktop_dist.sh sums`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
from pathlib import Path

SKU = "neodesk-headless"
MANIFEST = "neodesk-headless-manifest.json"

_VERSION = r"(?P<version>\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)"
# The names packaging/headless/build-packages.sh gives the packages
PACKAGES = (
    (re.compile(rf"neodesk-headless_{_VERSION}_(?P<arch>amd64|arm64)\.deb"), "deb"),
    (re.compile(rf"neodesk-headless-{_VERSION}\.(?P<arch>x86_64|aarch64)\.rpm"), "rpm"),
    (re.compile(rf"neodesk-headless-{_VERSION}-linux-(?P<arch>x86_64|aarch64)\.tar\.gz"), "tar.gz"),
)
WINDOWS_ZIP = re.compile(rf"neodesk-headless-{_VERSION}-windows-(?P<arch>x86_64|aarch64)\.zip")
ARCHES = {"amd64": "x86_64", "arm64": "aarch64"}


def build_manifest(folder: Path, version: str, commit: str) -> dict:
    assets = []
    for item in sorted(folder.iterdir()):
        if not item.is_file() or not item.name.startswith(SKU) or item.name == MANIFEST:
            continue
        hit = next(((m, fmt) for pattern, fmt in PACKAGES if (m := pattern.fullmatch(item.name))), None)
        match = hit[0] if hit else WINDOWS_ZIP.fullmatch(item.name)
        if not match or match["version"] != version:
            raise SystemExit(f"unexpected Headless asset name: {item.name}")
        if not hit:
            continue
        data = item.read_bytes()
        assets.append({
            "name": item.name,
            "platform": "linux",
            "arch": ARCHES.get(match["arch"], match["arch"]),
            "format": hit[1],
            "sha256": hashlib.sha256(data).hexdigest(),
            "size": len(data),
        })
    if not assets:
        raise SystemExit(f"no Headless packages in {folder}")
    return {
        "schema_version": 1,
        "sku": SKU,
        # The updater compares it with the release's tag
        "version": version,
        "source_commit": commit,
        "assets": assets,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--commit", required=True)
    args = parser.parse_args()
    manifest = build_manifest(args.folder, args.version, args.commit)
    (args.folder / MANIFEST).write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"{MANIFEST}: {len(manifest['assets'])} packages, sku {SKU}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
