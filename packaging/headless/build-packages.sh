#!/usr/bin/env bash
# Packs NeoDesk Headless, the service-only build for servers without a
# desktop (cargo build --release --features headless), as a deb, an rpm
# and a portable tar.gz.
#
#   packaging/headless/build-packages.sh <version> <arch> <binary> <out dir> <licence texts>
#
# <version> 1.5.0 or 1.5.0-rc.4 (the packages carry 1.5.0~rc.4), <arch>
# x86_64 or aarch64. Writes
#   neodesk-headless_<version>_<amd64|arm64>.deb
#   neodesk-headless-<version>.<x86_64|aarch64>.rpm
#   neodesk-headless-<version>-linux-<arch>.tar.gz
# Each installs /usr/bin/neodesk and the neodesk service, which starts at
# boot. The deb depends on the packages of the libraries the binary links
# (deb_package below); rpmbuild finds the rpm's own, by library name.
# Each writes what it is (deb, rpm or portable) to /etc/neodesk/install-kind:
# only a portable install may update itself, apt and dnf update the others.
set -euo pipefail
VERSION="${1:?version}"; ARCH="${2:?arch}"; BIN="${3:?binary}"; OUT="${4:?out dir}"; TEXTS="${5:?licence texts}"
HERE="$(cd "$(dirname "$0")" && pwd)"
PKG_VERSION="${VERSION/-/\~}"
case "$ARCH" in
  x86_64) DEB_ARCH=amd64 ;;
  aarch64) DEB_ARCH=arm64 ;;
  *) echo "unknown arch $ARCH" >&2; exit 2 ;;
esac
# A build for the updater's tests takes its releases from an address in a
# file (Cargo.toml, update-test). Only test-update/build.sh packs one.
# It is told by a mark, and by the path of that file should a linker drop it.
if [ -z "${UPDATE_TEST_BUILD:-}" ] && grep -aqF -e NEODESK-UPDATE-TEST-ONLY-BUILD -e /etc/neodesk/update-test.json "$BIN"; then
  echo "build-packages.sh: $BIN was built with --features update-test" >&2; exit 2
fi
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

stage() {
  local root="$1"
  install -D -m 0755 "$BIN" "$root/usr/bin/neodesk"
  install -D -m 0644 "$TEXTS" "$root/usr/share/doc/neodesk-headless/THIRD-PARTY-LICENSES.txt"
  install -D -m 0644 "$HERE/neodesk.service" "$root/usr/lib/systemd/system/neodesk.service"
  install -D -m 0644 "$HERE/neodesk-isolation.service" "$root/usr/lib/systemd/system/neodesk-isolation.service"
}

# The deb's package for each library the binary links itself (readelf's
# NEEDED, not ldd's whole tree, which names the build container's own
# packages). Alternatives cover the names that changed since Ubuntu 18.04:
# t64 in Ubuntu 24.04 and Debian 13, libgcc-s1 from 20.04 on. A library
# missing here stops the build, so a new link can't leave the deb without
# its package.
deb_package() {
  case "$1" in
    libc.so.6|libm.so.6|libdl.so.2|libpthread.so.0|libutil.so.1|librt.so.1|ld-linux-*.so.*) echo "libc6 (>= 2.27)" ;;
    libgcc_s.so.1) echo "libgcc-s1 | libgcc1" ;;
    libstdc++.so.6) echo "libstdc++6" ;;
    libgtk-3.so.0|libgdk-3.so.0) echo "libgtk-3-0t64 | libgtk-3-0" ;;
    libglib-2.0.so.0|libgobject-2.0.so.0|libgio-2.0.so.0) echo "libglib2.0-0t64 | libglib2.0-0" ;;
    libgdk_pixbuf-2.0.so.0) echo "libgdk-pixbuf-2.0-0 | libgdk-pixbuf2.0-0" ;;
    libcairo.so.2) echo "libcairo2" ;;
    libcairo-gobject.so.2) echo "libcairo-gobject2" ;;
    libpango-1.0.so.0) echo "libpango-1.0-0" ;;
    libpangocairo-1.0.so.0) echo "libpangocairo-1.0-0" ;;
    libatk-1.0.so.0) echo "libatk1.0-0t64 | libatk1.0-0" ;;
    libpulse.so.0|libpulse-simple.so.0) echo "libpulse0" ;;
    libxkbcommon.so.0) echo "libxkbcommon0" ;;
    libX11.so.6) echo "libx11-6" ;;
    libXfixes.so.3) echo "libxfixes3" ;;
    libXtst.so.6) echo "libxtst6" ;;
    libxcb.so.1) echo "libxcb1" ;;
    libxcb-shm.so.0) echo "libxcb-shm0" ;;
    libxcb-randr.so.0) echo "libxcb-randr0" ;;
    libgstreamer-1.0.so.0) echo "libgstreamer1.0-0" ;;
    libgstapp-1.0.so.0|libgstvideo-1.0.so.0|libgstallocators-1.0.so.0) echo "libgstreamer-plugins-base1.0-0" ;;
    libdbus-1.so.3) echo "libdbus-1-3" ;;
    *) return 1 ;;
  esac
}
deb_depends() {
  local lib pkg out=""
  for lib in $(readelf -d "$1" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p'); do
    pkg="$(deb_package "$lib")" || { echo "build-packages.sh: no deb package for $lib, add it to deb_package" >&2; return 1; }
    case ", $out, " in *", $pkg, "*) ;; *) out="${out:+$out, }$pkg" ;; esac
  done
  echo "$out"
}

