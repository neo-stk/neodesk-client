#!/usr/bin/env python3
"""Check the source-level launcher and installer contract for desktop builds."""

from pathlib import Path
import os
import plistlib
import re
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]


def read(relative: str) -> str:
    return (ROOT / relative).read_text(encoding="utf-8")


def require(relative: str, text: str, needle: str) -> None:
    if needle not in text:
        failures.append(f"{relative}: missing {needle!r}")


def exists(relative: str) -> bool:
    return (ROOT / relative).exists()


failures: list[str] = []

linux_cmake = read("flutter/linux/CMakeLists.txt")
require("flutter/linux/CMakeLists.txt", linux_cmake, 'set(BINARY_NAME "neodesk")')

# The Linux packages install next to a stock RustDesk: their own package
# name, files, service and icons, and no package relation to rustdesk.
LINUX_PACKAGING = (
    "build.py",
    "res/DEBIAN/postinst",
    "res/DEBIAN/postrm",
    "res/DEBIAN/preinst",
    "res/DEBIAN/prerm",
    "res/rpm.spec",
    "res/rpm-suse.spec",
    "res/rpm-flutter.spec",
    "res/rpm-flutter-suse.spec",
    "res/PKGBUILD",
    "res/pacman_install",
    "res/neodesk.service",
    "res/neodesk-isolation.service",
    "res/neodesk.desktop",
    "res/neodesk-link.desktop",
    "flatpak/rustdesk.json",
    "flutter/linux/my_application.cc",
)
STOCK_RUSTDESK = (
    (r"(Conflicts|Replaces|Provides|Obsoletes|Breaks):\s*rustdesk\b", "a package relation to rustdesk"),
    (r"^\s*(conflicts|replaces|provides)=.*\brustdesk\b", "a package relation to rustdesk"),
    (r"\brustdesk\.service\b", "the rustdesk.service unit"),
    (r"\b(systemctl|service)\b.*\srustdesk(\s|;|$)", "a command on the rustdesk service"),
    (r"/usr/share/rustdesk\b|/app/share/rustdesk\b", "stock RustDesk's install folder"),
    (r"/usr/lib/rustdesk\b", "stock RustDesk's library folder"),
    (r"(?<!tmpdeb)/usr/bin/rustdesk\b|/app/bin/rustdesk\b", "stock RustDesk's command"),
    (r"\.config/rustdesk\b", "stock RustDesk's settings folder"),
    (r"applications/rustdesk(-link)?\.desktop", "stock RustDesk's desktop file"),
    (r"apps/rustdesk\.(png|svg)|Icon=rustdesk|\"rustdesk\", icons|rename-icon\": \"rustdesk", "stock RustDesk's icon"),
)
for relative in LINUX_PACKAGING:
    if not exists(relative):
        failures.append(f"{relative}: missing")
        continue
    for number, line in enumerate(read(relative).splitlines(), 1):
        for pattern, what in STOCK_RUSTDESK:
            if re.search(pattern, line):
                failures.append(f"{relative}:{number}: {what}: {line.strip()}")
for relative in ("res/rustdesk.service", "res/rustdesk-link.desktop", "res/rustdesk.desktop"):
    if exists(relative):
        failures.append(f"{relative}: stock RustDesk's name; NeoDesk ships its own")

# Package scripts also run where there is no systemd (containers, chroots) or
# no desktop-file-utils (minimal installs). A command that fails there fails
# the install: dnf5 calls the transaction failed, zypper exits 107. So every
# systemctl, update-desktop-database and fc-cache call is silenced and
# allowed to fail.
PACKAGE_SCRIPTS = (
    "res/DEBIAN/postinst",
    "res/DEBIAN/postrm",
    "res/DEBIAN/preinst",
    "res/DEBIAN/prerm",
    "res/rpm.spec",
    "res/rpm-suse.spec",
    "res/rpm-flutter.spec",
    "res/rpm-flutter-suse.spec",
    "res/pacman_install",
)
GUARDED = re.compile(r">\s*/dev/null\s+2>&1\s*\|\|\s*(:|true)$")
for relative in PACKAGE_SCRIPTS:
    for number, line in enumerate(read(relative).splitlines(), 1):
        code = line.split("#", 1)[0].strip()
        if re.search(r"(^|[\s;&|(])(systemctl|update-desktop-database|fc-cache)(\s|$)", code) and not GUARDED.search(code):
            failures.append(f"{relative}:{number}: add >/dev/null 2>&1 || : to {code!r}")

# The boot-isolation unit ships with both products, each build from its own
# copy; they must stay byte-identical so a switch between the products keeps
# the same unit.
if exists("res/neodesk-isolation.service") and exists("packaging/headless/neodesk-isolation.service"):
    if read("res/neodesk-isolation.service") != read("packaging/headless/neodesk-isolation.service"):
        failures.append(
            "res/neodesk-isolation.service and packaging/headless/neodesk-isolation.service differ"
        )

service = read("res/neodesk.service") if exists("res/neodesk.service") else ""
require("res/neodesk.service", service, "ExecStart=/usr/bin/neodesk --service")
# The service's processes in the person's session leave its control group
# where sudo registers a session (Fedora), so the unit stops them by name
require("res/neodesk.service", service, 'ExecStop=/usr/bin/pkill -f "^([^ ]*/)?neodesk --"')
# A crashed service comes back, as the Windows service and the macOS daemon
# do. "always" counts too: it also brings the service back after it ends
# itself on a server change (root_channel.rs end_for_another_server exits 0),
# which "on-failure" would not; a systemctl stop is a manual stop either way.
if not re.search(r"(?m)^Restart=(always|on-failure)$", service):
    failures.append("res/neodesk.service: missing 'Restart=always' (or 'Restart=on-failure')")

postinst = read("res/DEBIAN/postinst")
require("res/DEBIAN/postinst", postinst, "ln -f -s /usr/share/neodesk/neodesk /usr/bin/neodesk")
require("res/DEBIAN/postinst", postinst, "/usr/lib/systemd/system/neodesk.service")
require("res/DEBIAN/postinst", postinst, "systemctl enable neodesk")
# A new install is noted before the service starts, an upgrade isn't. When that
# fails, the package's output and the system log say so, and the install goes on
NEW_INSTALL = (
    '/usr/bin/neodesk --new-install || { failed="neodesk: the new install was not noted, it counts as an update"; '
    'echo "$failed" >&2; logger -t neodesk "$failed" >/dev/null 2>&1 || :; }'
)
for relative, condition in (
    ("res/DEBIAN/postinst", 'if [ -z "$2" ]; then'),
    ("res/rpm-flutter.spec", 'if [ "$1" = 1 ]; then'),
    ("res/rpm-flutter-suse.spec", 'if [ "$1" = 1 ]; then'),
    ("res/rpm.spec", 'if [ "$1" = 1 ]; then'),
    ("res/rpm-suse.spec", 'if [ "$1" = 1 ]; then'),
    ("res/pacman_install", "post_install() {"),
    ("packaging/aur/make_pkgbuild.py", "post_install() {"),
):
    text = read(relative)
    # The restore-system-folders call may sit between the guard and --new-install.
    if not re.search(re.escape(condition) + r"\s+(?:neodesk_restore_system_folders\s+)?" + re.escape(NEW_INSTALL), text) or text.count(NEW_INSTALL) != 1:
        failures.append(f"{relative}: a new install, and only that, runs {NEW_INSTALL}")
    elif text.index(NEW_INSTALL) > text.find("systemctl start neodesk") >= 0:
        failures.append(f"{relative}: the service starts before the new install is noted")
