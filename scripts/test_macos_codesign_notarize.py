#!/usr/bin/env python3
"""Check macos_codesign.sh against stand-ins for Apple's tools: an upload to
Apple's storage that fails is sent again as a new submission, and NeoDesk's
own builds take the certificate of NeoDesk's team only."""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "macos_codesign.sh"

# Fails the upload of the first FAKE_UPLOAD_FAILS submissions the way
# rcodesign does when the runner can't reach S3, then accepts.
RCODESIGN = """#!/bin/sh
case "$1" in
  notary-submit)
    n=$(( $(cat "$FAKE_DIR/submits" 2>/dev/null || echo 0) + 1 ))
    echo "$n" > "$FAKE_DIR/submits"
    echo "created submission ID: 4434c7c2-b04f-4b84-8b03-00000000000$n"
    echo "uploading asset to s3://notary-submissions-prod/prod/x:4434c7c2"
    if [ "$n" -le "$FAKE_UPLOAD_FAILS" ]; then
      echo "Error: s3 upload error: dispatch failure: timeout: error trying to connect: HTTP connect timeout occurred after 3.1s"
      exit 1
    fi
    echo "poll state after 5s: Accepted"
    ;;
  notary-log)
    echo "Error: appstore connect error: NOT_FOUND"
    exit 1
    ;;
  *)
    echo "unexpected rcodesign $*" >&2
    exit 2
    ;;
esac
"""

XCRUN = """#!/bin/sh
echo "xcrun $*" >> "$FAKE_DIR/xcrun"
"""

SECURITY = """#!/bin/sh
case "$1" in
  find-identity) echo "  1) 0123456789ABCDEF \\"Developer ID Application: Somebody ($FAKE_TEAM)\\"" ;;
esac
"""


class Keychain(unittest.TestCase):
    def run_keychain(self, team: str, repository_id: str) -> subprocess.CompletedProcess:
        with tempfile.TemporaryDirectory() as tmp:
            for name, text in (("security", SECURITY), ("uuidgen", "#!/bin/sh\necho 1\n")):
                (Path(tmp) / name).write_text(text)
                (Path(tmp) / name).chmod(0o755)
            env = dict(os.environ, PATH=f"{tmp}{os.pathsep}{os.environ['PATH']}", RUNNER_TEMP=tmp,
                       FAKE_TEAM=team, GITHUB_REPOSITORY="somebody/neodesk-client",
                       GITHUB_REPOSITORY_ID=repository_id, MACOS_P12_BASE64="eA==", MACOS_P12_PASSWORD="x",
                       MACOS_CODESIGN_IDENTITY="Developer ID Application")
            for name in ("GITHUB_ENV", "EXPECTED_TEAM_ID"):
                env.pop(name, None)
            return subprocess.run(["bash", str(SCRIPT), "keychain"], env=env,
                                  capture_output=True, text=True, timeout=60)

    def test_the_team_of_the_certificate(self) -> None:
        for team, repository_id, signs in (("8ZANF9LQ39", "1468068851", True),
                                           ("AAAAAAAAAA", "1468068851", False),
                                           ("AAAAAAAAAA", "1", True)):
            with self.subTest(team=team, repository_id=repository_id):
                out = self.run_keychain(team, repository_id)
                self.assertEqual(out.returncode == 0, signs, out.stdout + out.stderr)


class Notarize(unittest.TestCase):
    def run_notarize(self, upload_fails: int) -> tuple[subprocess.CompletedProcess, int, str]:
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            for name, text in (("rcodesign", RCODESIGN), ("xcrun", XCRUN)):
                (bin_dir / name).write_text(text)
                (bin_dir / name).chmod(0o755)
            app = Path(tmp) / "NeoDesk Desktop.app"
            app.mkdir()
            env = dict(os.environ, PATH=f"{bin_dir}{os.pathsep}{os.environ['PATH']}", RUNNER_TEMP=tmp,
                       FAKE_DIR=tmp, FAKE_UPLOAD_FAILS=str(upload_fails), NOTARY_RETRY_SLEEP="0",
                       MACOS_NOTARIZE_JSON='{"issuer_id": "issuer", "key_id": "key", "private_key": "key"}')
            out = subprocess.run(["bash", str(SCRIPT), "notarize", str(app)], env=env,
                                 capture_output=True, text=True, timeout=60)
            submits = int((Path(tmp) / "submits").read_text())
            stapled = (Path(tmp) / "xcrun").read_text() if (Path(tmp) / "xcrun").exists() else ""
            return out, submits, stapled

    def test_accepted_at_once(self) -> None:
        out, submits, stapled = self.run_notarize(0)
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        self.assertEqual(submits, 1)
        self.assertIn("stapler staple", stapled)

    def test_a_failed_upload_is_sent_again(self) -> None:
        out, submits, stapled = self.run_notarize(2)
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        self.assertEqual(submits, 3)
        self.assertIn("stapler staple", stapled)
        self.assertIn("sending NeoDesk Desktop.app again", out.stdout)

    def test_gives_up_after_three_uploads(self) -> None:
        out, submits, stapled = self.run_notarize(5)
        self.assertNotEqual(out.returncode, 0)
        self.assertEqual(submits, 3)
        self.assertEqual(stapled, "")
        self.assertIn("failed 3 times", out.stderr)
        self.assertIn("Apple got no file to check", out.stderr)


if __name__ == "__main__":
    unittest.main()