DEB="$WORK/deb"
stage "$DEB"
mkdir -p "$DEB/DEBIAN"
deps="$(deb_depends "$BIN")"
cat > "$DEB/DEBIAN/control" <<EOF
Package: neodesk-headless
Version: $PKG_VERSION
Architecture: $DEB_ARCH
Maintainer: NeoDesk <hello@neode.sk>
Homepage: https://neode.sk
Section: net
Priority: optional
Depends: $deps, systemd
Conflicts: neodesk
Description: NeoDesk Headless, remote shell and files for servers
 The NeoDesk service for computers without a desktop. It joins a NeoDesk
 server from the command line and takes terminal and file sessions from
 the web console.
EOF
# Claim a portable install before unpack, under the same short lock as
# the swap and rollback. Never wait for a session to end. The portable marker
# is kept until the package is set up: when unpacking fails, the portable
# program is still the installed one and has to go on updating itself. dpkg
# calls the deb's postrm then; rpm calls nothing, so the rpm's description
# says how to put the marker back.
cat > "$WORK/take-over" <<'EOF'
if [ -f /etc/neodesk/install-kind ] &&
   [ "$(cat /etc/neodesk/install-kind 2>/dev/null)" = portable ]; then
  install -d -m 0700 /var/lib/neodesk-update || exit 1
  old_umask=$(umask)
  umask 077
  exec 9>>/var/lib/neodesk-update/takeover.lock || exit 1
  umask "$old_umask"
  flock -x 9 || exit 1
  cp -p /etc/neodesk/install-kind /etc/neodesk/install-kind.portable || exit 1
  marker=$(mktemp /etc/neodesk/install-kind.XXXXXX) || exit 1
  echo "$kind" > "$marker" && chmod 0644 "$marker" &&
    mv -f "$marker" /etc/neodesk/install-kind || exit 1
fi
EOF
{
  echo '#!/bin/sh'; echo 'set -e'
  # Not on abort-upgrade, which follows a failed unpack
  echo 'case "$1" in install|upgrade) ;; *) exit 0 ;; esac'
  echo 'kind=deb'; cat "$WORK/take-over"
} > "$DEB/DEBIAN/preinst"
chmod 0755 "$DEB/DEBIAN/preinst"
# Retire the portable verifier even when it was stopped during the trial.
cat > "$WORK/retire-verifier" <<'EOF'
if [ -e /etc/systemd/system/neodesk-update-verify.service ] ||
   [ -L /etc/systemd/system/multi-user.target.wants/neodesk-update-verify.service ]; then
  systemctl disable --now neodesk-update-verify.service >/dev/null 2>&1 || :
  rm -f /etc/systemd/system/multi-user.target.wants/neodesk-update-verify.service \
        /etc/systemd/system/neodesk-update-verify.service
