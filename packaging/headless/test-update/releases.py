#!/usr/bin/env python3
"""Writes the fake releases of build.sh and windows/build.sh:
<work>/releases/<set>/, each laid out as GitHub's (download/<tag>/<file> and
latest/download/<list>) and signed with the throwaway key. The sets differ in
the program: good, broken (ends at once) and mute (runs and never registers).
On Linux each changes neodesk.service, too.

    releases.py <work> <version> [linux|windows]
"""

import base64
import hashlib
import io
import json
import platform
import shutil
import subprocess
import sys
import tarfile
import zipfile
from pathlib import Path

work, version = Path(sys.argv[1]), sys.argv[2]
system = sys.argv[3] if len(sys.argv) > 3 else "linux"
arch = {"AMD64": "x86_64"}.get(platform.machine(), platform.machine())
tag = f"desktop-v{version}"
name = f"neodesk-headless-{version}-{system}-{arch}" + (".zip" if system == "windows" else ".tar.gz")
repo = Path(__file__).resolve().parents[3]


def pack_tar(old_path, new_path, program):
    with tarfile.open(old_path) as old, tarfile.open(new_path, "w:gz", compresslevel=1) as new:
        for member in old:
            data = old.extractfile(member).read() if member.isfile() else b""
            if program and member.name.endswith("/neodesk"):
                data = program
            if member.name.endswith("/neodesk.service"):
                data += b"# unit of the new version\n"
            member.size = len(data)
            new.addfile(member, io.BytesIO(data) if member.isfile() else None)


def pack_zip(old_path, new_path, program):
    with zipfile.ZipFile(old_path) as old, zipfile.ZipFile(new_path, "w", zipfile.ZIP_DEFLATED, compresslevel=1) as new:
        for member in old.infolist():
            ours = program and member.filename.endswith("neodesk.exe")
            new.writestr(member.filename, program if ours else old.read(member))


shutil.rmtree(work / "releases", ignore_errors=True)
for release, program in (("good", None), ("broken", "broken"), ("mute", "mute")):
    folder = work / "releases" / release / "download" / tag
    folder.mkdir(parents=True)
    file = program and work / (program + (".exe" if system == "windows" else ""))
    pack = pack_zip if system == "windows" else pack_tar
    pack(work / "packages" / name, folder / name, file and file.read_bytes())
    subprocess.run([sys.executable, repo / "scripts/write_headless_manifest.py", folder, "--version", version, "--commit", "test"], check=True)
    sums = "".join(f"{hashlib.sha256(f.read_bytes()).hexdigest()}  {f.name}\n" for f in sorted(folder.iterdir()))
    (folder / "SHA256SUMS").write_text(sums, newline="\n")
    signature = subprocess.check_output(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", work / "release.pem", "-in", folder / "SHA256SUMS"])
    (folder / "SHA256SUMS.sig").write_text(base64.b64encode(signature).decode() + "\n", newline="\n")
    latest = work / "releases" / release / "latest/download"
    latest.mkdir(parents=True)
    (latest / "neodesk-desktop-releases.json").write_text(json.dumps([{"tag_name": tag, "prerelease": False, "draft": False}]))
# The same package, listed as a prerelease only.
beta = work / "releases/beta"
(beta / "latest/download").mkdir(parents=True)
if system == "windows":
    shutil.copytree(work / "releases/good/download", beta / "download")
else:
    (beta / "download").symlink_to("../good/download")
(beta / "latest/download/neodesk-desktop-releases.json").write_text(
    json.dumps([{"tag_name": tag, "prerelease": True, "draft": False}]))
print("releases:", ", ".join(p.name for p in (work / "releases").iterdir()))