require("res/DEBIAN/prerm", read("res/DEBIAN/prerm"), "systemctl stop neodesk")
require("res/DEBIAN/postrm", read("res/DEBIAN/postrm"), "/root/.config/neodeskclient")

# An old one-line install left the system's folders owned by the build user
# (GHSA-fj22-xvv8-4863). Every package's install script gives them back to root
# with the same snippet; packaging/restore-system-folders.sh is the one copy
# and the others must match it word for word, on install and on update.
restore_match = re.search(
    r"neodesk_restore_system_folders\(\) \{.*?\n\}\n",
    read("packaging/restore-system-folders.sh"),
    re.S,
)
if not restore_match:
    failures.append("packaging/restore-system-folders.sh: no neodesk_restore_system_folders function")
else:
    restore_fn = restore_match.group(0)
    # relative, how many copies of the function the file holds, how many calls
    for relative, defs, calls in (
        ("res/DEBIAN/postinst", 1, 1),
        ("res/pacman_install", 1, 2),
        ("res/rpm-flutter.spec", 1, 1),
        ("res/rpm-flutter-suse.spec", 1, 1),
        ("res/rpm.spec", 1, 1),
        ("res/rpm-suse.spec", 1, 1),
        ("packaging/headless/build-packages.sh", 2, 2),
    ):
        text = read(relative)
        if restore_fn not in text:
            failures.append(f"{relative}: the restore-system-folders snippet does not match packaging/restore-system-folders.sh")
        if text.count("neodesk_restore_system_folders() {") != defs or text.count("neodesk_restore_system_folders") != defs + calls:
            failures.append(f"{relative}: restore-system-folders defined or called the wrong number of times")
    # The AUR .install is generated in Python; check the text it writes.
    import importlib.util
    _aur_spec = importlib.util.spec_from_file_location("neodesk_aur", ROOT / "packaging/aur/make_pkgbuild.py")
    _aur = importlib.util.module_from_spec(_aur_spec)
    _aur_spec.loader.exec_module(_aur)
    if restore_fn not in _aur.INSTALL:
        failures.append("packaging/aur/make_pkgbuild.py: the generated .install does not match packaging/restore-system-folders.sh")
    elif _aur.INSTALL.count("neodesk_restore_system_folders") != 3:
        failures.append("packaging/aur/make_pkgbuild.py: restore-system-folders called the wrong number of times in the .install")

desktop = read("res/neodesk.desktop")
require("res/neodesk.desktop", desktop, "Exec=neodesk %u")
require("res/neodesk.desktop", desktop, "StartupWMClass=neodesk")
require("res/neodesk.desktop", desktop, "Icon=neodesk")

link = read("res/neodesk-link.desktop")
require("res/neodesk-link.desktop", link, "TryExec=neodesk")
require("res/neodesk-link.desktop", link, "Exec=neodesk %u")
require("res/neodesk-link.desktop", link, "Icon=neodesk")
require("res/neodesk-link.desktop", link, "MimeType=x-scheme-handler/neodesk;")
# rustdesk:// is stock RustDesk's. A package file claiming it would take it
# from a stock RustDesk installed before or after, so no Linux package does.
for relative in LINUX_PACKAGING:
    if exists(relative) and "x-scheme-handler/rustdesk" in read(relative):
        failures.append(f"{relative}: claims rustdesk://, which is stock RustDesk's")
require(
    "flutter/linux/my_application.cc",
    read("flutter/linux/my_application.cc"),
    'gtk_icon_theme_load_icon(theme, "neodesk"',
)

build = read("build.py")
for needle in (
    "cp ../res/neodesk.desktop tmpdeb/usr/share/applications/neodesk.desktop",
    "cp ../res/neodesk-link.desktop tmpdeb/usr/share/applications/neodesk-link.desktop",
    "cp ../res/neodesk.service tmpdeb/usr/share/neodesk/files/systemd/",
    "tmpdeb/usr/share/icons/hicolor/256x256/apps/neodesk.png",
    "tmpdeb/usr/share/icons/hicolor/scalable/apps/neodesk.svg",
    "dpkg-deb -b tmpdeb neodesk.deb;",
    "Package: neodesk\n",
    "Contents/MacOS/enclave-key",
    "../src/attestation/macos/enclave_key.swift",
):
    require("build.py", build, needle)

for relative in ("res/rpm-flutter.spec", "res/rpm-flutter-suse.spec"):
    spec = read(relative)
    require(relative, spec, "Name:       neodesk")
    require(relative, spec, "ln -sf /usr/share/neodesk/neodesk /usr/bin/neodesk")
    require(relative, spec, "/usr/lib/systemd/system/neodesk.service")
    require(relative, spec, "systemctl enable neodesk")

# Desktop and Headless share /etc/neodesk/neodesk-install.txt and can follow
# one another, so removing one package must delete that file only when it is
# its own, by the product=desktop line, or it wipes the other product's server
# (neodeskapp/neodesk-client#977). This guards the removal scripts of both:
# whenever one deletes the file, it also reads that line to decide.
for relative in (
    "res/DEBIAN/postrm",
    "res/rpm-flutter.spec",
    "res/rpm-flutter-suse.spec",
    "res/rpm.spec",
    "res/rpm-suse.spec",
    "packaging/headless/build-packages.sh",
):
    if exists(relative):
        text = read(relative)
        removes = re.search(r"rm\b[^\n]*neodesk-install\.txt", text)
        guarded = re.search(r"grep[^\n]*product=desktop[^\n]*neodesk-install\.txt", text)
        if removes and not guarded:
            failures.append(f"{relative}: deletes neodesk-install.txt without a 'grep product=desktop' guard")

# The deb takes the managed file and the service key off on an uninstall, not
# only a purge, so it matches the rpm; otherwise an apt remove and reinstall
# would bring the old server back as manager (neodeskapp/neodesk-client#977).
postrm = read("res/DEBIAN/postrm")
if re.search(r"rm\b[^\n]*service-key", postrm) and not re.search(r"remove\s*\|\s*purge|remove\s*\)", postrm):
    failures.append("res/DEBIAN/postrm: takes the managed files off only on purge, not on an uninstall (remove)")

# Removing the deb takes the server's rights back by writing nd-allowed-server
# to 'none' in root's settings, so a later install over the kept settings is
# joined but not allowed. A deleted note would read as the first run of a
# version and allow the server that is set (neodeskapp/neodesk-client#977).
if "nd-allowed-server = 'none'" not in postrm:
    failures.append("res/DEBIAN/postrm: doesn't write nd-allowed-server to 'none' on an uninstall")

