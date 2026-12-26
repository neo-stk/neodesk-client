#!/usr/bin/env python3
"""Puts a throwaway release key into a copy of the source, for the builds the
updater's tests use: release_key.py <copy>/src/updater/release.rs <key.pem>.
Makes the key when there is none. The app has no switch for it."""

import os
import re
import subprocess
import sys

path, pem = sys.argv[1:]
if not os.path.exists(pem):
    os.umask(0o077)
    subprocess.run(["openssl", "genpkey", "-algorithm", "ed25519", "-out", pem], check=True)
key = subprocess.check_output(["openssl", "pkey", "-in", pem, "-pubout", "-outform", "DER"])[-32:]
text = open(path, encoding="utf-8").read()
text, hits = re.subn(r"(RELEASE_PUBLIC_KEY: \[u8; 32\] = \[)[^\]]*\]", lambda m: m[1] + ", ".join(map(str, key)) + "]", text)
assert hits == 1
open(path, "w", encoding="utf-8", newline="\n").write(text)