fi
EOF
# Only byte-identical stock units may give way to the package's in /usr/lib.
# Earlier releases shipped units without the update header or the shared-desktop
# isolation wording.
cat > "$WORK/stock-units" <<'EOF'
for u in neodesk.service neodesk-isolation.service; do
  file="/etc/systemd/system/$u"
  [ -f "$file" ] || continue
  if cmp -s "$file" "/usr/lib/systemd/system/$u"; then
    rm -f "$file"
    continue
  fi
  sum="$(sha256sum < "$file" 2>/dev/null | cut -d' ' -f1)"
  case "$u:$sum" in
    neodesk.service:142f6b3a69705b14c83e0940bdbfcfab8d7477e218bdf36d8c8ef5dbf0e456cd|\
    neodesk-isolation.service:0e42da7e76eee3132d8de2fc0d00fe3e432aa8fc89103a51e8ae9a3af311ad03|\
    neodesk-isolation.service:5d910306b88c71d72f19d033eaa6a7ea9e3866a6fd4fcc6c446230b9d46c86de)
      rm -f "$file"
      ;;
  esac
done
EOF
cat > "$DEB/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
# One copy of packaging/restore-system-folders.sh (GHSA-fj22-xvv8-4863),
# checked equal by scripts/validate_desktop_packaging.py.
neodesk_restore_system_folders() {
	folders="/ /usr /usr/bin /usr/lib /usr/share /usr/share/applications /usr/share/fonts /usr/share/fonts/truetype /usr/share/icons /usr/share/icons/hicolor /usr/share/icons/hicolor/256x256 /usr/share/icons/hicolor/256x256/apps /usr/share/icons/hicolor/scalable /usr/share/icons/hicolor/scalable/apps /usr/share/polkit-1 /usr/share/polkit-1/actions"
	files="/usr/bin/neodesk /usr/share/applications/neodesk.desktop /usr/share/applications/neodesk-link.desktop /usr/share/icons/hicolor/256x256/apps/neodesk.png /usr/share/icons/hicolor/scalable/apps/neodesk.svg"
	own="/usr/share/neodesk /usr/lib/neodesk /usr/share/fonts/truetype/neodesk"
	mine="-uid 1001"
	runner_uid=$(id -u runner 2>/dev/null || true)
	[ -n "$runner_uid" ] && mine="$mine -o -uid $runner_uid"
	find $folders -maxdepth 0 -type d \( $mine \) -exec chown -h root:root {} + 2>/dev/null || true
	find $files -maxdepth 0 \( $mine \) -exec chown -h root:root {} + 2>/dev/null || true
	find $own \( $mine \) -exec chown -h root:root {} + 2>/dev/null || true
	if command -v restorecon >/dev/null 2>&1; then
		find $folders -maxdepth 0 -type d -exec restorecon -F {} + 2>/dev/null || true
		find $files -maxdepth 0 -exec restorecon -F {} + 2>/dev/null || true
		find $own -exec restorecon -F {} + 2>/dev/null || true
	fi
}
if [ "$1" = configure ]; then
  neodesk_restore_system_folders
  mkdir -p -m 0755 /etc/neodesk
  echo deb > /etc/neodesk/install-kind
  chmod 0644 /etc/neodesk/install-kind
  rm -f /etc/neodesk/install-kind.portable
EOF
cat "$WORK/retire-verifier" >> "$DEB/DEBIAN/postinst"
cat >> "$DEB/DEBIAN/postinst" <<'EOF'
fi
if [ "$1" = configure ] && [ -d /run/systemd/system ]; then
EOF
cat "$WORK/stock-units" >> "$DEB/DEBIAN/postinst"
cat >> "$DEB/DEBIAN/postinst" <<'EOF'
  systemctl daemon-reload >/dev/null 2>&1 || :
  systemctl enable neodesk neodesk-isolation >/dev/null 2>&1 || :
  systemctl restart neodesk >/dev/null 2>&1 || :
