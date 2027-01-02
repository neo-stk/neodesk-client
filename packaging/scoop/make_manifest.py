#!/usr/bin/env python3
"""Writes the Scoop manifest neodesk.json of a NeoDesk Desktop release.

    python3 packaging/scoop/make_manifest.py --tag desktop-v1.5.0 --out scoop

The manifest lands in <out>/bucket/neodesk.json, the layout of a Scoop
bucket. It installs the release's portable Windows build (the .tar.gz of
the build folder, x64 and arm64) and adds a Start menu shortcut. The
SHA-256 comes from the release's SHA256SUMS, which must carry a good
SHA256SUMS.sig from the release key.

checkver reads the newest stable desktop-v* release from the GitHub API
(the repository also publishes support-v* releases, so "latest" alone
isn't enough), and autoupdate takes the hashes from the new release's
SHA256SUMS. Check both with Scoop's own script on Windows:

    & "$(scoop prefix scoop)\\bin\\checkver.ps1" -Dir <out>\\bucket -App neodesk -Force

Only stable releases go to a bucket. --allow-prerelease writes the manifest
of a release candidate too, to check the output; don't publish those.
"""

import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from release import DEFAULT_REPO, download, stable_release, verify_sums, write  # noqa: E402

ARCHES = {"x86_64": "64bit", "aarch64": "arm64"}


def manifest(version, tag, repo, sums):
    base = f"https://github.com/{repo}/releases/download"
    arch, auto = {}, {}
    for a, key in ARCHES.items():
        name = f"neodesk-{version}-windows-{a}.tar.gz"
        arch[key] = {"url": f"{base}/{tag}/{name}", "hash": sums[name]}
        auto[key] = {"url": f"{base}/desktop-v$version/neodesk-$version-windows-{a}.tar.gz"}
    return {
        "version": version,
        "description": "Remote desktop app for your own NeoDesk server.",
        "homepage": "https://neode.sk",
        "license": "AGPL-3.0-only",
        "notes": [
            "This NeoDesk runs from the Scoop folder without the NeoDesk service, so the computer",
            "can be reached only while NeoDesk is open. For unattended access install the MSI",
            "from https://github.com/neo-stk/neodesk-client/releases instead.",
        ],
        "architecture": arch,
        "shortcuts": [["neodesk.exe", "NeoDesk"]],
        "checkver": {
            "url": f"https://api.github.com/repos/{repo}/releases",
            "regex": '"tag_name":\\s*"desktop-v([\\d.]+)"',
        },
        "autoupdate": {
            "architecture": auto,
            "hash": {"url": f"{base}/desktop-v$version/SHA256SUMS"},
        },
    }


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--tag", required=True)
    p.add_argument("--repo", default=DEFAULT_REPO)
    p.add_argument("--out", required=True)
    p.add_argument("--download-dir", default="")
    p.add_argument("--allow-prerelease", action="store_true")
    args = p.parse_args()

    _, version = stable_release(args.tag, args.repo, args.allow_prerelease, "Scoop")
    d = args.download_dir or os.path.join(args.out, "download")
    names = [f"neodesk-{version}-windows-{a}.tar.gz" for a in ARCHES]
    download(args.tag, args.repo, d)
    sums = verify_sums(d, names)

    path = os.path.join(args.out, "bucket", "neodesk.json")
    write(path, json.dumps(manifest(version, args.tag, args.repo, sums), indent=4) + "\n")
    print(path)


if __name__ == "__main__":
    main()
