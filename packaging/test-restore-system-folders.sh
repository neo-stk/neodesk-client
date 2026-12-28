#!/usr/bin/env bash
# Checks the restore-system-folders snippet (GHSA-fj22-xvv8-4863) that every
# package's install script runs: an old one-line install left the system's
# folders owned by the build user, and the package gives them back to root.
# Runs the real deb postinst and pacman install script in a Debian container
# and the snippet on Fedora (where restorecon exists). Needs docker; takes no
# arguments. Exits non-zero on any failure.
set -euo pipefail
cd "$(dirname "$0")/.."
fail=0

# INNER is run as root inside a clean container. It sets up an old bad install
# (folders owned by uid 1001), an admin-owned folder (uid 5000) and a link
# where a folder should be, runs each install script, and checks the repair.
INNER='
set -u
bad_scene() {
	chown -h 1001:1001 /usr /usr/bin /usr/share /usr/share/neodesk /usr/share/applications
	chown -h 1001:1001 /usr/share/neodesk/neodesk /usr/share/neodesk/lib.so 2>/dev/null || true
	chown -h 5000:5000 /usr/lib/neodesk                                   # an admin owns this: must stay
	rm -rf /usr/share/polkit-1; ln -s /tmp /usr/share/polkit-1; chown -h 1001:1001 /usr/share/polkit-1
}
check() {
	ok=1
	for d in /usr /usr/bin /usr/share/neodesk /usr/share/neodesk/lib.so; do
		[ "$(stat -c %u "$d")" = 0 ] || { echo "  FAIL $d is uid $(stat -c %u "$d"), want root"; ok=0; }
	done
	[ "$(stat -c %u /usr/lib/neodesk)" = 5000 ] || { echo "  FAIL /usr/lib/neodesk no longer uid 5000"; ok=0; }
	{ [ -L /usr/share/polkit-1 ] && [ "$(stat -c %u /usr/share/polkit-1)" = 1001 ]; } || { echo "  FAIL the link was touched"; ok=0; }
	[ "$ok" = 1 ] && echo "  PASS $1" || exit 1
}
prep() {
	mkdir -p /usr/bin /usr/lib/neodesk /usr/share/neodesk/files/systemd /usr/share/applications \
		/usr/share/fonts/truetype/neodesk /usr/share/icons/hicolor/256x256/apps /usr/share/icons/hicolor/scalable/apps
	: > /usr/share/neodesk/neodesk; chmod +x /usr/share/neodesk/neodesk
	echo "[Unit]" > /usr/share/neodesk/files/systemd/neodesk.service
	: > /usr/share/neodesk/lib.so
}
prep
echo "deb postinst:"
bad_scene; sh /work/res/DEBIAN/postinst configure         >/dev/null 2>&1; check "install"
bad_scene; sh /work/res/DEBIAN/postinst configure 1.0.0   >/dev/null 2>&1; check "update"
echo "pacman:"
bad_scene; ( . /work/res/pacman_install; post_install )   >/dev/null 2>&1; check "post_install"
bad_scene; ( . /work/res/pacman_install; post_upgrade 2 1 ) >/dev/null 2>&1; check "post_upgrade"
'

echo "== Debian: deb postinst and pacman, install and update"
docker run --rm -v "$PWD:/work:ro" debian:stable bash -c "$INNER" || fail=1

echo "== Fedora: the snippet where restorecon exists"
docker run --rm -v "$PWD/packaging/restore-system-folders.sh:/snippet.sh:ro" fedora:latest bash -c '
set -e
dnf install -y -q policycoreutils >/dev/null 2>&1 || true
command -v restorecon >/dev/null && echo "  restorecon present" || echo "  (no restorecon; the guard skips it)"
mkdir -p /usr/bin /usr/share/neodesk; : > /usr/share/neodesk/lib.so
chown -h 1001:1001 /usr /usr/bin /usr/share/neodesk /usr/share/neodesk/lib.so
chown -h 5000:5000 /usr/share 2>/dev/null; chown -h 1001:1001 /usr/share
. /snippet.sh; neodesk_restore_system_folders
[ "$(stat -c %u /usr)" = 0 ] && [ "$(stat -c %u /usr/share/neodesk/lib.so)" = 0 ] && echo "  PASS repair with restorecon present" || { echo "  FAIL"; exit 1; }
' || fail=1

[ "$fail" = 0 ] && echo "all restore-system-folders checks passed" || { echo "restore-system-folders checks FAILED"; exit 1; }
