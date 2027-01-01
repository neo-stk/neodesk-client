#!/usr/bin/env python3
"""Writes the AUR package neodesk-bin of a NeoDesk Desktop release.

    python3 packaging/aur/make_pkgbuild.py --tag desktop-v1.5.0 --out aur

The files land in <out>/neodesk-bin/: PKGBUILD, neodesk-bin.install and
.SRCINFO, which is what the AUR git repository of the package holds. The
package repacks the release's Debian packages (x86_64 and aarch64) and
takes their SHA-256 from the release's SHA256SUMS, which must carry a good
SHA256SUMS.sig from the release key.

Only stable releases go to the AUR: a pkgver can't carry the -rc.N of a
release candidate the way the download names do.

Check the result on Arch Linux, as a user that isn't root:

    makepkg --printsrcinfo | diff - .SRCINFO
    makepkg -sf && namcap PKGBUILD neodesk-bin-*.pkg.tar.zst
"""

import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from release import DEFAULT_REPO, download, stable_release, verify_sums, write  # noqa: E402

PKGNAME = "neodesk-bin"
MAINTAINER = "NeoDesk <security@neode.sk>"
PKGDESC = "Remote desktop client for your own NeoDesk or RustDesk server"
URL = "https://neode.sk"
ARCHES = ("x86_64", "aarch64")
LICENSES = ("AGPL-3.0-only", "MIT")
# Linked libraries, plus what the client loads or runs at runtime (the
# Depends of the Debian package): alsa-lib, curl, gst-plugin-pipewire, libva,
# libxkbcommon-x11, systemd-libs and xdotool.
DEPENDS = (
    "alsa-lib",
    "curl",
    "dbus",
    "glib2",
    "gst-plugin-pipewire",
    "gst-plugins-base-libs",
    "gstreamer",
    "gtk3",
    "hicolor-icon-theme",
    "libpulse",
    "libva",
    "libx11",
    "libxcb",
    "libxfixes",
    "libxkbcommon-x11",
    "libxtst",
    "systemd-libs",
    "xdotool",
)
MAKEDEPENDS = ("patchelf",)
OPTDEPENDS = (
    "libayatana-appindicator: tray icon",
    "libdrm: DRM screen capture",
    "libglvnd: DRM screen capture",
)
OPTIONS = ("!strip", "!debug")