# A new install clears a leftover managed server in the program (--new-install
# calls server_rights::withdraw in root's home), never by editing a settings
# file in the script: a deleted note reads as the first run and re-allows the
# server that is set (neodeskapp/neodesk-client#977).
for relative in (
    "res/DEBIAN/postinst",
    "res/rpm.spec",
    "res/rpm-suse.spec",
    "res/rpm-flutter.spec",
    "res/rpm-flutter-suse.spec",
    "res/pacman_install",
    "packaging/aur/make_pkgbuild.py",
):
    if exists(relative) and re.search(r"sed[^\n]*nd-allowed-server", read(relative)):
        failures.append(f"{relative}: edits nd-allowed-server in the script; --new-install does it")

# Every package puts the service's unit where packages keep theirs, and
# tells systemd once it took the unit away again, so systemctl no longer
# lists a unit whose file is gone.
# The sciter packages (rpm.spec, rpm-suse.spec, PKGBUILD with
# pacman_install) too, although CI builds none of them.
UNIT_INSTALLERS = (
    "res/DEBIAN/postinst",
    "res/rpm-flutter.spec",
    "res/rpm-flutter-suse.spec",
    "res/rpm.spec",
    "res/rpm-suse.spec",
    "res/pacman_install",
)
for relative in UNIT_INSTALLERS:
    require(relative, read(relative), "/usr/lib/systemd/system/neodesk.service")
    for number, line in enumerate(read(relative).splitlines(), 1):
        code = line.split("#", 1)[0]
        if re.search(r"(^|\s)(cp|install)\s.*\s/etc/systemd/system/", code):
            failures.append(f"{relative}:{number}: the unit goes to /usr/lib/systemd/system")
for relative, section in (
    ("res/DEBIAN/prerm", None),
    ("res/rpm-flutter.spec", "%preun"),
    ("res/rpm-flutter-suse.spec", "%preun"),
    ("res/rpm.spec", "%preun"),
    ("res/rpm-suse.spec", "%preun"),
    ("res/pacman_install", "pre_remove()"),
):
    text = read(relative)
    if section and section.endswith("()"):
        # A function of a pacman install script, up to its closing brace
        text = text.split(f"\n{section} {{\n", 1)[-1].split("\n}", 1)[0]
    elif section:
        text = re.split(r"^%\w+", text.split(f"\n{section}\n", 1)[-1], maxsplit=1, flags=re.M)[0]
    removed = text.find("/usr/lib/systemd/system/neodesk.service")
    if removed < 0 or "systemctl daemon-reload" not in text[removed:]:
        failures.append(f"{relative}: run systemctl daemon-reload after removing the unit")
    # A unit that failed on its way out stays listed until reset-failed
    if "systemctl reset-failed neodesk" not in text[max(removed, 0):]:
        failures.append(f"{relative}: run systemctl reset-failed neodesk after removing the unit")

# An uninstall takes away what the console's resources set up
# (neodeskapp/neodesk-client#514). A service that is only switched off and an
# install over the app keep it, so the command stays apart from
# --lift-resource-rules, which they run too.
REMOVE_RESOURCES = "--remove-fleet-resources"
# And the Data protection rules the service kept (neo-stk/neodesk-client#660)
PURGE_RULES = "--purge-data-protection"
for relative, count in (
    ("res/DEBIAN/prerm", 1),
    ("res/rpm-flutter.spec", 1),
    ("res/rpm-flutter-suse.spec", 1),
    ("res/rpm.spec", 1),
    ("res/rpm-suse.spec", 1),
    ("res/pacman_install", 1),
    ("packaging/aur/make_pkgbuild.py", 1),
    ("packaging/headless/build-packages.sh", 2),
):
    pairs = re.findall(
        rf"--lift-resource-rules \|\| :\n\s*/usr/bin/neodesk {REMOVE_RESOURCES} \|\| :\n", read(relative)
    )
    if len(pairs) != count or read(relative).count(REMOVE_RESOURCES) != count:
        failures.append(f"{relative}: run {REMOVE_RESOURCES} on an uninstall, after --lift-resource-rules")
    pairs = re.findall(
        rf"{REMOVE_RESOURCES} \|\| :\n(?:\s*#[^\n]*\n)*\s*/usr/bin/neodesk {PURGE_RULES} \|\| :\n", read(relative)
    )
    if len(pairs) != count or read(relative).count(PURGE_RULES) != count:
        failures.append(f"{relative}: run {PURGE_RULES} on an uninstall, after {REMOVE_RESOURCES}")
if not re.search(r'if \[ "\$1" = remove \]; then\n[^\n]*lift[^\n]*\n[^\n]*' + REMOVE_RESOURCES, read("res/DEBIAN/prerm")):
    failures.append(f"res/DEBIAN/prerm: {REMOVE_RESOURCES} runs on an upgrade too")
# The MSI's own commands work as SYSTEM without the service, which
# TerminateProcesses ends before any deferred action runs
for action, after in (
    ("LiftResourceRules", "TryStopDeleteService"),
    ("RemoveFleetResources", "LiftResourceRules"),
    ("PurgeDataProtection", "RemoveFleetResources"),
):
    require(
        "res/msi/Package/Components/RustDesk.wxs",
        read("res/msi/Package/Components/RustDesk.wxs"),
        f'<Custom Action="{action}" After="{after}" Condition="Installed AND REMOVE=&quot;ALL&quot; AND NOT UPGRADINGPRODUCTCODE"/>',
    )
# The exe's script and install.ps1 run as an administrator, for whom only the
# service can do it, so before they stop it
for relative, first, then in (
    ("src/platform/windows.rs", "    {remove_fleet_resources}\n", "    {before_uninstall}\n"),
    ("packaging/headless/windows/install.ps1", REMOVE_RESOURCES, "    Stop-NeoDesk\n    Remove-Updater\n"),
):
    text = read(relative)
    if not 0 <= text.find(first) < text.find(then):
        failures.append(f"{relative}: ask the service to remove the resources before it is stopped")
# The rules only once it is stopped, or it fetches them again
for relative, first, then in (
    ("src/platform/windows.rs", "    {before_uninstall}\n", "    {purge_data_protection_cmd}\n"),
    ("packaging/headless/windows/install.ps1", "    Stop-NeoDesk\n    Remove-Updater\n", PURGE_RULES),
):
    text = read(relative)
    if not 0 <= text.find(first) < text.find(then):
        failures.append(f"{relative}: remove the Data protection rules after the service is stopped")
for relative in ("src/platform/linux.rs", "src/platform/macos.rs"):
    if REMOVE_RESOURCES in read(relative):
        failures.append(f"{relative}: switching the service off keeps the resources")
# On a Mac that is the uninstall: the pairing goes too, so no server could take
# the resources away later (neo-stk/neodesk-client#646)
if f'--lift-resource-rules keep-drive-log || true; \\"$program\\" {REMOVE_RESOURCES} || true;' not in read("src/platform/privileges_scripts/uninstall.scpt"):
    failures.append(f"src/platform/privileges_scripts/uninstall.scpt: run {REMOVE_RESOURCES} after --lift-resource-rules")

