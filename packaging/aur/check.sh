#!/usr/bin/env bash
# Builds and checks the AUR package in an Arch Linux container, as root:
#
#   docker run --rm -v "$PWD/aur/neodesk-bin:/pkg:ro" archlinux:base-devel \
#     bash /pkg/../check.sh   (or any path to this script) /pkg
#
# - .SRCINFO must be what makepkg --printsrcinfo prints
# - makepkg builds the package with its dependencies installed
# - namcap reports no errors for PKGBUILD and package, except that the
#   client's ELF files are under /usr/share/neodesk: that is where the
#   Debian package and the client's own installer put them
# - the package installs, and no library the client loads is missing
set -euo pipefail

src="${1:-/pkg}"

pacman -Syu --noconfirm --needed namcap sudo >/dev/null
useradd -m builder
echo 'builder ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/builder
work=/home/builder/neodesk-bin
mkdir -p "${work}"
cp -a "${src}/." "${work}/"
chown -R builder: "${work}"
cd "${work}"

sudo -u builder makepkg --printsrcinfo > /tmp/srcinfo
if ! diff -u .SRCINFO /tmp/srcinfo; then
  echo "::error::.SRCINFO differs from makepkg --printsrcinfo"
  exit 1
fi

sudo -u builder makepkg --syncdeps --noconfirm --force
pkg="$(ls neodesk-bin-*.pkg.tar.zst)"

namcap PKGBUILD | tee /tmp/namcap
namcap "${pkg}" | tee -a /tmp/namcap
if grep -E ' E: ' /tmp/namcap | grep -vE "E: ELF file \('usr/share/neodesk/[^']+'\) outside of a valid path\.$"; then
  echo "::error::namcap reports errors"
  exit 1
fi

pacman -U --noconfirm "${pkg}"
test "$(readlink -f /usr/bin/neodesk)" = /usr/share/neodesk/neodesk
test -f /usr/lib/systemd/system/neodesk.service
grep -q "Rust crates and the libraries inside them" /usr/share/licenses/neodesk-bin/THIRD-PARTY-LICENSES.txt
missing="$(for f in /usr/share/neodesk/neodesk /usr/share/neodesk/lib/*.so; do
  ldd "$f" | grep 'not found' || true
done | sort -u)"
if [ -n "${missing}" ]; then
  echo "::error::libraries missing after install:"
  echo "${missing}"
  exit 1
fi
pacman -Qi neodesk-bin
echo "neodesk-bin is fine"