fi
EOF
cat > "$DEB/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = remove ]; then
EOF
cat "$WORK/retire-verifier" >> "$DEB/DEBIAN/prerm"
cat >> "$DEB/DEBIAN/prerm" <<'EOF'
fi
if [ "$1" = remove ] && [ -d /run/systemd/system ]; then
  systemctl stop neodesk >/dev/null 2>&1 || :
  /usr/bin/neodesk --lift-resource-rules || :
  /usr/bin/neodesk --remove-fleet-resources || :
  /usr/bin/neodesk --purge-data-protection || :
  systemctl disable neodesk neodesk-isolation >/dev/null 2>&1 || :
fi
EOF
cat > "$DEB/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if [ -d /run/systemd/system ]; then systemctl daemon-reload >/dev/null 2>&1 || :; fi
case "$1" in
  abort-install|abort-upgrade)
    # Unpacking failed and dpkg put the portable program back
    if [ -f /etc/neodesk/install-kind.portable ]; then
      mv -f /etc/neodesk/install-kind.portable /etc/neodesk/install-kind
    fi
    ;;
  remove|purge) rm -f /etc/neodesk/install-kind.portable ;;
esac
if [ "$1" = remove ] || [ "$1" = purge ]; then
  # Lift the isolation when no NeoDesk product is left, so the computer gets
  # its network back at once and after a restart. This runs only when neither
  # binary is present (Headless and Desktop share the table and the boot
  # script). A switch between the two lifts it here, and the server sets it
  # again once the new service is joined and approved; a later purge of the
  # gone product does not touch the installed one. Safe with the service dead,
  # nft missing, or the table already gone; an upgrade keeps it.
  if [ ! -x /usr/bin/neodesk ] && [ ! -x /usr/share/neodesk/neodesk ]; then
    command -v nft >/dev/null 2>&1 && nft delete table inet neodesk_isolation 2>/dev/null || true
    rm -f /var/lib/neodesk-isolation/isolation.nft || true
    rmdir /var/lib/neodesk-isolation 2>/dev/null || true
    if [ -d /run/systemd/system ]; then systemctl disable neodesk-isolation >/dev/null 2>&1 || true; fi
    rm -f /usr/lib/systemd/system/neodesk-isolation.service || true
    [ -d /run/systemd/system ] && systemctl daemon-reload >/dev/null 2>&1 || true
  fi
fi
if [ "$1" = purge ] && [ "$(cat /etc/neodesk/install-kind 2>/dev/null)" = deb ]; then
  # A later purge can run after a portable install has taken over both files.
  # Delete the install file only when it is Headless's own (no product=desktop
  # line); a Desktop file this computer carried before or after is left alone
  # (the packages conflict but can follow each other).
  if ! grep -qi '^product=desktop$' /etc/neodesk/neodesk-install.txt 2>/dev/null; then
    rm -f /etc/neodesk/neodesk-install.txt
  fi
  rm -f /etc/neodesk/install-kind
fi
EOF
chmod 0755 "$DEB/DEBIAN/postinst" "$DEB/DEBIAN/prerm" "$DEB/DEBIAN/postrm"
dpkg-deb --root-owner-group --build "$DEB" "$OUT/neodesk-headless_${VERSION}_${DEB_ARCH}.deb"

# The rpm
if command -v rpmbuild >/dev/null; then
  RPM="$WORK/rpm"
  mkdir -p "$RPM"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
  stage "$RPM/root"
  RPM_VERSION="${VERSION%%-*}"
  RPM_RELEASE="1"
  case "$VERSION" in *-*) RPM_RELEASE="0.${VERSION#*-}"; RPM_RELEASE="${RPM_RELEASE//-/.}" ;; esac
  cat > "$RPM/SPECS/neodesk-headless.spec" <<EOF
Name: neodesk-headless
Version: $RPM_VERSION
Release: $RPM_RELEASE
Summary: NeoDesk Headless, remote shell and files for servers
License: AGPL-3.0-only
URL: https://neode.sk
Conflicts: neodesk
%description
The NeoDesk service for computers without a desktop. It joins a NeoDesk
server from the command line and takes terminal and file sessions from
the web console.