flatpak = read("flatpak/rustdesk.json")
require("flatpak/rustdesk.json", flatpak, '"command": "neodesk"')
require("flatpak/rustdesk.json", flatpak, "/app/share/neodesk/neodesk")
require("flatpak/rustdesk.json", flatpak, "/app/share/metainfo/sk.neode.neodesk.metainfo.xml")

pkgbuild = read("res/PKGBUILD")
require("res/PKGBUILD", pkgbuild, 'install -Dm 755 "${HBB}/target/release/rustdesk" "${pkgdir}/usr/share/neodesk/neodesk"')

preprocess = read("res/msi/preprocess.py")
require("res/msi/preprocess.py", preprocess, 'default="NeoDesk Desktop"')
require("res/msi/preprocess.py", preprocess, '"neodesk.exe"')
require("res/msi/preprocess.py", preprocess, 'UriScheme="neodesk"')
# The MSI refuses Windows before 10 with its own message: the app is built
# with a Rust that doesn't run there.
package_wxs = read("res/msi/Package/Package.wxs")
require("res/msi/Package/Package.wxs", package_wxs, 'Name="CurrentMajorVersionNumber"')
require("res/msi/Package/Package.wxs", package_wxs, '<Launch Condition="Installed OR WINDOWS_MAJOR_VERSION" Message="!(loc.WindowsTooOld)" />')
for wxl in ("res/msi/Package/Language/Package.en-us.wxl", "res/msi/Package/Language/Package.de-de.wxl"):
    require(wxl, read(wxl), '<String Id="WindowsTooOld" Value="[ProductName] ')
regs = read("res/msi/Package/Components/Regs.wxs")
# neodesk:// is settled by the app (--settle-links), not a component that
# either app's removal would delete next to the other (neodesk#812)
if 'Key="$(var.UriScheme)"' in regs:
    failures.append("res/msi/Package/Components/Regs.wxs: registers neodesk:// as a component, which removing either app deletes")
# The MSI takes rustdesk:// only by the rule in link_schemes.rs, through the
# client, and never as a component it would remove whatever it points at.
if "$(var.LegacyUriScheme)" in regs:
    failures.append("res/msi/Package/Components/Regs.wxs: registers rustdesk:// unconditionally")
msi_components = read("res/msi/Package/Components/RustDesk.wxs")
for needle in ('ExeCommand="--claim-rustdesk-scheme"', 'ExeCommand="--release-rustdesk-scheme"',
               '<Custom Action="ClaimRustDeskScheme"', '<Custom Action="ReleaseRustDeskScheme"',
               # The person's own neodesk:// entry goes with the app (HKCU overrides HKCR)
               'ExeCommand="--release-user-uri-schemes"', '<Custom Action="ReleaseUserUriSchemes"',
               # neodesk:// and the marker font next to the other NeoDesk app
               'ExeCommand="--settle-links"', '<Custom Action="SettleLinks"',
               'ExeCommand="--settle-links-leaving"', '<Custom Action="SettleLinksLeaving"'):
    require("res/msi/Package/Components/RustDesk.wxs", msi_components, needle)
# A pause (stop-service) keeps the service: the running service refuses
# connections itself. So every install, repair and update creates and starts
# the service, whatever stop-service says in the installing user's or the
# service's settings, and keeps the tray's startup link.
for action in ("CreateStartService", "CreateStartService.SetParam"):
    found = re.search(rf'<Custom Action="{re.escape(action)}"[^>]*Condition="([^"]*)"', msi_components)
    if not found:
        failures.append(f"res/msi/Package/Components/RustDesk.wxs: {action} is not scheduled")
    elif "STOP_SERVICE" in found.group(1):
        failures.append(f"res/msi/Package/Components/RustDesk.wxs: {action} is skipped on a paused client: {found.group(1)}")
if '<Custom Action="TryDeleteStartupShortcut"' in msi_components:
    failures.append("res/msi/Package/Components/RustDesk.wxs: removes the tray's startup link on a paused client")
# The tray never runs elevated or in session 0 (L540, L528): the installer
# starts no tray, since it would run with the installer's token. The service
# the install starts brings up the tray in the signed-in person's session as
# that person, also on a paused client.
for line in msi_components.splitlines():
    if "<CustomAction " in line and "--tray" in line:
        failures.append(f"res/msi/Package/Components/RustDesk.wxs: the installer starts the tray: {line.strip()}")
if '<Custom Action="LaunchAppTray"' in msi_components or "LAUNCH_TRAY_APP" in msi_components:
    failures.append("res/msi/Package/Components/RustDesk.wxs: LaunchAppTray is scheduled again")
if "LAUNCH_TRAY_APP" in read("res/msi/Package/Fragments/AddRemoveProperties.wxs"):
    failures.append("res/msi/Package/Fragments/AddRemoveProperties.wxs: LAUNCH_TRAY_APP has no action any more")
windows_rs = read("src/platform/windows.rs")
bring_back = re.search(r"\nfn bring_back_tray\(.*?\n}\n", windows_rs, re.S)
if not bring_back:
    failures.append("src/platform/windows.rs: the service does not bring up the tray (bring_back_tray)")
else:
    if 'run_exe_in_session(' not in bring_back.group(0) or '"--tray"' not in bring_back.group(0):
        failures.append("src/platform/windows.rs: bring_back_tray does not start --tray in the person's session")
    if "stop-service" in bring_back.group(0):
        failures.append("src/platform/windows.rs: the service starts no tray on a paused client")
if "bring_back_tray(session_id" not in windows_rs:
    failures.append("src/platform/windows.rs: the service loop never calls bring_back_tray")
after_install = re.search(r"\nfn run_after_run_cmds\(.*?\n}\n", windows_rs, re.S)
if not after_install:
    failures.append("src/platform/windows.rs: run_after_run_cmds is missing")
else:
    body = after_install.group(0)
    if "stop-service" in body:
        failures.append("src/platform/windows.rs: the exe install starts no tray on a paused client")
    # The exe install runs elevated: it starts a tray only when no service
    # runs to start it as the person
    if '"--tray"' in body and "if !is_self_service_running()" not in body:
        failures.append("src/platform/windows.rs: the exe install starts the tray itself while the service runs")
if "LAUNCH_TRAY_APP" in read("src/platform/windows/verified_update.rs"):
    failures.append("src/platform/windows/verified_update.rs: passes LAUNCH_TRAY_APP, which has no action any more")
require("src/platform/windows.rs", windows_rs, "legacy_uri_scheme = add_rustdesk_scheme_commands(&nested_exe)")
require("src/platform/windows.rs", windows_rs, "link_schemes::may_claim_rustdesk_scheme(")
require("res/msi/Package/Components/RustDesk.wxs", read("res/msi/Package/Components/RustDesk.wxs"), 'Name="$(var.Executable)"')

# The MSI's licence page is the repository's LICENCE (AGPL-3.0), and the
# signature names the product, which is what UAC shows for a signed MSI.
licence = subprocess.run(
    [sys.executable, str(ROOT / "res" / "msi" / "license_rtf.py"), "--check"],
    capture_output=True,
    text=True,
)
if licence.returncode != 0:
    failures.append(f"res/msi/Package/License.rtf: {(licence.stdout + licence.stderr).strip()}")