INSTALL = """\
# One copy of packaging/restore-system-folders.sh (GHSA-fj22-xvv8-4863), checked
# equal as the generated .install by scripts/validate_desktop_packaging.py.
neodesk_restore_system_folders() {
	folders="/ /usr /usr/bin /usr/lib /usr/share /usr/share/applications /usr/share/fonts /usr/share/fonts/truetype /usr/share/icons /usr/share/icons/hicolor /usr/share/icons/hicolor/256x256 /usr/share/icons/hicolor/256x256/apps /usr/share/icons/hicolor/scalable /usr/share/icons/hicolor/scalable/apps /usr/share/polkit-1 /usr/share/polkit-1/actions"
	files="/usr/bin/neodesk /usr/share/applications/neodesk.desktop /usr/share/applications/neodesk-link.desktop /usr/share/icons/hicolor/256x256/apps/neodesk.png /usr/share/icons/hicolor/scalable/apps/neodesk.svg"
	own="/usr/share/neodesk /usr/lib/neodesk /usr/share/fonts/truetype/neodesk"
	mine="-uid 1001"
	runner_uid=$(id -u runner 2>/dev/null || true)
	[ -n "$runner_uid" ] && mine="$mine -o -uid $runner_uid"
	find $folders -maxdepth 0 -type d \\( $mine \\) -exec chown -h root:root {} + 2>/dev/null || true
	find $files -maxdepth 0 \\( $mine \\) -exec chown -h root:root {} + 2>/dev/null || true
	find $own \\( $mine \\) -exec chown -h root:root {} + 2>/dev/null || true
	if command -v restorecon >/dev/null 2>&1; then
		find $folders -maxdepth 0 -type d -exec restorecon -F {} + 2>/dev/null || true
		find $files -maxdepth 0 -exec restorecon -F {} + 2>/dev/null || true
		find $own -exec restorecon -F {} + 2>/dev/null || true
	fi
}

post_install() {
  neodesk_restore_system_folders
  /usr/bin/neodesk --new-install || { failed="neodesk: the new install was not noted, it counts as an update"; echo "$failed" >&2; logger -t neodesk "$failed" >/dev/null 2>&1 || :; }
  service_hint
}

service_hint() {
  echo "==> NeoDesk needs its service to accept connections to this computer."
  echo "==> To start it now and on every boot: sudo systemctl enable --now neodesk"
}

post_upgrade() {
  neodesk_restore_system_folders
  systemctl -q is-enabled neodesk.service 2>/dev/null || service_hint
  # The pacman hook 30-systemd-restart-marked restarts marked services.
  ! systemctl -q is-active neodesk.service 2>/dev/null \\
    || systemctl set-property neodesk.service Markers=needs-restart
}

pre_remove() {
  # Stop the service first, or its next tick puts the rules back; then lift the
  # isolation while the program is still here, so the computer has its network
  # back at once and after a restart.
  systemctl stop neodesk.service >/dev/null 2>&1 || :
  /usr/bin/neodesk --lift-resource-rules || :
  /usr/bin/neodesk --remove-fleet-resources || :
  /usr/bin/neodesk --purge-data-protection || :
}

post_remove() {
  # A managed join (sudo neodesk --join) leaves two files in /etc/neodesk.
  # Take Desktop's own along (product=desktop) and the service key.
  if grep -qi '^product=desktop$' /etc/neodesk/neodesk-install.txt 2>/dev/null; then
    rm -f /etc/neodesk/neodesk-install.txt || :
  fi
  rm -f /etc/neodesk/service-key || :
  rmdir /etc/neodesk 2>/dev/null || :
  # Lift the isolation when no NeoDesk program is left, as the deb's postrm
  # does: pre_remove's --lift-resource-rules can't run when the program is
  # broken (a missing library after a partial upgrade), so the live table, the
  # boot script and the isolation unit go here too, and the enable link with it.
  if [ ! -x /usr/share/neodesk/neodesk ] && [ ! -x /usr/bin/neodesk ]; then
    command -v nft >/dev/null 2>&1 && nft delete table inet neodesk_isolation 2>/dev/null || true
    rm -f /var/lib/neodesk-isolation/isolation.nft || true
    rmdir /var/lib/neodesk-isolation 2>/dev/null || true
    systemctl disable neodesk-isolation >/dev/null 2>&1 || true
    rm -f /usr/lib/systemd/system/neodesk-isolation.service || true
    systemctl daemon-reload >/dev/null 2>&1 || true
  fi
}
"""


def quoted(items):
    return " ".join(f"'{i}'" for i in items)


def source_name(arch):
    return "neodesk-${pkgver}-linux-%s.deb" % arch