If this package fails to unpack over a portable install, the portable
program stays but no longer updates itself. Install the package again, or
go back to the portable updates with:
mv /etc/neodesk/install-kind.portable /etc/neodesk/install-kind
%install
mkdir -p %{buildroot}
cp -a $RPM/root/. %{buildroot}/
%files
/usr/bin/neodesk
%doc /usr/share/doc/neodesk-headless/THIRD-PARTY-LICENSES.txt
/usr/lib/systemd/system/neodesk.service
/usr/lib/systemd/system/neodesk-isolation.service
EOF
  { echo '%pre'; echo 'kind=rpm'; cat "$WORK/take-over"; } >> "$RPM/SPECS/neodesk-headless.spec"
  cat >> "$RPM/SPECS/neodesk-headless.spec" <<'EOF'
%post
# One copy of packaging/restore-system-folders.sh (GHSA-fj22-xvv8-4863),
# checked equal by scripts/validate_desktop_packaging.py.
neodesk_restore_system_folders() {
	folders="/ /usr /usr/bin /usr/lib /usr/share /usr/share/applications /usr/share/fonts /usr/share/fonts/truetype /usr/share/icons /usr/share/icons/hicolor /usr/share/icons/hicolor/256x256 /usr/share/icons/hicolor/256x256/apps /usr/share/icons/hicolor/scalable /usr/share/icons/hicolor/scalable/apps /usr/share/polkit-1 /usr/share/polkit-1/actions"
	files="/usr/bin/neodesk /usr/share/applications/neodesk.desktop /usr/share/applications/neodesk-link.desktop /usr/share/icons/hicolor/256x256/apps/neodesk.png /usr/share/icons/hicolor/scalable/apps/neodesk.svg"
	own="/usr/share/neodesk /usr/lib/neodesk /usr/share/fonts/truetype/neodesk"
	mine="-uid 1001"
	runner_uid=$(id -u runner 2>/dev/null || true)
	[ -n "$runner_uid" ] && mine="$mine -o -uid $runner_uid"
	find $folders -maxdepth 0 -type d \( $mine \) -exec chown -h root:root {} + 2>/dev/null || true
	find $files -maxdepth 0 \( $mine \) -exec chown -h root:root {} + 2>/dev/null || true
	find $own \( $mine \) -exec chown -h root:root {} + 2>/dev/null || true
	if command -v restorecon >/dev/null 2>&1; then
		find $folders -maxdepth 0 -type d -exec restorecon -F {} + 2>/dev/null || true
		find $files -maxdepth 0 -exec restorecon -F {} + 2>/dev/null || true
		find $own -exec restorecon -F {} + 2>/dev/null || true
	fi
}
neodesk_restore_system_folders
mkdir -p -m 0755 /etc/neodesk
echo rpm > /etc/neodesk/install-kind
chmod 0644 /etc/neodesk/install-kind
rm -f /etc/neodesk/install-kind.portable
EOF
  cat "$WORK/retire-verifier" >> "$RPM/SPECS/neodesk-headless.spec"
  cat "$WORK/stock-units" >> "$RPM/SPECS/neodesk-headless.spec"
  cat >> "$RPM/SPECS/neodesk-headless.spec" <<'EOF'
systemctl daemon-reload >/dev/null 2>&1 || :
systemctl enable neodesk neodesk-isolation >/dev/null 2>&1 || :
systemctl restart neodesk >/dev/null 2>&1 || :
%preun
if [ $1 -eq 0 ]; then
EOF
  cat "$WORK/retire-verifier" >> "$RPM/SPECS/neodesk-headless.spec"
  cat >> "$RPM/SPECS/neodesk-headless.spec" <<'EOF'
  systemctl stop neodesk >/dev/null 2>&1 || :
  /usr/bin/neodesk --lift-resource-rules || :
  /usr/bin/neodesk --remove-fleet-resources || :
  /usr/bin/neodesk --purge-data-protection || :
  systemctl disable neodesk neodesk-isolation >/dev/null 2>&1 || :