licence_rtf = read("res/msi/Package/License.rtf")
for needle in ("GNU AFFERO GENERAL PUBLIC LICENSE", "https://github.com/neodeskapp/neodesk-client"):
    require("res/msi/Package/License.rtf", licence_rtf, needle)
if "Privacy" in licence_rtf or "rustdesk.com" in licence_rtf:
    failures.append("res/msi/Package/License.rtf: still RustDesk's privacy policy")
require("res/msi/preprocess.py", preprocess, "license_rtf.licence_rtf(")

# The MSI's pages carry NeoDesk's own images, never WiX's red default
# artwork: preprocess.py points WixUIDialogBmp and WixUIBannerBmp at the
# bitmaps in Package/Branding (a customer's own in Package/Resources win).
require("res/msi/preprocess.py", preprocess, 'for folder in ("Resources", "Branding"):')
for name, size in (("WixUIDialogBmp", (493, 312)), ("WixUIBannerBmp", (493, 58))):
    relative = f"res/msi/Package/Branding/{name}.bmp"
    if not exists(relative):
        failures.append(f"{relative}: missing, so the MSI shows WiX's default {name}")
        continue
    head = (ROOT / relative).read_bytes()[:26]
    width, height = int.from_bytes(head[18:22], "little"), abs(int.from_bytes(head[22:26], "little", signed=True))
    if head[:2] != b"BM" or width * size[1] != height * size[0] or width < size[0]:
        failures.append(f"{relative}: not a {size[0]} x {size[1]} bitmap (or a larger one of that shape): {width} x {height}")
msi_ui = read("res/msi/Package/UI/MyInstallDlg.wxs")
require("res/msi/Package/UI/MyInstallDlg.wxs", msi_ui, '<DialogRef Id="MyExitDialog" />')
if 'Dialog="ExitDialog"' in msi_ui:
    failures.append("res/msi/Package/UI/MyInstallDlg.wxs: uses WiX's stock finish page")
exit_dialog = read("res/msi/Package/UI/MyExitDlg.wxs") if exists("res/msi/Package/UI/MyExitDlg.wxs") else ""
# The finish page tells a removal by the mode the Remove button set: REMOVE
# lives in the execute sequence and never reaches the UI.
for needle in ('Property="NDOPENAPP"', 'Event="DoAction" Value="LaunchApp"', "!(loc.MyExitDlgRunning)",
               'ShowCondition="Installed AND WixUI_InstallMode=&quot;Remove&quot;"'):
    require("res/msi/Package/UI/MyExitDlg.wxs", exit_dialog, needle)
# A paused client gets its service and tray like any other, so the finish
# page doesn't send it to the Start menu.
if "NdConnectionsOff" in exit_dialog:
    failures.append("res/msi/Package/UI/MyExitDlg.wxs: says a paused client isn't running")
# The progress page names every custom action's step in words.
named = set(re.findall(r'<ProgressText Action="([^"]+)"', msi_ui))
for relative in ("res/msi/Package/Components/RustDesk.wxs", "res/msi/Package/Package.wxs"):
    for action in re.findall(r'<Custom Action="([^"]+)"', read(relative)):
        if action != "BlockSelfInstalledApp" and action not in named:
            failures.append(f"{relative}: the progress page would show the action name {action}")
msi_strings = read("res/msi/Package/Language/Package.en-us.wxl")
for needle in ('Id="WelcomeDlgTitle"', 'Id="ProgressTextGenerateScript"', 'Id="MyExitDlgOpen"', 'Id="MsiRMFilesInUseTitle"'):
    require("res/msi/Package/Language/Package.en-us.wxl", msi_strings, needle)
sign_action = read(".github/actions/sign-windows/action.yml")
require(".github/actions/sign-windows/action.yml", sign_action, "description: ${{ inputs.description }}")
require(".github/actions/sign-windows/action.yml", sign_action, "--name")
flutter_build = read(".github/workflows/flutter-build.yml")
require(".github/workflows/flutter-build.yml", flutter_build, "description: ${{ env.WINDOWS_SIGNING_DESCRIPTION }}")

# A signed build signs, notarises and checks the app and the dmg before they
# are packed and uploaded; signing after the upload left the release with
# the unsigned dmg.
mac_upload = flutter_build.find("name: neodesk-unsigned-macos-${{ matrix.job.arch }}")
mac_sign = flutter_build.find("name: Sign and notarise the app")
mac_dmg_sign = flutter_build.find('"${SIGN_SCRIPT}" sign-dmg', mac_sign)
mac_verify = flutter_build.find('"${SIGN_SCRIPT}" verify', mac_sign)
after_upload = flutter_build[mac_upload:flutter_build.find("build-rustdesk-linux:")]
if (mac_upload < 0 or mac_sign < 0 or mac_sign > mac_upload or not 0 <= mac_dmg_sign < mac_upload
        or not 0 <= mac_verify < mac_upload
        or any(step in after_upload for step in ("sign-app", "sign-dmg", "notarize", "codesign --force"))):
    failures.append(".github/workflows/flutter-build.yml: the macOS app is signed after its artifact is uploaded")

mac_xcconfig = read("flutter/macos/Runner/Configs/AppInfo.xcconfig")
require("flutter/macos/Runner/Configs/AppInfo.xcconfig", mac_xcconfig, "PRODUCT_NAME = NeoDesk Desktop")
# The bundle is "<app name>.app" in the project too (the target's settings win
# over the xcconfig), and the Companion's build renames all of it.
mac_project = read("flutter/macos/Runner.xcodeproj/project.pbxproj")
if mac_project.count('PRODUCT_NAME = "NeoDesk Desktop";') != 3 or "NeoDesk Client" in mac_project:
    failures.append("flutter/macos/Runner.xcodeproj/project.pbxproj: the bundle is not named NeoDesk Desktop")
require(".github/workflows/flutter-build.yml", flutter_build, "perl -pi -e 's/NeoDesk Desktop/$ENV{APP_DISPLAY_NAME}/g'")
require(".github/workflows/flutter-build.yml", flutter_build, "'NeoDesk Companion' || 'NeoDesk Desktop'")
require(".github/workflows/flutter-build.yml", flutter_build, 'python preprocess.py --arp -d ../../rustdesk --app-name "${{ env.APP_DISPLAY_NAME }}"')
if "NeoDesk Client.app" in flutter_build:
    failures.append(".github/workflows/flutter-build.yml: packs NeoDesk Client.app")
require(
    "flutter/macos/Runner/Configs/AppInfo.xcconfig",
    mac_xcconfig,
    "PRODUCT_BUNDLE_IDENTIFIER = sk.neode.neodesk",
)
mac_plist = read("flutter/macos/Runner/Info.plist")
require("flutter/macos/Runner/Info.plist", mac_plist, "<string>neodesk</string>")
# Launch Services picks an unspecified app when two claim one scheme, so the
# Mac app declares only its own.
if "<string>rustdesk</string>" in mac_plist:
    failures.append("flutter/macos/Runner/Info.plist: declares rustdesk://, which is stock RustDesk's")
