#!/usr/bin/env python3
"""Checks the text of the winget manifests that make_manifests.py writes.

    python3 packaging/winget/test_make_manifests.py
"""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from make_manifests import IDENTIFIER, MANIFEST_VERSION, manifest_files  # noqa: E402

INSTALLER = (
    "- Architecture: x64\n"
    "  InstallerUrl: https://github.com/neo-stk/neodesk-client/releases/download/desktop-v1.6.0/neodesk-1.6.0-windows-x86_64.msi\n"
    "  InstallerSha256: " + "A" * 64 + "\n"
    "  ProductCode: '{00000000-0000-0000-0000-000000000000}'\n"
)


def expect(condition, message):
    if not condition:
        raise SystemExit(f"FAIL: {message}")


def main():
    files = manifest_files("1.6.0", "desktop-v1.6.0", "neo-stk/neodesk-client", "2026-12-16T10:00:00Z", [INSTALLER])
    expect(set(files) == {f"{IDENTIFIER}.yaml", f"{IDENTIFIER}.installer.yaml",
                          f"{IDENTIFIER}.locale.en-US.yaml", f"{IDENTIFIER}.locale.de-DE.yaml"},
           f"the manifests are {sorted(files)}")
    for name, text in files.items():
        expect(f"PackageIdentifier: {IDENTIFIER}\nPackageVersion: 1.6.0\n" in text, f"{name} lacks the identifier and version")
        expect(text.endswith(f"ManifestVersion: {MANIFEST_VERSION}\n"), f"{name} doesn't end with the manifest version")
    installer = files[f"{IDENTIFIER}.installer.yaml"]
    lines = installer.splitlines()
    # Since 1.6.0 the MSI refuses Windows 7 and 8: winget must not offer it there
    expect("MinimumOSVersion: 10.0.0.0" in lines, "the installer manifest has no MinimumOSVersion of Windows 10")
    expect(lines.index("MinimumOSVersion: 10.0.0.0") < lines.index("Installers:"),
           "MinimumOSVersion is not at the manifest's root")
    expect("ReleaseDate: 2026-12-16" in lines, "the release date is not the release's")
    expect(INSTALLER in installer, "the installer entry is missing")
    locale = files[f"{IDENTIFIER}.locale.en-US.yaml"]
    expect("ReleaseNotesUrl: https://github.com/neo-stk/neodesk-client/releases/tag/desktop-v1.6.0" in locale,
           "the release notes link is not the release's")
    print("winget manifests: OK")


if __name__ == "__main__":
    main()