fi
%postun
systemctl daemon-reload >/dev/null 2>&1 || :
if [ $1 -eq 0 ]; then
  if [ "$(cat /etc/neodesk/install-kind 2>/dev/null)" = rpm ]; then
    rm -f /etc/neodesk/install-kind
  fi
  # Lift the isolation when no NeoDesk product is left, so the computer gets
  # its network back at once and after a restart. This runs only when neither
  # binary is present (Headless and Desktop share the table and the boot
  # script). A switch between the two lifts it here, and the server sets it
  # again once the new service is joined and approved. Safe with the service
  # dead, nft missing, or the table already gone. An upgrade keeps it.
  if [ ! -x /usr/bin/neodesk ] && [ ! -x /usr/share/neodesk/neodesk ]; then
    command -v nft >/dev/null 2>&1 && nft delete table inet neodesk_isolation 2>/dev/null || true
    rm -f /var/lib/neodesk-isolation/isolation.nft || true
    rmdir /var/lib/neodesk-isolation 2>/dev/null || true
    systemctl disable neodesk-isolation >/dev/null 2>&1 || true
    rm -f /usr/lib/systemd/system/neodesk-isolation.service || true
    systemctl daemon-reload >/dev/null 2>&1 || true
  fi
fi
EOF
  rpmbuild --define "_topdir $RPM" --target "$ARCH" -bb "$RPM/SPECS/neodesk-headless.spec" >/dev/null
  cp "$RPM"/RPMS/*/neodesk-headless-*.rpm "$OUT/neodesk-headless-${VERSION}.${ARCH}.rpm"
else
  echo "rpmbuild is missing: no rpm" >&2
fi

# The portable tar.gz, with its own installer
TAR="$WORK/neodesk-headless-${VERSION}"
install -D -m 0755 "$BIN" "$TAR/neodesk"
install -m 0644 "$TEXTS" "$TAR/THIRD-PARTY-LICENSES.txt"
install -m 0644 "$HERE/neodesk.service" "$TAR/neodesk.service"
install -m 0644 "$HERE/neodesk-isolation.service" "$TAR/neodesk-isolation.service"
cat > "$TAR/install.sh" <<'EOF'
#!/bin/sh
# Installs NeoDesk Headless from this folder, or updates it: /usr/bin/neodesk
# and the neodesk service, started now and at boot. Run it as root.
set -e
[ "$(id -u)" = 0 ] || { echo "Run it as root: sudo ./install.sh"; exit 1; }
# Refuse over a deb/rpm install: the package manager owns the binary and
# updates it. Ask it, not our marker, since older installs have none.
if command -v dpkg-query >/dev/null 2>&1 && pkg="$(dpkg-query -S /usr/bin/neodesk 2>/dev/null)"; then
  echo "NeoDesk Headless is installed from the package ${pkg%%:*}; apt updates it. Not installing the portable package over it." >&2
  exit 1
fi
if command -v rpm >/dev/null 2>&1 && pkg="$(rpm -qf /usr/bin/neodesk 2>/dev/null)"; then
  echo "NeoDesk Headless is installed from the package $pkg; dnf updates it. Not installing the portable package over it." >&2
  exit 1
fi
here="$(cd "$(dirname "$0")" && pwd)"
install -m 0755 "$here/neodesk" /usr/bin/neodesk
install -D -m 0644 "$here/neodesk.service" /etc/systemd/system/neodesk.service
install -D -m 0644 "$here/neodesk-isolation.service" /etc/systemd/system/neodesk-isolation.service
mkdir -p -m 0755 /etc/neodesk
echo portable > /etc/neodesk/install-kind
chmod 0644 /etc/neodesk/install-kind
systemctl daemon-reload
systemctl enable neodesk-isolation
systemctl enable neodesk
# restart: over an installed version, the service still runs the old program
systemctl restart neodesk
echo "NeoDesk Headless runs. Join it to your server: sudo neodesk --join <invite link>"
EOF
chmod 0755 "$TAR/install.sh"
tar -C "$WORK" -czf "$OUT/neodesk-headless-${VERSION}-linux-${ARCH}.tar.gz" "neodesk-headless-${VERSION}"
ls -la "$OUT"