macos_runtime = read("src/platform/macos.rs")
# The jobs' names, the Companion's own since neodesk#812
job_names = read("src/platform/macos/job_names.rs")
require("src/platform/macos/job_names.rs", job_names, 'format!("/Library/LaunchDaemons/{}.plist", daemon_label(stem))')
# launchd starts a program of the app, not a shell: macOS names what it starts
# under Login Items. That one starts the service in the copy only root can change
# (src/platform/macos/service_copy.rs), never the one in the app itself.
mac_daemon = read("src/platform/privileges_scripts/daemon.plist")
mac_arguments = plistlib.loads(mac_daemon.encode())["ProgramArguments"]
if mac_arguments != ["/Library/Application Support/RustDesk/service", "--start", "/Library/Application Support/RustDesk/Applications/RustDesk.app/Contents/MacOS/service"]:
    failures.append("src/platform/privileges_scripts/daemon.plist: launchd does not start the service binary of the copy")
require("src/platform/macos/job_names.rs", job_names, 'format!("/Library/LaunchAgents/{}.plist", agent_label(stem))')

release = read(".github/workflows/neodesk-desktop-release.yml")
require(".github/workflows/neodesk-desktop-release.yml", release, "pattern: neodesk-unsigned-macos-*")
require(".github/workflows/neodesk-desktop-release.yml", release, "scripts/collect_desktop_dist.sh collect")
collect = read("scripts/collect_desktop_dist.sh")
require("scripts/collect_desktop_dist.sh", collect, 'neodesk-unsigned-macos-${arch}')

# Package metadata names NeoDesk, and a pre-release keeps its suffix: in the
# client (hbb_common's release_version) and in each package format.
CONTACT = "NeoDesk <security@neode.sk>"
HOMEPAGE = "https://neode.sk"
require(".github/workflows/neodesk-desktop-release.yml", release, "version: ${{ needs.prepare.outputs.version }}")
require(".github/workflows/flutter-build.yml", flutter_build, "NEODESK_RELEASE_VERSION: ${{ inputs.version }}")
# The Linux container runs cargo without the job's environment, so the build
# variables reach it through dockerRunArgs --env (by name, no values in the log).
require(".github/workflows/flutter-build.yml", flutter_build, "--env NEODESK_RELEASE_VERSION")
require(".github/workflows/flutter-build.yml", flutter_build, "--env NEODESK_GENERIC_SUPPORT")
require(".github/workflows/flutter-build.yml", flutter_build, "--env NEODESK_SUPPORT_CONFIG_B64")
require(".github/workflows/flutter-build.yml", flutter_build, "--env NEODESK_COMPANION_VERSION")
require(".github/workflows/flutter-build.yml", flutter_build, "python3 ./build.py --print-package-version")
import importlib.util

spec = importlib.util.spec_from_file_location("neodesk_build", ROOT / "build.py")
build_module = importlib.util.module_from_spec(spec)
saved_environ = dict(os.environ)
try:
    spec.loader.exec_module(build_module)
    for release, expected in (
        ("1.5.0-rc.4", "1.5.0~rc.4"),
        ("1.5.0-dev.42", "1.5.0~dev.42"),
        ("", "1.5.0"),
        ("1.6.0-rc.1", "1.5.0"),
    ):
        os.environ["NEODESK_RELEASE_VERSION"] = release
        got = build_module.package_version(build_module.release_version("1.5.0"))
        if got != expected:
            failures.append(f"build.py: package version for {release!r} is {got!r}, not {expected!r}")
    os.environ["NEODESK_RELEASE_VERSION"] = "1.5.0-rc.4"
    control = build_module.control_file_content("1.5.0")
    for needle in ("Version: 1.5.0~rc.4\n", f"Maintainer: {CONTACT}\n", f"Homepage: {HOMEPAGE}\n"):
        require("build.py (deb control)", control, needle)
    if "rustdesk" in control.lower():
        failures.append("build.py (deb control): still names rustdesk")
except Exception as err:  # an old build.py has none of these functions
    failures.append(f"build.py: {type(err).__name__}: {err}")
finally:
    os.environ.clear()
    os.environ.update(saved_environ)
for relative in ("res/rpm-flutter.spec", "res/rpm-flutter-suse.spec", "res/rpm.spec", "res/rpm-suse.spec"):
    spec_text = read(relative)
    require(relative, spec_text, f"Vendor:     {CONTACT}")
    require(relative, spec_text, f"URL:        {HOMEPAGE}")
    require(relative, spec_text, "License:    AGPL-3.0-only")
for link in ("https://github.com/rustdesk/rustdesk", "https://github.com/rustdesk/rustdesk/issues/"):
    if f'"v": "{link}"' in preprocess:
        failures.append(f"res/msi/preprocess.py: the MSI's support links still point at {link}")
require("res/msi/preprocess.py", preprocess, 'g_version.split("-", 1)[0]')

# Every install puts the marker font on the computer, so the console's
# support page can tell that NeoDesk is installed: the packages ship it into
# the system's fonts, the MSI and the exe install into the Fonts folder.
MARKER_FONT = "res/marker-font/NeoDeskMarker.ttf"
if not exists(MARKER_FONT):
    failures.append(f"{MARKER_FONT}: missing")
elif "NeoDesk Marker".encode("utf-16-be") not in (ROOT / MARKER_FONT).read_bytes():
    failures.append(f"{MARKER_FONT}: not the NeoDesk Marker font the support page measures")
LINUX_FONT = "/usr/share/fonts/truetype/neodesk/NeoDeskMarker.ttf"
if build.count("cp ../res/marker-font/NeoDeskMarker.ttf tmpdeb/usr/share/fonts/truetype/neodesk/") != 2:
    failures.append("build.py: both deb builds copy the marker font into /usr/share/fonts/truetype/neodesk")
for relative in ("res/rpm.spec", "res/rpm-suse.spec", "res/rpm-flutter.spec", "res/rpm-flutter-suse.spec"):
    spec_text = read(relative)
    require(relative, spec_text, f'install -Dm 644 $HBB/{MARKER_FONT} "%{{buildroot}}{LINUX_FONT}"')
    require(relative, spec_text, f"\n{LINUX_FONT}\n")
    require(relative, spec_text, "fc-cache >/dev/null 2>&1 || :")
require("res/PKGBUILD", pkgbuild, f'install -Dm 644 $HBB/{MARKER_FONT} "${{pkgdir}}{LINUX_FONT}"')
require("res/pacman_install", read("res/pacman_install"), "fc-cache >/dev/null 2>&1 || :")
require("res/DEBIAN/postinst", postinst, "fc-cache >/dev/null 2>&1 || :")
require("res/msi/preprocess.py", preprocess, '"../marker-font/NeoDeskMarker.ttf"')
font_component = re.search(r'<StandardDirectory Id="FontsFolder">.*?</StandardDirectory>', msi_components, re.S)
if not font_component or r'Source="Resources\NeoDeskMarker.ttf" TrueType="yes"' not in font_component.group(0):
    failures.append("res/msi/Package/Components/RustDesk.wxs: the MSI does not install the marker font into FontsFolder")
