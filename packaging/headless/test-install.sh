#!/usr/bin/env bash
# Installs a NeoDesk Headless package in a clean container of a
# distribution, as on a server: apt or dnf fetch its dependencies from the
# distribution's own repositories, with systemd running. Then the neodesk
# service must run and answer `neodesk --get-id`, and removing the package
# must stop it.
#
#   packaging/headless/test-install.sh <image> <deb or rpm>
#
# <image> as docker names it (ubuntu:24.04, debian:12, fedora:41,
# almalinux:9). Needs docker and a privileged container for systemd.
set -euo pipefail
IMAGE="${1:?image}"; PKG="${2:?package}"
DIR="$(cd "$(dirname "$PKG")" && pwd)"; FILE="$(basename "$PKG")"
TAG="ndh-test-$$"
case "$FILE" in
  *.deb)
    prepare='export DEBIAN_FRONTEND=noninteractive; apt-get update -qq && apt-get install -y -qq systemd >/dev/null'
    install="export DEBIAN_FRONTEND=noninteractive; apt-get update -qq && apt-get install -y --no-install-recommends /p/$FILE"
    remove='apt-get remove -y neodesk-headless'
    kind=deb ;;
  *.rpm)
    prepare='dnf install -y -q systemd'
    install="dnf install -y /p/$FILE"
    remove='dnf remove -y neodesk-headless'
    kind=rpm ;;
  *) echo "not a deb or rpm: $FILE" >&2; exit 2 ;;
esac
cleanup() {
  docker rm -f "$TAG" "$TAG-base" >/dev/null 2>&1 || true
  docker rmi -f "$TAG:base" >/dev/null 2>&1 || true
}
trap cleanup EXIT
fail() {
  echo "FAIL $IMAGE $FILE: $*" >&2
  docker exec "$TAG" systemctl status neodesk --no-pager 2>&1 | tail -20 >&2 || true
  docker exec "$TAG" journalctl -u neodesk --no-pager 2>&1 | tail -40 >&2 || true
  exit 1
}

# The image with systemd, which then runs as the container's first process
docker run --name "$TAG-base" "$IMAGE" sh -c "$prepare"
docker commit "$TAG-base" "$TAG:base" >/dev/null
docker run -d --name "$TAG" --privileged --tmpfs /run --tmpfs /run/lock \
  -v "$DIR:/p:ro" "$TAG:base" /usr/lib/systemd/systemd >/dev/null
for _ in $(seq 60); do
  state="$(docker exec "$TAG" systemctl is-system-running 2>/dev/null || true)"
  case "$state" in running|degraded) break ;; esac
  sleep 1
done
echo "systemd in $IMAGE: $state"

docker exec "$TAG" sh -c "$install" || fail "the package doesn't install"
# Tells the updater that apt or dnf updates this install
marker="$(docker exec "$TAG" sh -c 'cat /etc/neodesk/install-kind; stat -c "%U %a" /etc/neodesk/install-kind' | xargs || true)"
[ "$marker" = "$kind root 644" ] || fail "/etc/neodesk/install-kind is '$marker', not '$kind root 644'"
for _ in $(seq 30); do
  docker exec "$TAG" systemctl is-active --quiet neodesk && break
  sleep 1
done
docker exec "$TAG" systemctl is-active --quiet neodesk || fail "the service isn't active"
docker exec "$TAG" systemctl is-enabled --quiet neodesk || fail "the service isn't enabled"
# The unit that loads a saved isolation at boot, before the network
docker exec "$TAG" systemctl is-enabled --quiet neodesk-isolation || fail "the isolation unit isn't enabled"
docker exec "$TAG" systemctl show neodesk-isolation -p Before --value | grep -qw network-pre.target \
  || fail "the isolation unit doesn't run before network-pre.target"
after="$(docker exec "$TAG" systemctl show neodesk-isolation -p After --value)"
for unit in nftables.service firewalld.service; do
  grep -qw "$unit" <<<"$after" || fail "the isolation unit doesn't run after $unit, whose start flushes the ruleset"
done
# A script another account could have put there is never loaded: the folder
# writable by others, then the script of another user
boot=/var/lib/neodesk-isolation
refused() {
  docker exec "$TAG" systemctl reset-failed neodesk-isolation >/dev/null 2>&1 || true
  docker exec "$TAG" sh -c "$1" || fail "setting up the boot script failed"
  if docker exec "$TAG" systemctl start neodesk-isolation 2>/dev/null; then fail "the boot unit loaded a script that isn't root's alone ($2)"; fi
  docker exec "$TAG" journalctl -u neodesk-isolation --no-pager | grep -qF "$3 is not root-only" \
    || fail "the boot unit didn't say why it refused ($2)"
}
refused "mkdir -p -m 0777 $boot && chmod 0777 $boot && echo 'table inet x {}' > $boot/isolation.nft && chmod 0600 $boot/isolation.nft" "folder 0777" "$boot"
refused "chmod 0700 $boot && chown nobody $boot/isolation.nft" "script of nobody" "$boot/isolation.nft"
docker exec "$TAG" rm -rf "$boot"
id=""
for _ in $(seq 30); do
  id="$(docker exec "$TAG" timeout 20 neodesk --get-id 2>/dev/null | tr -d '[:space:]' || true)"
  [[ "$id" =~ ^[0-9]{6,}$ ]] && break
  sleep 2
done
[[ "$id" =~ ^[0-9]{6,}$ ]] || fail "neodesk --get-id answered '$id'"
# Still running after the first seconds: no restart loop
sleep 5
docker exec "$TAG" systemctl is-active --quiet neodesk || fail "the service stopped after it started"
restarts="$(docker exec "$TAG" systemctl show neodesk -p NRestarts --value)"
[ "${restarts:-0}" = 0 ] || fail "the service restarted $restarts times"

docker exec "$TAG" sh -c "$remove" >/dev/null || fail "the package doesn't remove"
if docker exec "$TAG" systemctl is-active --quiet neodesk; then fail "the service still runs after the remove"; fi
if [ "$kind" = deb ]; then
  docker exec "$TAG" sh -ec '
    echo portable > /etc/neodesk/install-kind
    echo server=desk.example.org > /etc/neodesk/neodesk-install.txt
    dpkg --purge neodesk-headless
    test "$(cat /etc/neodesk/install-kind)" = portable
    test "$(cat /etc/neodesk/neodesk-install.txt)" = server=desk.example.org
  ' || fail "a delayed purge removed the portable installation's settings"
  # Unpacking fails on a full disk: the portable program stays, and with its
  # marker it goes on updating itself. The next try takes over.
  docker exec "$TAG" sh -ec '
    units=/usr/lib/systemd/system
    echo program > /usr/bin/neodesk
    mount -t tmpfs -o size=4k tmpfs "$units"
    if dpkg --unpack "/p/$1" >/dev/null 2>&1; then echo "it unpacked" >&2; exit 1; fi
    umount "$units"
    systemctl daemon-reload
    test "$(cat /usr/bin/neodesk)" = program
    test "$(cat /etc/neodesk/install-kind)" = portable
    test "$(stat -c "%U %a" /etc/neodesk/install-kind)" = "root 644"
    test ! -e /etc/neodesk/install-kind.portable
    dpkg --unpack "/p/$1" >/dev/null 2>&1
    test "$(cat /etc/neodesk/install-kind)" = deb
  ' sh "$FILE" || fail "a failed unpack took the portable installation over"
fi
echo "OK $IMAGE $FILE: installed, service active, ID $id, removed"
