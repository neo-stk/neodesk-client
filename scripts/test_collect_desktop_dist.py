#!/usr/bin/env python3
"""Check collect_desktop_dist.sh against fake build artifacts of one CI run.

Needs bash, dpkg-deb, tar, zip and sha256sum (all on the Ubuntu runners).
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "collect_desktop_dist.sh"
VERSION = "1.5.0"
BINARY = b"\0" * 40000  # above the generator's minimum binary size


def write(path: Path, data: bytes = b"x") -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return path


def fake_raw(raw: Path, platforms: set[str]) -> None:
    for arch in ("x86_64", "aarch64"):
        if f"windows-{arch}" in platforms:
            build = raw / f"rustdesk-unsigned-windows-{arch}"
            write(build / "neodesk.exe", BINARY)
            write(build / "rustdesk.exe", BINARY)
            write(build / "librustdesk.dll")
            write(raw / "windows-installers" / f"neodesk-{VERSION}-{arch}.exe", b"exe " + arch.encode())
            write(raw / "windows-installers" / f"neodesk-{VERSION}-{arch}.msi", b"msi " + arch.encode())
        if f"macos-{arch}" in platforms:
            art = raw / f"neodesk-unsigned-macos-{arch}"
            write(art / f"neodesk-{VERSION}-{arch}.dmg", b"dmg " + arch.encode())
            app = art.parent / f"app-{arch}" / "NeoDesk Desktop.app"
            write(app / "Contents" / "MacOS" / "NeoDesk Desktop", BINARY)
            with tarfile.open(art / f"neodesk-{VERSION}-{arch}-app.tar.gz", "w:gz") as tar:
                tar.add(app, arcname=app.name)
            if arch == "aarch64":
                # The x86_64 leg leaves the zip out to cover the fallback.
                with zipfile.ZipFile(art / f"neodesk-{VERSION}-{arch}-app.zip", "w") as zf:
                    zf.writestr("NeoDesk Desktop.app/Contents/MacOS/NeoDesk Desktop", BINARY)
        if f"linux-{arch}" in platforms:
            root = raw.parent / f"deb-{arch}"
            write(root / "usr/share/rustdesk/neodesk", BINARY)
            write(root / "usr/share/rustdesk/lib/librustdesk.so")
            write(root / "DEBIAN/control", (
                f"Package: neodesk\nVersion: {VERSION}\nArchitecture: all\n"
                "Maintainer: test\nDescription: test\n"
            ).encode())
            deb = raw / "linux-debs" / f"neodesk-{VERSION}-{arch}.deb"
            deb.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(["dpkg-deb", "-b", str(root), str(deb)], check=True, capture_output=True)
            write(raw / "linux-rpms" / f"neodesk-{VERSION}-0.{arch}.rpm", b"rpm")
            write(raw / "linux-rpms" / f"neodesk-{VERSION}-0.{arch}-suse.rpm", b"suse")


def run(*args: str, env: dict | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(["bash", str(SCRIPT), *args], capture_output=True, text=True,
                          env={**os.environ, **(env or {})})


def expect(condition: bool, message: str) -> None:
    if not condition:
        raise SystemExit(f"FAIL: {message}")


def check_full(tmp: Path) -> None:
    every = {f"{os}-{arch}" for os in ("windows", "linux", "macos") for arch in ("x86_64", "aarch64")}
    raw, dist = tmp / "raw", tmp / "dist"
    fake_raw(raw, every)
    result = run("collect", str(raw), str(dist), VERSION)
    expect(result.returncode == 0, f"collect failed: {result.stderr}")

    names = {p.name for p in (dist / "clean").iterdir()}
    expected = set()
    for arch in ("x86_64", "aarch64"):
        expected |= {
            f"neodesk-{VERSION}-windows-{arch}.exe",
            f"neodesk-{VERSION}-windows-{arch}.msi",
            f"neodesk-{VERSION}-windows-{arch}.tar.gz",
            f"neodesk-{VERSION}-linux-{arch}.deb",
            f"neodesk-{VERSION}-linux-{arch}.rpm",
            f"neodesk-{VERSION}-linux-{arch}-suse.rpm",
            f"neodesk-{VERSION}-linux-{arch}-portable.tar.gz",
            f"neodesk-{VERSION}-macos-{arch}.dmg",
            f"neodesk-{VERSION}-macos-{arch}-portable.zip",
        }
    expect(names == expected, f"clean/ has {sorted(names ^ expected)} beyond or missing from the expected set")

    clean = dist / "clean"
    expect((clean / f"neodesk-{VERSION}-windows-aarch64.exe").read_bytes() == b"exe aarch64",
           "windows aarch64 exe is not the aarch64 build")
    expect((clean / f"neodesk-{VERSION}-linux-x86_64-suse.rpm").read_bytes() == b"suse",
           "suse rpm mixed up with the plain rpm")
    with tarfile.open(clean / f"neodesk-{VERSION}-linux-x86_64-portable.tar.gz") as tar:
        members = set(tar.getnames())
    expect("./neodesk" in members and "./lib/librustdesk.so" in members,
           f"linux portable tarball lacks the app folder: {sorted(members)}")
    for arch in ("x86_64", "aarch64"):
        with zipfile.ZipFile(clean / f"neodesk-{VERSION}-macos-{arch}-portable.zip") as zf:
            listed = zf.namelist()
        expect(any(n.endswith("NeoDesk Desktop.app/Contents/MacOS/NeoDesk Desktop") for n in listed),
               f"macos {arch} zip lacks the app: {listed}")
    for folder in every:
        expect((dist / folder).is_dir(), f"missing unpacked build {folder}")
    expect(not (dist / "macos-x86_64" / f"neodesk-{VERSION}-x86_64.dmg").exists(),
           "the dmg ended up in the unpacked macOS build")

    result = run("sums", str(clean))
    expect(result.returncode == 0, f"sums failed: {result.stderr}")
    lines = (clean / "SHA256SUMS").read_text().splitlines()
    listed = {line.split("  ", 1)[1]: line.split("  ", 1)[0] for line in lines}
    expect(set(listed) == expected, "SHA256SUMS does not list exactly the packages")
    for name, digest in listed.items():
        expect(hashlib.sha256((clean / name).read_bytes()).hexdigest() == digest, f"wrong hash for {name}")
    check = subprocess.run(["sha256sum", "-c", "SHA256SUMS"], cwd=clean, capture_output=True, text=True)
    expect(check.returncode == 0, f"sha256sum -c failed: {check.stdout}{check.stderr}")

    result = run("sums", str(clean))
    expect(result.returncode == 0 and len((clean / "SHA256SUMS").read_text().splitlines()) == len(expected),
           "a second sums run lists SHA256SUMS itself")

    notes_path = tmp / "notes.md"
    table = subprocess.run(
        [sys.executable, str(HERE / "generate_release_download_table.py"), "--product", "desktop",
         "--asset-dir", str(clean), "--repo", "neodeskapp/neodesk-client", "--tag", "desktop/1.5.0",
         "--release-name", "NeoDesk Desktop 1.5.0", "-o", str(notes_path)],
        capture_output=True, text=True,
    )
    expect(table.returncode == 0, f"download table failed: {table.stderr}")
    notes = notes_path.read_text(encoding="utf-8")
    base = "https://github.com/neodeskapp/neodesk-client/releases/download/desktop/1.5.0/"
    table = notes.split("</table>")[0]
    for name in sorted(expected):
        expect(f'href="{base}{name}"' in table, f"download table does not link {name}")
    expect(f"({base}SHA256SUMS)" in notes, "the notes do not link SHA256SUMS")
    expect("neodesk-template-" not in table, "download table links an MSI template as an installer")
    expect("`companion-v*` releases" in notes and "Support Agent" not in notes,
           "Desktop's notes don't point at the Companion's releases by its name")


def check_partial(tmp: Path) -> None:
    raw, dist = tmp / "raw", tmp / "dist"
    fake_raw(raw, {"linux-x86_64"})
    result = run("collect", str(raw), str(dist), VERSION)
    expect(result.returncode == 0, f"collect of one platform failed: {result.stderr}")
    expect(sorted(p.name for p in dist.iterdir()) == ["clean", "linux-x86_64"],
           f"partial run made folders for platforms it did not build: {sorted(p.name for p in dist.iterdir())}")


def check_empty(tmp: Path) -> None:
    (tmp / "raw").mkdir()
    result = run("collect", str(tmp / "raw"), str(tmp / "dist"), VERSION)
    expect(result.returncode != 0, "collect succeeded without any packages")


def openssl(*args: str, data: bytes | None = None) -> bytes:
    return subprocess.run(["openssl", *args], input=data, capture_output=True, check=True).stdout


def check_signature(tmp: Path) -> None:
    dist = tmp / "dist"
    write(dist / f"neodesk-{VERSION}-linux-x86_64.deb", b"deb")
    write(dist / f"neodesk-{VERSION}-windows-x86_64.exe", b"exe")
    key = tmp / "key.pem"
    openssl("genpkey", "-algorithm", "ed25519", "-out", str(key))
    public_pem = tmp / "public.pem"
    openssl("pkey", "-in", str(key), "-pubout", "-out", str(public_pem))
    raw_public = openssl("pkey", "-pubin", "-in", str(public_pem), "-outform", "DER")[-32:]
    env = {"RELEASE_SIGNING_KEY": key.read_text(), "RELEASE_SIGNING_PUBLIC_KEY": base64.b64encode(raw_public).decode()}

    expect(run("sums", str(dist)).returncode == 0, "sums failed")
    result = run("sign", str(dist), env=env)
    expect(result.returncode == 0, f"sign failed: {result.stderr}")
    signature = base64.b64decode((dist / "SHA256SUMS.sig").read_text().strip(), validate=True)
    expect(len(signature) == 64, f"signature has {len(signature)} bytes, not 64")
    sig_file = tmp / "sig.bin"
    sig_file.write_bytes(signature)
    verify = subprocess.run(
        ["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", str(public_pem), "-rawin",
         "-in", str(dist / "SHA256SUMS"), "-sigfile", str(sig_file)],
        capture_output=True, text=True,
    )
    expect(verify.returncode == 0, f"signature does not verify over SHA256SUMS: {verify.stdout}{verify.stderr}")
    tampered = tmp / "tampered"
    tampered.write_bytes((dist / "SHA256SUMS").read_bytes() + b"x")
    verify = subprocess.run(
        ["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", str(public_pem), "-rawin",
         "-in", str(tampered), "-sigfile", str(sig_file)],
        capture_output=True, text=True,
    )
    expect(verify.returncode != 0, "signature verifies over changed bytes")

    expect(run("sums", str(dist)).returncode == 0, "second sums failed")
    expect("SHA256SUMS.sig" not in (dist / "SHA256SUMS").read_text(), "SHA256SUMS lists its own signature")
    expect(not (dist / "SHA256SUMS.sig").exists(), "sums left a signature of the old SHA256SUMS behind")

    (dist / "SHA256SUMS.sig").unlink(missing_ok=True)
    result = run("sign", str(dist), env={"RELEASE_SIGNING_KEY": key.read_text(), "RELEASE_SIGNING_PUBLIC_KEY": ""})
    expect(result.returncode != 0 and not (dist / "SHA256SUMS.sig").exists(),
           "sign accepted a key that is not the release key")
    result = run("sign", str(dist), env={"RELEASE_SIGNING_KEY": ""})
    expect(result.returncode != 0, "sign ran without a key")


# The packages of a pre-release, as desktop-v1.5.0-rc.4 published them.
PRERELEASE = "1.5.0-rc.4"
PRERELEASE_PACKAGES = [
    f"neodesk-{PRERELEASE}-{name}"
    for name in (
        "windows-x86_64.exe", "windows-x86_64.msi", "windows-x86_64.tar.gz",
        "windows-aarch64.exe", "windows-aarch64.msi", "windows-aarch64.tar.gz",
        "linux-x86_64.deb", "linux-x86_64.rpm", "linux-x86_64-suse.rpm", "linux-x86_64-portable.tar.gz",
        "linux-aarch64.deb", "linux-aarch64.rpm", "linux-aarch64-suse.rpm", "linux-aarch64-portable.tar.gz",
        "macos-x86_64.dmg", "macos-x86_64-portable.zip", "macos-aarch64.dmg", "macos-aarch64-portable.zip",
    )
]


def release_notes(assets: Path, out: Path, *extra: str) -> str:
    result = subprocess.run(
        [sys.executable, str(HERE / "generate_release_download_table.py"), "--product", "desktop",
         "--asset-dir", str(assets), "--repo", "neodeskapp/neodesk-client", "--tag", f"desktop-v{PRERELEASE}",
         "--release-name", f"NeoDesk Desktop {PRERELEASE}", "-o", str(out), *extra],
        capture_output=True, text=True,
    )
    expect(result.returncode == 0, f"download table failed: {result.stderr}")
    return out.read_text(encoding="utf-8")


def check_prerelease_table(tmp: Path) -> None:
    assets = tmp / "assets"
    for name in PRERELEASE_PACKAGES + ["neodesk-template-x86_64.msi", "SHA256SUMS"]:
        write(assets / name)
    # 25.6 MB, so the table shows the size the way GitHub's asset list does
    write(assets / f"neodesk-{PRERELEASE}-windows-x86_64.msi", b"\0" * 26_843_546)
    notes = release_notes(assets, tmp / "notes.md")
    table = notes.split("</table>")[0]
    base = f"https://github.com/neodeskapp/neodesk-client/releases/download/desktop-v{PRERELEASE}/"
    for name in PRERELEASE_PACKAGES:
        expect(table.count(f'href="{base}{name}"') == 1,
               f"the download table of a pre-release does not link {name} once")
    expect("neodesk-template-" not in table, "download table links an MSI template as an installer")
    # The size is in the button: its pieces spell 25.6 MB, without whitespace between them
    msi_cell = table.split(f'href="{base}neodesk-{PRERELEASE}-windows-x86_64.msi"', 1)[1].split("</a>", 1)[0]
    pieces = re.findall(r'release-icons/(btn-[a-z0-9]+)\.png"', msi_cell)
    expect(pieces == ["btn-start", "btn-2", "btn-5", "btn-dot", "btn-6", "btn-mb"],
           f"the MSI's button does not say 25.6 MB: {pieces}")
    expect("> <" not in msi_cell and ">\n<" not in msi_cell, "the button's pieces have gaps between them")
    # GitHub rounds the corners of an image with a width and a height, which cuts the button apart
    expect(not re.search(r"<img[^>]* width=", table), "an image of the download table has a width")
    # GitHub counts a cell's padding into its width, which squeezed the package
    # icons to a dot and broke the buttons onto two lines
    expect(not re.search(r"<t[dh][^>]* width=", table), "a cell of the download table has a width")
    button_cells = re.findall(r"<td[^>]*><a href=", table)
    expect(button_cells and all(" nowrap" in c for c in button_cells),
           "a download button's cell lets its pieces wrap onto two lines")
    for name in ["btn-start", "btn-dot", "btn-mb", "btn-kb"] + [f"btn-{d}" for d in range(10)]:
        expect((HERE.parent / "res" / "release-icons" / f"{name}.png").is_file(), f"{name}.png is not in the repo")
    # One row per package under the heading row, each system once with its icon
    expect(table.count("<tr>") == 1 + 9, f"the download table has {table.count('<tr>')} rows, not one per package")
    icons = f"https://raw.githubusercontent.com/neodeskapp/neodesk-client/desktop-v{PRERELEASE}/res/release-icons/"
    for icon in ("os-windows", "os-macos", "os-linux", "pkg-debian", "pkg-fedora", "pkg-opensuse", "btn-start"):
        expect(f'src="{icons}{icon}.png"' in table, f"the download table does not show {icon}.png")
        expect((HERE.parent / "res" / "release-icons" / f"{icon}.png").is_file(), f"{icon}.png is not in the repo")
    expect('alt="Download Linux RPM for SUSE ARM64,"' in table, "a download button does not say what it downloads")
    # Checksums stay folded under the table
    after = notes.split("</table>", 1)[1]
    expect("<details>" in after and f"({base}SHA256SUMS)" in after.split("<details>", 1)[1],
           "SHA256SUMS is not in the folded list under the table")

    # A release without ARM64 builds has no ARM64 column
    x64 = tmp / "x64"
    for name in PRERELEASE_PACKAGES:
        if "aarch64" not in name:
            write(x64 / name)
    x64_table = release_notes(x64, tmp / "x64.md").split("</table>")[0]
    expect("ARM64" not in x64_table and "x64<br>" in x64_table, "a release without ARM64 builds has an ARM64 column")
    # GitHub shows the release's name above the notes, so they don't repeat it
    expect(f"# NeoDesk Desktop {PRERELEASE}" not in notes, "the notes repeat the release's name as a heading")
    generated = "Official **NeoDesk Desktop** build.\n\n> [!WARNING]\n> **Beware of support scams.**"
    expect(notes.startswith(generated),
           f"notes without a notes file don't start with the line and the warning: {notes[:200]}")
    expect(notes.index("> [!WARNING]") < notes.index("## Downloads"), "the scam warning is not above the downloads")

    # With the release's own notes, they come first and the download table follows
    intro = tmp / "intro.md"
    intro.write_text("Notes of this release.\n\n## What's new\n\n- Settings open in place.\n", encoding="utf-8")
    extra = tmp / "extra.md"
    extra.write_text("### Development changes\n\n- feat: something (abc1234)\n", encoding="utf-8")
    notes = release_notes(assets, tmp / "with-intro.md", "--intro-md-file", str(intro), "--extra-md-file", str(extra))
    expect(notes.startswith("Notes of this release.\n"), f"the notes file does not come first: {notes[:200]}")
    expect("Official **NeoDesk Desktop** build" not in notes, "the generated line stays above the notes file")
    # The warning and the table sit between the notes' first paragraph and their first heading
    expect(notes.startswith("Notes of this release.\n\n> [!WARNING]\n"),
           f"the scam warning does not follow the notes' first paragraph: {notes[:200]}")
    expect(notes.count("> [!WARNING]") == 1
           and notes.index("> [!WARNING]") < notes.index("## Downloads\n") < notes.index("## What's new"),
           f"the warning and the downloads are not between the lead and the notes: {notes[:400]}")
    downloads, rest = notes.split("</table>", 1)
    for name in PRERELEASE_PACKAGES:
        expect(f'href="{base}{name}"' in downloads, f"the download table of the notes file does not link {name}")
    expect("## What's new\n\n- Settings open in place." in rest, "the rest of the notes file is lost")
    expect(rest.index("## What's new") < rest.index("### Development changes"),
           "the change list comes before the notes")
    notes = release_notes(assets, tmp / "missing-intro.md", "--intro-md-file", str(tmp / "none.md"))
    expect(notes.startswith(generated), "a missing notes file changed the notes")


COMPANION_PACKAGES = {
    "NeoDesk-Companion-0.0.13-x64.msi": ("windows", "x86_64", "msi"),
    "NeoDesk-Companion-0.0.13-x64.exe": ("windows", "x86_64", "exe"),
    "NeoDesk-Companion-0.0.13-arm64.zip": ("windows", "aarch64", "portable"),
    "NeoDesk-Companion-0.0.13-macOS-arm64.tar.gz": ("macos", "aarch64", "portable"),
    "NeoDesk-Companion-0.0.13-macOS-x64.dmg": ("macos", "x86_64", "dmg"),
    "NeoDesk-Companion-0.0.13-Linux-x64.tar.gz": ("linux", "x86_64", "portable"),
}
# Names of the Support Agent's releases, which the table still reads.
SUPPORT_PACKAGES = {
    "NeoDesk-Support-0.0.12-x64.msi": ("windows", "x86_64", "msi"),
    "NeoDesk-Support-0.0.12-macOS-arm64.tar.gz": ("macos", "aarch64", "portable"),
    "NeoDesk-Support-0.0.12-Linux-x64.tar.gz": ("linux", "x86_64", "portable"),
    "neodesk-support-generic-windows-aarch64.msi": ("windows", "aarch64", "msi"),
}


def companion_notes(tmp: Path, product: str, tag: str, title: str, names) -> str:
    assets = tmp / f"assets-{product}"
    for name in names:
        write(assets / name)
    notes_path = tmp / f"notes-{product}.md"
    table = subprocess.run(
        [sys.executable, str(HERE / "generate_release_download_table.py"), "--product", product,
         "--asset-dir", str(assets), "--repo", "neodeskapp/neodesk-client", "--tag", tag,
         "--release-name", title, "-o", str(notes_path)],
        capture_output=True, text=True,
    )
    expect(table.returncode == 0, f"{product} download table failed: {table.stderr}")
    return notes_path.read_text(encoding="utf-8")


def check_companion_table(tmp: Path) -> None:
    sys.path.insert(0, str(HERE))
    from generate_release_download_table import classify_companion, companion_asset_name

    for name, want in {**COMPANION_PACKAGES, **SUPPORT_PACKAGES}.items():
        expect(classify_companion(name) == want, f"{name} is read as {classify_companion(name)}, not {want}")
    for name in ("NeoDesk-Companion-x64.msi", "NeoDesk-Companion-0.0.13-x86_64.msi", "NeoDesk-Desktop-0.0.13-x64.msi",
                 "NeoDesk-Companion-0.0.13-Linux-x64.dmg.part",
                 "neodesk-companion-generic-windows-x86_64.msi", "manifest.json"):
        expect(classify_companion(name) is None, f"{name} is taken for a Companion package")
    for name, (platform, arch, kind) in COMPANION_PACKAGES.items():
        expect(companion_asset_name("0.0.13", platform, arch, kind) == name,
               f"the published name of {platform} {arch} {kind} is not {name}")

    notes = companion_notes(tmp, "companion", "companion-v0.0.13", "NeoDesk Companion 0.0.13", COMPANION_PACKAGES)
    downloads = notes.split("</table>")[0]
    base = "https://github.com/neodeskapp/neodesk-client/releases/download/companion-v0.0.13/"
    for name in COMPANION_PACKAGES:
        expect(f'href="{base}{name}"' in downloads, f"the Companion's download table does not link {name}")
    expect(notes.startswith("Official **NeoDesk Companion** build."), f"the Companion's notes start with {notes[:80]}")
    expect("Support Agent" not in notes and "support-v" not in notes, "the Companion's notes use the old name")
    expect("desktop-v*" in notes, "the Companion's notes don't point at Desktop's releases")

    # The old product name still makes the Companion's table, for the old releases.
    notes = companion_notes(tmp, "support", "support-v0.0.12", "NeoDesk Support Agent support-v0.0.12",
                            SUPPORT_PACKAGES)
    base = "https://github.com/neodeskapp/neodesk-client/releases/download/support-v0.0.12/"
    for name in SUPPORT_PACKAGES:
        expect(f'href="{base}{name}"' in notes.split("</table>")[0], f"the old release's table does not link {name}")


# What the console's import checks (neodesk-server/console/agentreleases,
# import.go) in a release's manifest.json and SHA256SUMS.
CHECKSUM_LINE = re.compile(r"^([a-f0-9]{64})\s+\*?([A-Za-z0-9._-]+)$")


def check_companion_manifest(tmp: Path) -> None:
    out = tmp / "out"
    for name in COMPANION_PACKAGES:
        write(out / name, name.encode())
    result = subprocess.run(
        [sys.executable, str(HERE / "write_companion_manifest.py"), str(out), "--version", "0.0.13",
         "--commit", "abc123"],
        capture_output=True, text=True,
    )
    expect(result.returncode == 0, f"write_companion_manifest failed: {result.stderr}")
    manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
    expect(manifest.get("schema_version") == 1 and manifest.get("sku") == "neodesk-companion"
           and manifest.get("generic") is True and manifest.get("external_config") is False,
           f"the manifest's header is not what the import takes: {manifest}")
    expect(manifest.get("source_commit") == "abc123", "the manifest lacks the commit")
    sums = {}
    for line in (out / "SHA256SUMS").read_text(encoding="utf-8").splitlines():
        m = CHECKSUM_LINE.match(line.strip())
        expect(m is not None, f"SHA256SUMS line the import can't read: {line!r}")
        sums[m.group(2)] = m.group(1)
    by_name = {a["name"]: a for a in manifest["assets"]}
    expect(set(by_name) == set(COMPANION_PACKAGES), f"the manifest lists {sorted(by_name)}")
    for name, (platform, arch, kind) in COMPANION_PACKAGES.items():
        asset = by_name[name]
        data = (out / name).read_bytes()
        expect((asset["platform"], asset["arch"], asset["format"]) == (platform, arch, kind),
               f"{name} is in the manifest as {asset['platform']} {asset['arch']} {asset['format']}")
        expect(asset["sha256"] == hashlib.sha256(data).hexdigest() == sums.get(name)
               and asset["size"] == len(data), f"{name}: hash or size don't match the file and SHA256SUMS")

    # Any other name stops the release, an old name included.
    for stray in ("NeoDesk-Support-0.0.13-x64.msi", "NeoDesk-Companion-0.0.12-x64.msi", "notes.txt"):
        bad = tmp / f"bad-{stray}"
        write(bad / "NeoDesk-Companion-0.0.13-x64.msi")
        write(bad / stray)
        result = subprocess.run(
            [sys.executable, str(HERE / "write_companion_manifest.py"), str(bad), "--version", "0.0.13",
             "--commit", "abc123"],
            capture_output=True, text=True,
        )
        expect(result.returncode != 0 and not (bad / "manifest.json").exists(),
               f"the manifest took {stray} for a package")


# NeoDesk Headless as neodesk-headless.yml names its packages
# (packaging/headless/build-packages.sh, the Windows job's zip).
HEADLESS_PACKAGES = [
    f"neodesk-headless_{VERSION}_amd64.deb",
    f"neodesk-headless_{VERSION}_arm64.deb",
    f"neodesk-headless-{VERSION}.x86_64.rpm",
    f"neodesk-headless-{VERSION}.aarch64.rpm",
    f"neodesk-headless-{VERSION}-linux-x86_64.tar.gz",
    f"neodesk-headless-{VERSION}-linux-aarch64.tar.gz",
    f"neodesk-headless-{VERSION}-windows-x86_64.zip",
]


def check_headless(tmp: Path) -> None:
    """Desktop's release carries NeoDesk Headless of the same run: its packages
    land in clean/ under their own names, SHA256SUMS lists them and their
    manifest, Desktop's update manifest leaves them out, and the notes list
    them apart from Desktop's download table."""
    raw, dist = tmp / "raw", tmp / "dist"
    fake_raw(raw, {"linux-x86_64", "windows-x86_64"})
    for i, name in enumerate(HEADLESS_PACKAGES):
        # As the release workflow downloads them: one folder per artifact
        artifact = "neodesk-headless-windows-x86_64" if name.endswith(".zip") else (
            "neodesk-headless-linux-" + ("aarch64" if ("arm64" in name or "aarch64" in name) else "x86_64"))
        write(raw / "headless" / artifact / name, f"headless {i}".encode())
    write(raw / "headless" / "neodesk-headless-linux-x86_64" / "build.log", b"not a package")
    result = run("collect", str(raw), str(dist), VERSION)
    expect(result.returncode == 0, f"collect with Headless failed: {result.stderr}")
    clean = dist / "clean"
    names = {p.name for p in clean.iterdir()}
    for name in HEADLESS_PACKAGES:
        expect(name in names, f"clean/ lacks the Headless package {name}")
    expect("build.log" not in names, "collect copied a file that is no Headless package")
    expect(f"neodesk-{VERSION}-linux-x86_64.deb" in names, "Desktop's own packages are gone")

    # The release writes Headless's manifest first, so the signed SHA256SUMS
    # lists it with the packages
    result = subprocess.run([sys.executable, str(HERE / "write_headless_manifest.py"), str(clean),
                             "--version", VERSION, "--commit", "abc123"], capture_output=True, text=True)
    expect(result.returncode == 0, f"write_headless_manifest failed: {result.stderr}")
    expect(run("sums", str(clean)).returncode == 0, "sums failed")
    listed = {name: digest for digest, name in
              (line.split("  ", 1) for line in (clean / "SHA256SUMS").read_text().splitlines())}
    for name in HEADLESS_PACKAGES:
        expect(name in listed, f"SHA256SUMS does not list {name}")
    own = clean / "neodesk-headless-manifest.json"
    expect(listed.get(own.name) == hashlib.sha256(own.read_bytes()).hexdigest(),
           "SHA256SUMS does not list Headless's manifest")
    own_assets = {a["name"]: a["sha256"] for a in json.loads(own.read_text(encoding="utf-8"))["assets"]}
    expect(own_assets == {n: listed[n] for n in HEADLESS_PACKAGES if not n.endswith(".zip")},
           f"Headless's manifest lists {sorted(own_assets)}")

    result = subprocess.run([sys.executable, str(HERE / "write_desktop_manifest.py"), str(clean), "--version", VERSION],
                            capture_output=True, text=True)
    expect(result.returncode == 0, f"write_desktop_manifest failed: {result.stderr}")
    manifest = json.loads((clean / "neodesk-desktop-manifest.json").read_text(encoding="utf-8"))
    assets = {a["name"]: a for a in manifest["assets"]}
    expect(manifest["sku"] == "neodesk-desktop" and manifest["version"] == VERSION, f"manifest head: {manifest}")
    expect(not any(n.startswith("neodesk-headless") for n in assets),
           f"Desktop's update manifest lists Headless packages: {sorted(assets)}")
    deb = clean / f"neodesk-{VERSION}-linux-x86_64.deb"
    expect(assets.get(deb.name, {}).get("sha256") == hashlib.sha256(deb.read_bytes()).hexdigest()
           and assets[deb.name]["size"] == deb.stat().st_size, "the manifest's entry of Desktop's deb is wrong")
    expect("SHA256SUMS" not in assets and "neodesk-desktop-manifest.json" not in assets,
           "the manifest lists the checksums or itself")

    notes_path = tmp / "notes.md"
    table = subprocess.run(
        [sys.executable, str(HERE / "generate_release_download_table.py"), "--product", "desktop",
         "--asset-dir", str(clean), "--repo", "neodeskapp/neodesk-client", "--tag", f"desktop-v{VERSION}",
         "--release-name", f"NeoDesk Desktop {VERSION}", "-o", str(notes_path)],
        capture_output=True, text=True,
    )
    expect(table.returncode == 0, f"download table failed: {table.stderr}")
    notes = notes_path.read_text(encoding="utf-8")
    downloads, after = notes.split("</table>", 1)
    base = f"https://github.com/neodeskapp/neodesk-client/releases/download/desktop-v{VERSION}/"
    expect("neodesk-headless" not in downloads, "Desktop's download table links a Headless package")
    expect("### NeoDesk Headless" in after, "the notes have no NeoDesk Headless part")
    expect(f"({base}neodesk-headless-manifest.json)" in after, "the notes don't link Headless's manifest")
    headless = after.split("### NeoDesk Headless", 1)[1].split("<details>", 1)[0]
    for name in HEADLESS_PACKAGES:
        expect(f"({base}{name})" in headless, f"the Headless part does not link {name}")


def main() -> int:
    for check in (check_full, check_partial, check_empty, check_signature, check_prerelease_table,
                  check_companion_table, check_companion_manifest, check_headless):
        with tempfile.TemporaryDirectory(prefix="neodesk-collect-") as value:
            check(Path(value))
        print(f"{check.__name__}: OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