def pkgbuild(version, repo, sums):
    url_base = f"https://github.com/{repo}/releases/download/desktop-v${{pkgver}}"
    lines = [
        f"# Maintainer: {MAINTAINER}",
        "# Written by packaging/aur/make_pkgbuild.py in neodeskapp/neodesk-client",
        "",
        f"pkgname={PKGNAME}",
        f"pkgver={version}",
        "pkgrel=1",
        f'pkgdesc="{PKGDESC}"',
        f"arch=({quoted(ARCHES)})",
        f'url="{URL}"',
        f"license=({quoted(LICENSES)})",
        "depends=(",
        *[f"  '{d}'" for d in DEPENDS],
        ")",
        "optdepends=(",
        *[f"  '{d}'" for d in OPTDEPENDS],
        ")",
        f"makedepends=({quoted(MAKEDEPENDS)})",
        "provides=('neodesk')",
        "conflicts=('neodesk')",
        f"options=({quoted(OPTIONS)})",
        f"install={PKGNAME}.install",
    ]
    for arch in ARCHES:
        name = source_name(arch)
        lines.append(f'source_{arch}=("{name}::{url_base}/{name}")')
    for arch in ARCHES:
        lines.append(f"sha256sums_{arch}=('{sums[arch]}')")
    lines += [
        "",
        "package() {",
        '  bsdtar -xf data.tar.xz -C "${pkgdir}"',
        '  install -d "${pkgdir}/usr/bin"',
        '  ln -s /usr/share/neodesk/neodesk "${pkgdir}/usr/bin/neodesk"',
        '  install -Dm644 "${pkgdir}/usr/share/neodesk/files/systemd/neodesk.service" \\',
        '    "${pkgdir}/usr/lib/systemd/system/neodesk.service"',
        "  # The boot-isolation unit; the service turns it on when it isolates.",
        '  install -Dm644 "${pkgdir}/usr/share/neodesk/files/systemd/neodesk-isolation.service" \\',
        '    "${pkgdir}/usr/lib/systemd/system/neodesk-isolation.service"',
        '  install -Dm644 "${pkgdir}/usr/lib/neodesk/LICENSE.libdrmtap" \\',
        '    "${pkgdir}/usr/share/licenses/${pkgname}/LICENSE.libdrmtap"',
        "  ln -s /usr/share/neodesk/THIRD-PARTY-LICENSES.txt \\",
        '    "${pkgdir}/usr/share/licenses/${pkgname}/THIRD-PARTY-LICENSES.txt"',
        "  # The Flutter plugins carry a RUNPATH of the build machine; their",
        "  # libraries are next to them.",
        '  for f in "${pkgdir}"/usr/share/neodesk/lib/*.so; do',
        '    case "$(patchelf --print-rpath "${f}")" in',
        "      /*) patchelf --set-rpath '$ORIGIN' \"${f}\" ;;",
        "    esac",
        "  done",
        "  # Empty in the Debian package",
        '  find "${pkgdir}/usr/share" -depth -type d -empty -delete',
        "}",
    ]
    return "\n".join(lines) + "\n"


def srcinfo(version, repo, sums):
    """The .SRCINFO that makepkg --printsrcinfo prints for the PKGBUILD."""
    url_base = f"https://github.com/{repo}/releases/download/desktop-v{version}"
    lines = [
        f"pkgbase = {PKGNAME}",
        f"\tpkgdesc = {PKGDESC}",
        f"\tpkgver = {version}",
        "\tpkgrel = 1",
        f"\turl = {URL}",
        f"\tinstall = {PKGNAME}.install",
        *[f"\tarch = {a}" for a in ARCHES],
        *[f"\tlicense = {li}" for li in LICENSES],
        *[f"\tmakedepends = {d}" for d in MAKEDEPENDS],
        *[f"\tdepends = {d}" for d in DEPENDS],
        *[f"\toptdepends = {d}" for d in OPTDEPENDS],
        "\tprovides = neodesk",
        "\tconflicts = neodesk",
        *[f"\toptions = {o}" for o in OPTIONS],
    ]
    for arch in ARCHES:
        name = source_name(arch).replace("${pkgver}", version)
        lines.append(f"\tsource_{arch} = {name}::{url_base}/{name}")
        lines.append(f"\tsha256sums_{arch} = {sums[arch]}")
    lines += ["", f"pkgname = {PKGNAME}"]
    return "\n".join(lines) + "\n"


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--tag", required=True)
    p.add_argument("--repo", default=DEFAULT_REPO)
    p.add_argument("--out", required=True)
    p.add_argument("--download-dir", default="")
    args = p.parse_args()

    _, version = stable_release(args.tag, args.repo, False, "the AUR")
    d = args.download_dir or os.path.join(args.out, "download")
    debs = {arch: f"neodesk-{version}-linux-{arch}.deb" for arch in ARCHES}
    download(args.tag, args.repo, d)
    all_sums = verify_sums(d, debs.values())
    sums = {arch: all_sums[name] for arch, name in debs.items()}

    folder = os.path.join(args.out, PKGNAME)
    write(os.path.join(folder, "PKGBUILD"), pkgbuild(version, args.repo, sums))
    write(os.path.join(folder, f"{PKGNAME}.install"), INSTALL)
    write(os.path.join(folder, ".SRCINFO"), srcinfo(version, args.repo, sums))
    print(folder)


if __name__ == "__main__":
    main()
