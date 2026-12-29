#!/usr/bin/env bash
# A new install of the Desktop package starts unmanaged: it clears a leftover
# managed file, service key and allowed server. An upgrade keeps them. Runs the
# real deb postinst in a clean container (no systemd, so its systemd branch is
# skipped) and checks both. Needs docker; exits non-zero on failure.
set -euo pipefail
cd "$(dirname "$0")/.."
TOML='/root/.config/neodeskdesktop/NeoDesk Desktop2.toml'
read -r -d '' INNER <<INNEREOF || true
set -u
TOML="$TOML"
setup() {
	mkdir -p /etc/neodesk /usr/share/neodesk "/root/.config/neodeskdesktop"
	printf '#!/bin/sh\nexit 0\n' > /usr/share/neodesk/neodesk; chmod +x /usr/share/neodesk/neodesk
	printf 'product=desktop\nserver=old.example\n' > /etc/neodesk/neodesk-install.txt
	printf 'a service key\n' > /etc/neodesk/service-key
	printf '[options]\nnd-allowed-server = "oldkey"\ncustom-rendezvous-server = "old.example"\n' > "\$TOML"
}
state() {
	s=""
	[ -f /etc/neodesk/neodesk-install.txt ] && s="\${s}file+" || s="\${s}file-"
	[ -f /etc/neodesk/service-key ] && s="\${s}key+" || s="\${s}key-"
	grep -q '^nd-allowed-server = ' "\$TOML" && s="\${s}allow+" || s="\${s}allow-"
	echo "\$s"
}
echo "== new install (no previous version) =="
setup; bash /work/res/DEBIAN/postinst configure >/dev/null 2>&1 || true
r=\$(state); echo "  state: \$r"
[ "\$r" = "file-key-allow-" ] && echo "  PASS new install clears managed file, key and allowance" || { echo "  FAIL"; exit 1; }
echo "== upgrade (previous version 1.0.0) =="
setup; bash /work/res/DEBIAN/postinst configure 1.0.0 >/dev/null 2>&1 || true
r=\$(state); echo "  state: \$r"
[ "\$r" = "file+key+allow+" ] && echo "  PASS upgrade keeps all three" || { echo "  FAIL"; exit 1; }
echo "all new-install-clean checks passed"
INNEREOF
docker run --rm -v "$PWD:/work:ro" debian:stable bash -c "$INNER"
