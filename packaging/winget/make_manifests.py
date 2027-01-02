#!/usr/bin/env python3
"""Writes the winget manifests of a NeoDesk Desktop release.

    python3 packaging/winget/make_manifests.py --tag desktop-v1.5.0 --out winget

The manifests land in <out>/manifests/n/NeoDesk/NeoDesk/<version>/, the
layout of github.com/microsoft/winget-pkgs. They point at the release's
Windows MSI packages (x64 and arm64), with their SHA-256, product code,
upgrade code and the version Apps & features shows. The release's
SHA256SUMS must carry a good SHA256SUMS.sig from the release key, and the
MSI packages must match it.

Only stable releases go to winget. --allow-prerelease writes manifests for a
release candidate too, to check the output; don't submit those.

Reading the MSI needs msiinfo (Debian/Ubuntu package msitools) or, on
Windows, the Windows Installer COM object. Check the result with
`winget validate --manifest <folder>` on Windows.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from release import DEFAULT_REPO, download, run, sha256, stable_release, verify_sums, write  # noqa: E402

IDENTIFIER = "NeoDesk.NeoDesk"
MANIFEST_VERSION = "1.28.0"
ARCHES = {"x86_64": "x64", "aarch64": "arm64"}


def msi_properties(path):
    if shutil.which("msiinfo"):
        out = run("msiinfo", "export", path, "Property")
        props = {}
        for line in out.splitlines()[3:]:
            if "\t" in line:
                k, v = line.split("\t", 1)
                props[k] = v.strip()
        return props
    if os.name == "nt":
        script = (
            "$i = New-Object -ComObject WindowsInstaller.Installer;"
            "$db = $i.GetType().InvokeMember('OpenDatabase','InvokeMethod',$null,$i,@($env:MSI_PATH,0));"
            "$v = $db.GetType().InvokeMember('OpenView','InvokeMethod',$null,$db,@('SELECT Property, Value FROM Property'));"
            "$v.GetType().InvokeMember('Execute','InvokeMethod',$null,$v,$null);"
            "$o = @{}; while ($r = $v.GetType().InvokeMember('Fetch','InvokeMethod',$null,$v,$null)) {"
            "$o[$r.GetType().InvokeMember('StringData','GetProperty',$null,$r,1)] = "
            "$r.GetType().InvokeMember('StringData','GetProperty',$null,$r,2) };"
            "$o | ConvertTo-Json -Compress"
        )
        r = subprocess.run(["powershell.exe", "-NoProfile", "-Command", script], capture_output=True,
                           text=True, env={**os.environ, "MSI_PATH": os.path.abspath(path)})
        if r.returncode != 0:
            sys.exit(f"can't read {path}: {r.stderr}")
        return json.loads(r.stdout)
    sys.exit("need msiinfo (apt install msitools) to read the MSI packages")


def manifest_files(version, tag, repo, published_at, installers):
    """The manifests of one release, by file name. installers are the
    entries of the installer manifest's Installers list, as text."""
    head = "# Written by packaging/winget/make_manifests.py in neo-stk/neodesk-client\n"
    schema = "# yaml-language-server: $schema=https://aka.ms/winget-manifest.{}.%s.schema.json\n\n" % MANIFEST_VERSION
    common = f"PackageIdentifier: {IDENTIFIER}\nPackageVersion: {version}\n"
    files = {
        f"{IDENTIFIER}.yaml": head + schema.format("version") + common
        + f"DefaultLocale: en-US\nManifestType: version\nManifestVersion: {MANIFEST_VERSION}\n",
        f"{IDENTIFIER}.installer.yaml": head + schema.format("installer") + common
        # The MSI refuses Windows 7 and 8 since 1.6.0, so winget mustn't offer it there
        + "MinimumOSVersion: 10.0.0.0\n"
        + "InstallerType: wix\nScope: machine\nInstallModes:\n- interactive\n- silent\n- silentWithProgress\n"
        + "UpgradeBehavior: install\nProtocols:\n- neodesk\n"
        + f"ReleaseDate: {published_at[:10]}\nInstallers:\n" + "".join(installers)
        + f"ManifestType: installer\nManifestVersion: {MANIFEST_VERSION}\n",
        f"{IDENTIFIER}.locale.en-US.yaml": head + schema.format("defaultLocale") + common
        + "PackageLocale: en-US\n"
        + "Publisher: NeoDesk\n"
        + "PublisherUrl: https://neode.sk\n"
        + "PublisherSupportUrl: https://github.com/neo-stk/neodesk-client/issues\n"
        + "PrivacyUrl: https://docs.neode.sk/project/privacy/\n"
        + "Author: NeoDesk contributors\n"
        + "PackageName: NeoDesk Desktop\n"
        + "PackageUrl: https://neode.sk\n"
        + "License: AGPL-3.0-only\n"
        + "LicenseUrl: https://github.com/neo-stk/neodesk-client/blob/main/LICENCE\n"
        + "ShortDescription: Remote desktop app for your own NeoDesk server.\n"
        + "Description: |-\n"
        + "  NeoDesk Desktop lets you connect to other computers and lets people you allow\n"
        + "  connect to this one, through your own NeoDesk server. It's based on RustDesk.\n"
        + "Moniker: neodesk\n"
        + "Tags:\n- remote-desktop\n- remote-support\n- remote-access\n- rustdesk\n- self-hosted\n"
        + f"ReleaseNotesUrl: https://github.com/{repo}/releases/tag/{tag}\n"
        + f"ManifestType: defaultLocale\nManifestVersion: {MANIFEST_VERSION}\n",
        f"{IDENTIFIER}.locale.de-DE.yaml": head + schema.format("locale") + common
        + "PackageLocale: de-DE\n"
        + "Publisher: NeoDesk\n"
        + "PackageName: NeoDesk Desktop\n"
        + "License: AGPL-3.0-only\n"
        + "ShortDescription: Remote-Desktop-App für deinen eigenen NeoDesk-Server.\n"
        + "Description: |-\n"
        + "  Mit NeoDesk Desktop verbindest du dich über deinen eigenen NeoDesk-Server mit\n"
        + "  anderen Computern, und Personen, denen du es erlaubst, können sich mit diesem\n"
        + "  Computer verbinden. NeoDesk Desktop basiert auf RustDesk.\n"
        + "Tags:\n- fernzugriff\n- fernwartung\n- remote-desktop\n- self-hosted\n"
        + f"ManifestType: locale\nManifestVersion: {MANIFEST_VERSION}\n",
    }
    return files


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--tag", required=True)
    p.add_argument("--repo", default=DEFAULT_REPO)
    p.add_argument("--out", required=True)
    p.add_argument("--download-dir", default="")
    p.add_argument("--allow-prerelease", action="store_true")
    args = p.parse_args()

    info, version = stable_release(args.tag, args.repo, args.allow_prerelease, "winget")
    d = args.download_dir or os.path.join(args.out, "download")
    msis = {arch: f"neodesk-{version}-windows-{arch}.msi" for arch in ARCHES}
    download(args.tag, args.repo, d, msis.values())
    verify_sums(d, msis.values())

    base = f"https://github.com/{args.repo}/releases/download/{args.tag}"
    installers = []
    for arch, name in msis.items():
        props = msi_properties(os.path.join(d, name))
        for k in ("ProductCode", "UpgradeCode", "ProductVersion", "ProductName", "Manufacturer"):
            if not props.get(k):
                sys.exit(f"{name} has no {k}")
        installers.append(
            f"- Architecture: {ARCHES[arch]}\n"
            f"  InstallerUrl: {base}/{name}\n"
            f"  InstallerSha256: {sha256(os.path.join(d, name)).upper()}\n"
            f"  ProductCode: '{props['ProductCode']}'\n"
            f"  AppsAndFeaturesEntries:\n"
            f"  - DisplayName: {props['ProductName']}\n"
            f"    Publisher: {props['Manufacturer']}\n"
            f"    DisplayVersion: {props['ProductVersion']}\n"
            f"    ProductCode: '{props['ProductCode']}'\n"
            f"    UpgradeCode: '{props['UpgradeCode']}'\n")

    folder = os.path.join(args.out, "manifests", "n", *IDENTIFIER.split("."), version)
    files = manifest_files(version, args.tag, args.repo, info["publishedAt"], installers)
    for name, text in files.items():
        write(os.path.join(folder, name), text)
    print(folder)


if __name__ == "__main__":
    main()
