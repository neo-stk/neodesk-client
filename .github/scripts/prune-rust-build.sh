#!/usr/bin/env bash
# Takes out of target/release what the next build makes again anyway, before
# the folder goes into the build cache: the finished files and everything of
# the workspace's own packages. The other crates stay.
#
#   prune-rust-build.sh [target folder]
set -euo pipefail
release="${1:-target}/release"
[ -d "${release}" ] || exit 0
du -sh "${release}"
find "${release}" -maxdepth 1 -type f -delete
rm -rf "${release}/incremental"
# cargo keeps each package's files in build/<package>/<hash>
sed -n 's/^name = "\(.*\)"$/\1/p' Cargo.toml libs/*/Cargo.toml libs/*/*/Cargo.toml | tr -d '\r' | sort -u |
  while read -r package; do
    rm -rf "${release}/build/${package}"
  done
du -sh "${release}"
