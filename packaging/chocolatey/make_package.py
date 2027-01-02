#!/usr/bin/env python3
"""Writes the Chocolatey package neodesk of a NeoDesk Desktop release.

    python3 packaging/chocolatey/make_package.py --tag desktop-v1.5.0 --out choco

The package source lands in <out>/neodesk/: neodesk.nuspec and the install
and uninstall scripts under tools/. The install script downloads the
release's MSI (x64, or arm64 on ARM64 Windows) and installs it silently for
all users; the SHA-256 comes from the release's SHA256SUMS, which must carry
a good SHA256SUMS.sig from the release key.

Only stable releases go to the community repository. --allow-prerelease
writes the package of a release candidate too (version 1.5.0-rc.4 is a
NuGet pre-release), to check the output; don't push those.

Pack and test on Windows:

    choco pack <out>/neodesk/neodesk.nuspec --out <out>
    choco install neodesk --source <out> -y
    choco uninstall neodesk -y
"""

import argparse
import os
import sys
from xml.sax.saxutils import escape

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from release import DEFAULT_REPO, download, stable_release, verify_sums, write  # noqa: E402

PACKAGE_ID = "neodesk"
# Display name of the MSI in Apps & features (its ProductName)
# The name the MSI gives the app in Apps & features, which the uninstall
# looks for: NeoDesk Desktop since 1.6.0, NeoDesk Client before.
def software_name(version):
    major, minor = (int(x) for x in version.split(".")[:2])
    return "NeoDesk Client" if (major, minor) < (1, 6) else "NeoDesk Desktop"
ARCHES = ("x86_64", "aarch64")

DESCRIPTION = """\
NeoDesk is a remote desktop client based on RustDesk. It connects through your own
self-hosted NeoDesk or RustDesk server and never falls back to a public server.

- Joins your server with an invite from the NeoDesk console
- The person at the computer can chat with your support team
- Unattended access through the NeoDesk service, which the package installs

The package installs the NeoDesk MSI for all users: x64, or ARM64 on ARM64 Windows.

**Beware of support scams.** Only install NeoDesk if you asked for help yourself, from
your own IT team or a company you already work with.
"""

INSTALL = """\
# Written by packaging/chocolatey/make_package.py in neo-stk/neodesk-client
$ErrorActionPreference = 'Stop'

$arm64 = $env:PROCESSOR_ARCHITECTURE -eq 'ARM64' -or $env:PROCESSOR_ARCHITEW6432 -eq 'ARM64'
$packageArgs = @{{
  packageName    = $env:ChocolateyPackageName
  fileType       = 'msi'
  url64bit       = '{url_x86_64}'
  checksum64     = '{sum_x86_64}'
  checksumType64 = 'sha256'
  softwareName   = '{software}*'
  silentArgs     = "/qn /norestart /l*v `"$($env:TEMP)\\$($env:ChocolateyPackageName).$($env:ChocolateyPackageVersion).MsiInstall.log`""
  validExitCodes = @(0, 3010, 1641)
}}
if ($arm64) {{
  $packageArgs.url64bit = '{url_aarch64}'
  $packageArgs.checksum64 = '{sum_aarch64}'
}}

Install-ChocolateyPackage @packageArgs
"""

UNINSTALL = """\
# Written by packaging/chocolatey/make_package.py in neo-stk/neodesk-client
$ErrorActionPreference = 'Stop'

[array]$keys = Get-UninstallRegistryKey -SoftwareName '{software}*'
if ($keys.Count -eq 1) {{
  Uninstall-ChocolateyPackage -PackageName $env:ChocolateyPackageName -FileType 'msi' `
    -SilentArgs "$($keys[0].PSChildName) /qn /norestart" -ValidExitCodes @(0, 3010, 1605, 1614, 1641) `
    -File ''
}} elseif ($keys.Count -eq 0) {{
  Write-Warning "$env:ChocolateyPackageName is not installed any more; nothing to uninstall."
}} else {{
  Write-Warning "$($keys.Count) matches for '{software}' found; uninstall them in Apps & features:"
  $keys | ForEach-Object {{ Write-Warning "- $($_.DisplayName)" }}
}}
"""


def nuspec(version, tag, repo):
    gh = f"https://github.com/{repo}"
    fields = [
        ("id", PACKAGE_ID),
        ("version", version),
        ("packageSourceUrl", f"{gh}/tree/main/packaging/chocolatey"),
        ("owners", "NeoDesk"),
        ("title", "NeoDesk"),
        ("authors", "NeoDesk contributors"),
        ("projectUrl", "https://neode.sk"),
        ("iconUrl", f"https://raw.githubusercontent.com/{repo}/{tag}/res/128x128@2x.png"),
        ("copyright", "NeoDesk contributors"),
        ("licenseUrl", f"{gh}/blob/{tag}/LICENCE"),
        ("requireLicenseAcceptance", "false"),
        ("projectSourceUrl", gh),
        ("docsUrl", "https://docs.neode.sk"),
        ("bugTrackerUrl", f"{gh}/issues"),
        ("tags", "neodesk remote-desktop remote-support remote-access rustdesk self-hosted foss"),
        ("summary", "Remote desktop app for your own NeoDesk server."),
        ("description", DESCRIPTION),
        ("releaseNotes", f"{gh}/releases/tag/{tag}"),
    ]
    meta = "".join(f"    <{k}>{escape(v)}</{k}>\n" for k, v in fields)
    return (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        "<!-- Written by packaging/chocolatey/make_package.py in neo-stk/neodesk-client -->\n"
        '<package xmlns="http://schemas.microsoft.com/packaging/2015/06/nuspec.xsd">\n'
        "  <metadata>\n" + meta + "  </metadata>\n"
        "  <files>\n"
        '    <file src="tools\\**" target="tools" />\n'
        "  </files>\n"
        "</package>\n"
    )


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--tag", required=True)
    p.add_argument("--repo", default=DEFAULT_REPO)
    p.add_argument("--out", required=True)
    p.add_argument("--download-dir", default="")
    p.add_argument("--allow-prerelease", action="store_true")
    args = p.parse_args()

    _, version = stable_release(args.tag, args.repo, args.allow_prerelease, "Chocolatey")
    d = args.download_dir or os.path.join(args.out, "download")
    msis = {arch: f"neodesk-{version}-windows-{arch}.msi" for arch in ARCHES}
    download(args.tag, args.repo, d)
    sums = verify_sums(d, msis.values())

    base = f"https://github.com/{args.repo}/releases/download/{args.tag}"
    values = {"software": software_name(version)}
    for arch, name in msis.items():
        values[f"url_{arch}"] = f"{base}/{name}"
        values[f"sum_{arch}"] = sums[name]

    folder = os.path.join(args.out, PACKAGE_ID)
    write(os.path.join(folder, f"{PACKAGE_ID}.nuspec"), nuspec(version, args.tag, args.repo))
    write(os.path.join(folder, "tools", "chocolateyinstall.ps1"), INSTALL.format(**values))
    write(os.path.join(folder, "tools", "chocolateyuninstall.ps1"), UNINSTALL.format(**values))
    print(folder)


if __name__ == "__main__":
    main()
