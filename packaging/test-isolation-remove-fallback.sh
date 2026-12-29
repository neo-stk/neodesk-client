#!/usr/bin/env bash
# When no NeoDesk program is left and --lift-resource-rules could not run (a
# broken program), the Arch post_remove still lifts the isolation: deletes the
# live table, removes the boot script and turns the isolation unit off. Runs the
# real pacman post_remove in a container with nft and systemctl stubbed to
# record their calls. Needs docker; exits non-zero on failure.
set -euo pipefail
cd "$(dirname "$0")/.."
# The AUR .install carries the same block; write it out so the test covers it.
python3 - <<'PY' > /tmp/aur.install
import sys
sys.path.insert(0, "packaging/aur")
import make_pkgbuild
sys.stdout.write(make_pkgbuild.INSTALL)
PY
INNER='
set -u
mkdir -p /stub
printf "#!/bin/sh\necho \"nft \$*\" >> /calls\n" > /stub/nft
printf "#!/bin/sh\necho \"systemctl \$*\" >> /calls\n" > /stub/systemctl
chmod +x /stub/nft /stub/systemctl
export PATH=/stub:$PATH
setup() {
  : > /calls
  mkdir -p /var/lib/neodesk-isolation /usr/lib/systemd/system
  echo table > /var/lib/neodesk-isolation/isolation.nft
  echo unit > /usr/lib/systemd/system/neodesk-isolation.service
  rm -f /usr/share/neodesk/neodesk /usr/bin/neodesk
}
check() {
  grep -q "nft delete table inet neodesk_isolation" /calls || { echo "  FAIL $1: the live table was not deleted"; exit 1; }
  grep -q "systemctl disable neodesk-isolation" /calls || { echo "  FAIL $1: the isolation unit was not turned off"; exit 1; }
  [ ! -f /var/lib/neodesk-isolation/isolation.nft ] || { echo "  FAIL $1: the boot script stayed"; exit 1; }
  [ ! -f /usr/lib/systemd/system/neodesk-isolation.service ] || { echo "  FAIL $1: the unit file stayed"; exit 1; }
  echo "  PASS $1"
}
setup; ( . /work/res/pacman_install; post_remove ) >/dev/null 2>&1; check "pacman post_remove"
setup; ( . /aur.install; post_remove ) >/dev/null 2>&1; check "aur post_remove"
echo "isolation-remove fallback: both lift when no program is left"
'
docker run --rm -v "$PWD:/work:ro" -v /tmp/aur.install:/aur.install:ro debian:stable bash -c "$INNER"