require("res/msi/Package/Components/RustDesk.wxs", msi_components, '<ComponentRef Id="App.MarkerFont" />')
require("src/platform/windows.rs", windows_rs, "install_commands::remove_marker_font()")
# The exe's install and its update copy the font from a file that goes along
# with the script. The copy is skipped when the file isn't there, so a script
# without it would install no font and say nothing.
for name, commands, handed_over in (
    ("install_me_with", "let (marker_font, marker_font_file) = add_marker_font_commands()?;", "                    marker_font_file,\n"),
    ("update_me_with", "let (commands, file) = add_marker_font_commands()?;\n        files.push(file);\n        commands\n", "InstallCommands { script: cmds, files }"),
):
    body = re.search(rf"\n(?:pub )?fn {name}\(.*?\n}}\n", windows_rs, re.S)
    if not body:
        failures.append(f"src/platform/windows.rs: {name} is missing")
        continue
    for needle in (commands, "marker_font: &marker_font,", handed_over):
        require(f"src/platform/windows.rs, {name}", body.group(0), needle)
# Antivirus programs end installers that use these (neo-stk/neodesk#1276)
for path in [ROOT / "src/platform/windows.rs", *sorted((ROOT / "src/platform/windows").rglob("*.rs"))]:
    relative = path.relative_to(ROOT).as_posix()
    if re.search(r"certutil|findstr", read(relative)):
        failures.append(f"{relative}: uses certutil or findstr")
# The service step answers a setup script without the libraries of the window
require("flutter/windows/CMakeLists.txt", read("flutter/windows/CMakeLists.txt"), "/DELAYLOAD:flutter_windows.dll")
require("flutter/windows/CMakeLists.txt", read("flutter/windows/CMakeLists.txt"), "/DELAYLOAD:$<TARGET_FILE_NAME:${PLUGIN}_plugin>")
# The app limits the search for libraries, so without this no window opens
require("flutter/windows/runner/main.cpp", read("flutter/windows/runner/main.cpp"), '#include "delay_load.h"')
require("src/core_main.rs", read("src/core_main.rs"), "crate::platform::macos::ensure_marker_font();")

# The rename of 2026-11-29 ("NeoDesk Client" to NeoDesk Desktop, "NeoDesk
# Support Agent" to NeoDesk Companion). Windows takes an MSI for an update of
# the installed product only when it has the same upgrade code, which
# preprocess.py derives from the old names; with another code it installs
# the new app next to the old one, and both services run.
import uuid

preprocess_spec = importlib.util.spec_from_file_location("neodesk_msi_preprocess", ROOT / "res/msi/preprocess.py")
preprocess_module = importlib.util.module_from_spec(preprocess_spec)
try:
    preprocess_spec.loader.exec_module(preprocess_module)
    for new, old in (("NeoDesk Desktop", "NeoDesk Client"), ("NeoDesk Companion", "NeoDesk Support Agent")):
        got = preprocess_module.upgrade_code_of(new)
        want = uuid.uuid5(uuid.NAMESPACE_OID, old + ".exe")
        if got != want:
            failures.append(f"res/msi/preprocess.py: the upgrade code of {new} is {got}, not {old}'s {want}")
    # Every other app name (custom clients, the RDAPPNAM template) keeps its own.
    if preprocess_module.upgrade_code_of("RDAPPNAM") != uuid.uuid5(uuid.NAMESPACE_OID, "RDAPPNAM.exe"):
        failures.append("res/msi/preprocess.py: the template's upgrade code changed")
except Exception as err:
    failures.append(f"res/msi/preprocess.py: {type(err).__name__}: {err}")
includes_lines = ("LegacyProduct", "LegacyRegKeyRoot", "HasLegacyProduct")
for name in includes_lines:
    require("res/msi/preprocess.py", preprocess, f"<?define {name}=")
# An update carries the old install's settings and the Companion's
# install-time file over, and an exe install under the old name blocks the
# MSI like one under the new name.
# WiX's <?if?> takes values without spaces; the app names have them.
for wxs in sorted((ROOT / "res/msi/Package").rglob("*.wxs")):
    for line in wxs.read_text(encoding="utf-8").splitlines():
        if "<?if" in line and "HasLegacyProduct" not in line and ("Product)" in line):
            failures.append(f"{wxs.relative_to(ROOT).as_posix()}: compares app names in {line.strip()}")
require("res/msi/Package/Components/Folders.wxs", read("res/msi/Package/Components/Folders.wxs"),
        'Key="$(var.LegacyRegKeyRoot)" Name="INSTALLFOLDER"')
for needle in ('Name="STARTMENUSHORTCUTS"', 'Name="DESKTOPSHORTCUTS"', 'Name="PRINTER"'):
    shortcut_props = read("res/msi/Package/Fragments/ShortcutProperties.wxs")
    if shortcut_props.count(needle) < 4:
        failures.append(f"res/msi/Package/Fragments/ShortcutProperties.wxs: {needle} is not read from the old name's key")
require("res/msi/Package/Package.wxs", read("res/msi/Package/Package.wxs"), "LEGACY_APP_WINDOWS_INSTALLER=&quot;#0&quot;")
require("res/msi/Package/Components/RustDesk.wxs", msi_components, '<Custom Action="CarryInstallConfig" After="RemoveExistingProducts"')
# Windows refuses an MSI whose script has anything between InstallInitialize
# and RemoveExistingProducts (error 2613, update fails with 1603).
for match in re.finditer(r'<Custom Action="([^"]+)" Before="RemoveExistingProducts"', msi_components):
    failures.append(f"res/msi/Package/Components/RustDesk.wxs: {match.group(1)} runs before RemoveExistingProducts (error 2613)")
install_config = read("res/msi/CustomActions/InstallConfig.cpp")
require("res/msi/CustomActions/InstallConfig.cpp", install_config, 'L"companion=Y\\n"')
# Only the Companion's MSI makes the Companion (neodeskapp/neodesk#423):
# Desktop's MSI with SERVER= presets the server and stays Desktop.
require("res/msi/CustomActions/InstallConfig.cpp", install_config, 'if (!PropertyLine(L"NdCompanionMsi").empty()) {')
if 'folder + L"\\n" + L"companion=Y' in install_config:
    failures.append("res/msi/CustomActions/InstallConfig.cpp: every MSI with SERVER= writes companion=Y")
if not re.search(r'<\?if \$\(var\.Companion\) = yes \?>\s*<Property Id="NdCompanionMsi" Value="1" />\s*<\?endif\?>', msi_components):
    failures.append("res/msi/Package/Components/RustDesk.wxs: NdCompanionMsi is not set for the Companion's MSI alone")
require("res/msi/preprocess.py", preprocess, "<?define Companion=")
try:
    for app, want in (("NeoDesk Companion", True), ("NeoDesk Support Agent", True),
                      ("NeoDesk Desktop", False), ("NeoDesk Client", False), ("RDAPPNAM", False)):
        if preprocess_module.is_companion_app(app) != want:
            failures.append(f"res/msi/preprocess.py: is_companion_app({app!r}) is not {want}")
except Exception as err:
    failures.append(f"res/msi/preprocess.py: {type(err).__name__}: {err}")
