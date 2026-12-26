#!/usr/bin/env bash
# Builds what run.py needs into <work folder>: NeoDesk Headless as
# <version>-rc.1 (installed first) and as <version> (the update), both with
# `--features update-test`, packed and signed as releases.
#
#   packaging/headless/test-update/build.sh <work folder>
#
# The builds check releases against a throwaway key. The app has no switch
# for that, so this puts the key into a copy of the source and builds there.
# CARGO_TARGET_DIR and PKG_CONFIG_PATH are the caller's.
set -euo pipefail
WORK="$(mkdir -p "${1:?work folder}" && cd "$1" && pwd)"
REPO="$(cd "$(dirname "$0")/../../.." && pwd)"
SRC="$WORK/src"
VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$REPO/Cargo.toml" | head -1)"
TARGET="${CARGO_TARGET_DIR:-$SRC/target}"
mkdir -p "$SRC"
# The build writes src/version.rs, and only when the version changed
rsync -a --delete --exclude /target --exclude /src/version.rs --exclude .git --exclude node_modules "$REPO/" "$SRC/"
rm -f "$SRC/src/version.rs"
[ -f "$WORK/release.pem" ] || (umask 077; openssl genpkey -algorithm ed25519 -out "$WORK/release.pem")
python3 - "$SRC/src/updater/release.rs" "$WORK/release.pem" <<'PY'
import re, subprocess, sys
path, pem = sys.argv[1:]
key = subprocess.check_output(["openssl", "pkey", "-in", pem, "-pubout", "-outform", "DER"])[-32:]
text = open(path).read()
text, hits = re.subn(r"(RELEASE_PUBLIC_KEY: \[u8; 32\] = \[)[^\]]*\]", lambda m: m[1] + ", ".join(map(str, key)) + "]", text)
assert hits == 1
open(path, "w").write(text)
PY
cd "$SRC"
touch build.rs
for version in "$VERSION-rc.1" "$VERSION"; do
  NEODESK_RELEASE_VERSION="$version" CARGO_TARGET_DIR="$TARGET" \
    cargo build --locked --release ${CARGO_JOBS:+-j "$CARGO_JOBS"} --features linux-pkg-config,update-test --bin rustdesk
  strip -o "$WORK/neodesk-$version" "$TARGET/release/rustdesk"
  [ "$("$WORK/neodesk-$version" --version)" = "$version" ] || { echo "the build of $version says another version" >&2; exit 1; }
done
# A build outside of the release container links these itself
sed -i 's/^    \*) return 1 ;;/    libvpx.so.*|libaom.so.*|libyuv.so.*|libopus.so.*) echo "libc6" ;;\n&/' packaging/headless/build-packages.sh
echo "A test build has no licence texts." > "$WORK/licences.txt"
for version in "$VERSION-rc.1" "$VERSION"; do
  UPDATE_TEST_BUILD=1 bash packaging/headless/build-packages.sh "$version" "$(uname -m)" "$WORK/neodesk-$version" "$WORK/packages" "$WORK/licences.txt"
done
# Runs, and never registers
printf '#include <unistd.h>\nint main(void) { for (;;) pause(); }\n' | gcc -static -xc -o "$WORK/mute" -
printf '#!/bin/sh\nexit 1\n' > "$WORK/broken"
python3 "$REPO/packaging/headless/test-update/releases.py" "$WORK" "$VERSION"
