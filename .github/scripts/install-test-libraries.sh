#!/usr/bin/env bash
# The libraries the Rust tests link on Ubuntu, from the distribution
# (linux-pkg-config) instead of vcpkg.
set -euo pipefail
sudo apt-get update -y
sudo apt-get install -y \
  clang libclang-dev nasm pkg-config libgtk-3-dev libasound2-dev \
  libpulse-dev libva-dev libxcb-randr0-dev libxcb-shape0-dev \
  libxcb-xfixes0-dev libxdo-dev libxfixes-dev libpam0g-dev \
  libssl-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  libvpx-dev libopus-dev libaom-dev libyuv-dev xvfb
# Ubuntu's libyuv-dev has no pkg-config file, which scrap's
# build script asks for
sudo tee /usr/lib/x86_64-linux-gnu/pkgconfig/libyuv.pc >/dev/null <<'EOF'
prefix=/usr
libdir=${prefix}/lib/x86_64-linux-gnu
includedir=${prefix}/include
Name: libyuv
Description: libyuv
Version: 0
Libs: -L${libdir} -lyuv
Cflags: -I${includedir}
EOF