require("res/msi/CustomActions/CustomActions.def", read("res/msi/CustomActions/CustomActions.def"), "CarryInstallConfig")
# The old name's service goes once the old product is removed: the old app
# registers it again during that removal (seen on the Windows runner).
require("res/msi/Package/Components/RustDesk.wxs", msi_components, 'Property="TryStopDeleteLegacyService" Value="$(var.LegacyProduct)"')
require("res/msi/Package/Components/RustDesk.wxs", msi_components, '<Custom Action="TryStopDeleteLegacyService" After="CarryInstallConfig"')

# Release workflows under the new names. Consoles of 3.6.0 dispatch
# support-build.yml by name, so it stays, under the old artifact names.
companion_release = read(".github/workflows/neodesk-companion-release.yml")
for needle in ('- "companion-v*"', "NeoDesk-Companion-${version}-", "scripts/write_companion_manifest.py",
               'cp "$dmg" "out/NeoDesk-Companion-${version}-macOS-$(label "$arch").dmg"',
               "title=NeoDesk Companion ${version}", "generic-support: true",
               "scripts/publish_companion_release.sh"):
    require(".github/workflows/neodesk-companion-release.yml", companion_release, needle)
# The release job and neodesk-companion-publish.yml publish through this script
require("scripts/publish_companion_release.sh", read("scripts/publish_companion_release.sh"), "--product companion")
companion_tags = re.search(r"\n  push:\n    tags:\n((?:      - .*\n)+)", companion_release)
if not companion_tags or companion_tags.group(1).strip() != '- "companion-v*"':
    failures.append(".github/workflows/neodesk-companion-release.yml: runs on other tags than companion-v*")
if exists(".github/workflows/neodesk-support-generic-release.yml"):
    failures.append(".github/workflows/neodesk-support-generic-release.yml: the old release workflow is back")
companion_build = read(".github/workflows/companion-build.yml")
for needle in ("workflow_dispatch:", "workflow_call:", "NAME_PREFIX: ${{ inputs.names == 'support' && 'neodesk-support' || 'neodesk-companion' }}",
               "name: ${{ env.NAME_PREFIX }}-${{ inputs.generation_id }}", '"sku": os.environ["NAME_PREFIX"]'):
    require(".github/workflows/companion-build.yml", companion_build, needle)
support_build = read(".github/workflows/support-build.yml")
for needle in ("workflow_dispatch:", "uses: ./.github/workflows/companion-build.yml", "names: support",
               "generation_id:", "config_b64:", "client_commit:", "targets_json:"):
    require(".github/workflows/support-build.yml", support_build, needle)
# The Windows job runs the tests of the modules that need only the standard
# library; the script fails on a file that is gone.
require(".github/workflows/flutter-build.yml", flutter_build, "python scripts/test_standalone.py")
for relative in ("res/neodesk.desktop", "res/neodesk-link.desktop", "res/neodesk.service",
                 "flutter/windows/runner/Runner.rc", "flutter/macos/Runner/Configs/AppInfo.xcconfig"):
    if "NeoDesk Client" in read(relative):
        failures.append(f"{relative}: still says NeoDesk Client")

# Chocolatey's uninstall finds the app by its name in Apps & features.
choco_spec = importlib.util.spec_from_file_location("neodesk_choco", ROOT / "packaging/chocolatey/make_package.py")
choco = importlib.util.module_from_spec(choco_spec)
sys.path.insert(0, str(ROOT / "packaging"))
try:
    choco_spec.loader.exec_module(choco)
    for version, name in (("1.5.0", "NeoDesk Client"), ("1.6.0", "NeoDesk Desktop"), ("2.0.1", "NeoDesk Desktop")):
        if choco.software_name(version) != name:
            failures.append(f"packaging/chocolatey/make_package.py: {version} uninstalls '{choco.software_name(version)}', not '{name}'")
except Exception as err:
    failures.append(f"packaging/chocolatey/make_package.py: {type(err).__name__}: {err}")
finally:
    sys.path.pop(0)

# `neodesk --uninstall` (neodeskapp/neodesk-client#1478) removes an install no
# package manager owns. It reads the install's own manifest from
# /usr/share/neodesk/files.list, which build.py writes from UNINSTALL_FILES and
# UNINSTALL_DIRS; src/uninstall_linux.rs carries the same two lists as a
# fallback for installs made before the manifest shipped. Keep them equal, make
# sure both deb builds ship the manifest, and make sure every file the package
# stages is covered, so a new installed file can't be forgotten on removal.
uninstall_rs = read("src/uninstall_linux.rs")


def rust_str_list(const: str):
    found = re.search(rf"{const}: &\[&str\] = &\[(.*?)\];", uninstall_rs, re.S)
    if not found:
        return None
    return re.findall(r'"([^"]+)"', found.group(1))


build_files = getattr(build_module, "UNINSTALL_FILES", None)
build_dirs = getattr(build_module, "UNINSTALL_DIRS", None)
rust_files = rust_str_list("FALLBACK_FILES")
rust_dirs = rust_str_list("FALLBACK_DIRS")
if not build_files or not build_dirs:
    failures.append("build.py: UNINSTALL_FILES / UNINSTALL_DIRS are missing")
elif rust_files is None or rust_dirs is None:
    failures.append("src/uninstall_linux.rs: FALLBACK_FILES / FALLBACK_DIRS are missing")
else:
    if build_files != rust_files:
        failures.append(
            f"src/uninstall_linux.rs FALLBACK_FILES {rust_files} does not match build.py UNINSTALL_FILES {build_files}"
        )
    if build_dirs != rust_dirs:
        failures.append(
            f"src/uninstall_linux.rs FALLBACK_DIRS {rust_dirs} does not match build.py UNINSTALL_DIRS {build_dirs}"
        )
    # postinst makes these (the symlink and the two units), so no cp stages
    # them, but the uninstaller still has to remove them.
    for created in (
        "/usr/bin/neodesk",
        "/usr/lib/systemd/system/neodesk.service",
        "/usr/lib/systemd/system/neodesk-isolation.service",
    ):
        if created not in build_files:
            failures.append(f"build.py UNINSTALL_FILES: missing {created}, which postinst installs")

    def uninstall_covers(path: str) -> bool:
        return path in build_files or any(
            path == d or path.startswith(d + "/") for d in build_dirs
        )

    # Every file either deb build copies into the package must be removable:
    # listed outright, or under a directory the uninstaller removes whole.
    for path in sorted(set(re.findall(r"tmpdeb(/usr/\S+\.\w+)", build))):
        path = path.rstrip("'\"")
        if "*" in path:
            continue
        if not uninstall_covers(path):
            failures.append(
                f"build.py stages {path} but neither UNINSTALL_FILES nor UNINSTALL_DIRS covers it for `neodesk --uninstall`"
            )
    if build.count("write_uninstall_files_list('tmpdeb/usr/share/neodesk/files.list')") != 2:
        failures.append("build.py: both deb builds must write the uninstall manifest with write_uninstall_files_list")

if failures:
    print("\n".join(failures), file=sys.stderr)
    sys.exit(1)

print("Desktop packaging contract: OK")
