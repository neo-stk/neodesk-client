#!/usr/bin/env bash
# The computer of run.py's cases, as a docker image: Ubuntu 24.04 with
# systemd and the libraries a local build of NeoDesk Headless links.
#
#   packaging/headless/test-update/image.sh <name of the image>
set -euo pipefail
NAME="${1:?name of the image}"; BASE="hsu-image-$$"
trap 'docker rm -f "$BASE" >/dev/null 2>&1 || true' EXIT
docker run --name "$BASE" ubuntu:24.04 sh -ec '
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends systemd systemd-sysv dbus ca-certificates procps curl tar gzip python3 \
    libgtk-3-0t64 libpulse0 libgstreamer1.0-0 libgstreamer-plugins-base1.0-0 libvpx9 libaom3 libyuv0 libopus0 \
    libxtst6 libxfixes3 libxcb-randr0 libxcb-shm0 libxkbcommon0 libdbus-1-3 libxdo3 >/dev/null
  systemctl mask systemd-resolved getty.target console-getty.service systemd-networkd-wait-online dev-hugepages.mount sys-fs-fuse-connections.mount
  useradd -m ops' >/dev/null 2>&1
docker commit -c 'CMD ["/sbin/init"]' -c 'STOPSIGNAL SIGRTMIN+3' "$BASE" "$NAME" >/dev/null
echo "$NAME"
