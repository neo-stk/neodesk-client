#!/usr/bin/env bash
set -euo pipefail

# Rust's official dist archives, for the Linux packaging containers.
archive="rust-$1-$2"
case "$archive" in
  rust-1.100.1-x86_64-unknown-linux-gnu)
    sha256=0b9af2dbe8d25733adcaac2da452fbe3e43cf4300255102d20d4d1c2e386935d
    ;;
  rust-1.100.1-aarch64-unknown-linux-gnu)
    sha256=f86f656ac30e656a306e3af48b8333fe9e9616454301714358c05a91dfd2754e
    ;;
  *) printf 'No SHA-256 pinned for %s\n' "$archive" >&2; exit 1 ;;
esac

retry_fetch="$(dirname "$(realpath "$0")")/retry-fetch.sh"
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cd "$scratch"
bash "$retry_fetch" curl -fsSL --connect-timeout 20 --max-time 600 -o "$archive.tar.gz" "https://static.rust-lang.org/dist/$archive.tar.gz"
printf '%s  %s.tar.gz\n' "$sha256" "$archive" | sha256sum -c -
tar -zxf "$archive.tar.gz"
cd "$archive"
./install.sh >/dev/null
