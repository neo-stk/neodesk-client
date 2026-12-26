#!/usr/bin/env python3
"""Writes the fake releases of build.sh: <work>/releases/<set>/, each laid out
as GitHub's (download/<tag>/<file> and latest/download/<list>) and signed with
the throwaway key. The sets differ in the program: good, broken (ends at once)
and mute (runs and never registers). Each changes neodesk.service, too."""

import base64
import hashlib
import io
import json
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

work, version = Path(sys.argv[1]), sys.argv[2]
arch = subprocess.check_output(["uname", "-m"], text=True).strip()
tag = f"desktop-v{version}"
name = f"neodesk-headless-{version}-linux-{arch}.tar.gz"
repo = Path(__file__).resolve().parents[3]
shutil.rmtree(work / "releases", ignore_errors=True)

for release, program in (("good", None), ("broken", "broken"), ("mute", "mute")):
    folder = work / "releases" / release / "download" / tag
    folder.mkdir(parents=True)
    with tarfile.open(work / "packages" / name) as old, tarfile.open(folder / name, "w:gz", compresslevel=1) as new:
        for member in old:
            data = old.extractfile(member).read() if member.isfile() else b""
            if program and member.name.endswith("/neodesk"):
                data = (work / program).read_bytes()
            if member.name.endswith("/neodesk.service"):
                data += b"# unit of the new version\n"
            member.size = len(data)
            new.addfile(member, io.BytesIO(data) if member.isfile() else None)
    subprocess.run([sys.executable, repo / "scripts/write_headless_manifest.py", folder, "--version", version, "--commit", "test"], check=True)
    sums = "".join(f"{hashlib.sha256(f.read_bytes()).hexdigest()}  {f.name}\n" for f in sorted(folder.iterdir()))
    (folder / "SHA256SUMS").write_text(sums)
    signature = subprocess.check_output(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", work / "release.pem", "-in", folder / "SHA256SUMS"])
    (folder / "SHA256SUMS.sig").write_text(base64.b64encode(signature).decode() + "\n")
    latest = work / "releases" / release / "latest/download"
    latest.mkdir(parents=True)
    (latest / "neodesk-desktop-releases.json").write_text(json.dumps([{"tag_name": tag, "prerelease": False, "draft": False}]))
print("releases:", ", ".join(p.name for p in (work / "releases").iterdir()))
