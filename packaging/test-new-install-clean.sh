#!/usr/bin/env bash
# The Debian package's maintainer scripts clear a leftover managed server
# through the program on a new install, and take the server's rights back on an
# uninstall:
#   - a new install (empty $2) runs `neodesk --new-install`,
#   - an upgrade (a previous version in $2) does not,
#   - `postrm remove` writes nd-allowed-server to 'none' in root's settings.
# The program's own clearing (the managed file, the service key and the
# withdrawal) is covered by a Rust test; here a stub records how the scripts
# call it. Runs the real scripts in a clean container (no systemd, so that
# branch is skipped). Needs docker; exits non-zero on failure.
set -euo pipefail
cd "$(dirname "$0")/.."
TOML='/root/.config/neodeskdesktop/NeoDesk Desktop2.toml'
read -r -d '' INNER <<INNEREOF || true
set -u
TOML="$TOML"
CALLS=/tmp/neodesk-calls
setup() {
	rm -f "\$CALLS"
	mkdir -p /etc/neodesk /usr/share/neodesk "/root/.config/neodeskdesktop"
	# A stub for the installed program: it records how it is called.
	printf '#!/bin/sh\necho "\$@" >> %s\nexit 0\n' "\$CALLS" > /usr/share/neodesk/neodesk
	chmod +x /usr/share/neodesk/neodesk
	ln -sf /usr/share/neodesk/neodesk /usr/bin/neodesk
	printf 'product=desktop\nserver=old.example\n' > /etc/neodesk/neodesk-install.txt
	printf 'a service key\n' > /etc/neodesk/service-key
	printf "[options]\nnd-allowed-server = 'oldkey'\ncustom-rendezvous-server = 'old.example'\n" > "\$TOML"
}
called_new_install() { grep -q -- '--new-install' "\$CALLS" 2>/dev/null; }

echo "== new install (no previous version) runs --new-install =="
setup; bash /work/res/DEBIAN/postinst configure >/dev/null 2>&1 || true
if called_new_install; then echo "  PASS"; else echo "  FAIL: --new-install was not called"; exit 1; fi

echo "== upgrade (previous version 1.0.0) does not =="
setup; bash /work/res/DEBIAN/postinst configure 1.0.0 >/dev/null 2>&1 || true
if called_new_install; then echo "  FAIL: --new-install was called on an upgrade"; exit 1; else echo "  PASS"; fi

echo "== postrm remove writes the allowance to 'none' =="
setup; bash /work/res/DEBIAN/postrm remove >/dev/null 2>&1 || true
got=\$(grep '^nd-allowed-server = ' "\$TOML" 2>/dev/null || echo MISSING)
if [ "\$got" = "nd-allowed-server = 'none'" ]; then echo "  PASS (\$got)"; else echo "  FAIL: \$got"; exit 1; fi

echo "all new-install-clean checks passed"
INNEREOF
docker run --rm -v "$PWD:/work:ro" debian:stable bash -c "$INNER"
