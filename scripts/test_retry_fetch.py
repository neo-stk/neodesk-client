#!/usr/bin/env python3
"""Exercise the release fetch retry without a network connection."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


RETRY = Path(__file__).resolve().parents[1] / ".github/scripts/retry-fetch.sh"


class RetryFetchTest(unittest.TestCase):
    def run_fetch(self, successes_after):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            sleep = scratch / "sleep"
            sleep.write_text("#!/bin/sh\nexit 0\n")
            sleep.chmod(0o755)
            command = (
                'printf ".\\n" >> "$1"; '
                'if [ "$(wc -l < "$1")" -lt "$2" ]; then exit 6; fi'
            )
            attempts = scratch / "attempts"
            result = subprocess.run(
                ["bash", RETRY, "sh", "-c", command, "fetch", attempts, str(successes_after)],
                env={**os.environ, "PATH": f"{scratch}{os.pathsep}{os.environ['PATH']}"},
                capture_output=True,
                text=True,
                timeout=5,
            )
            return result.returncode, len(attempts.read_text().splitlines())

    def test_a_transient_fetch_failure_is_retried(self):
        self.assertEqual(self.run_fetch(successes_after=2), (0, 2))

    def test_the_last_failure_is_returned_after_three_attempts(self):
        self.assertEqual(self.run_fetch(successes_after=4), (6, 3))


if __name__ == "__main__":
    unittest.main()
