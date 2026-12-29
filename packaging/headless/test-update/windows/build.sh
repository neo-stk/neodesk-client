#!/usr/bin/env bash
# Builds what windows/run.py needs into <work folder>, on a Windows runner in
# Git's bash: NeoDesk Headless as <version>-rc.1 (installed first) and as
# <version> (the update), both with `--features update-test`, packed and signed
# as releases. The Windows side of ../build.sh.
#
#   packaging/headless/test-update/windows/build.sh <work folder>
#
# It puts the throwaway key into the checkout it runs in, so never use that one
# for a release.
set -euo pipefail
WORK="$(mkdir -p "${1:?work folder}" && cd "$1" && pwd)"
cd "$(dirname "$0")/../../../.."
VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)"
python packaging/headless/test-update/release_key.py src/updater/release.rs "$WORK/release.pem"
mkdir -p "$WORK/packages"
for version in "$VERSION-rc.1" "$VERSION"; do
  # The build writes src/version.rs, and only when the version changed
  touch build.rs
  NEODESK_RELEASE_VERSION="$version" cargo build --locked --release --features headless,update-test --bin rustdesk
  name="neodesk-headless-$version-windows-x86_64"
  mkdir -p "$WORK/pack/$name"
  cp target/release/rustdesk.exe "$WORK/pack/$name/neodesk.exe"
  cp packaging/headless/windows/install.ps1 "$WORK/pack/$name/"
  said="$("$WORK/pack/$name/neodesk.exe" --version | tr -d '\r')"
  [ "$said" = "$version" ] || { echo "the build of $version says it is $said" >&2; exit 1; }
  # As the Pack step of neodesk-headless.yml
  (cd "$WORK/pack" && pwsh -NoProfile -Command "Compress-Archive -Path '$name' -DestinationPath '../packages/$name.zip' -Force")
done
# Ends at once, before Windows hears of a service
cp "$SYSTEMROOT/System32/whoami.exe" "$WORK/broken.exe"
# Runs as the service, and never registers
CSC="$(ls -d "$SYSTEMROOT"/Microsoft.NET/Framework64/v4*/csc.exe | tail -1)"
MSYS2_ARG_CONV_EXCL='*' "$CSC" /nologo /target:exe /r:System.ServiceProcess.dll "/out:$(cygpath -w "$WORK/mute.exe")" "$(cygpath -w packaging/headless/test-update/windows/mute.cs)"
python packaging/headless/test-update/releases.py "$(cygpath -m "$WORK")" "$VERSION" windows
