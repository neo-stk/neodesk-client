#!/usr/bin/env python3
"""Check report_nightly.sh with a stand-in gh: one issue, not one a night."""
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / 'report_nightly.sh'
GH = '''#!/bin/sh
case "$1 $2" in
  "issue list") echo "$OPEN_ISSUE" ;;
  api*) echo "- [a job](https://example.test/job)" ;;
  *) echo "$1 $2 $3" >> "$CALLS" ;;
esac
'''


def calls(failed, passed, open_issue=''):
    with tempfile.TemporaryDirectory() as folder:
        gh = Path(folder, 'gh')
        gh.write_text(GH)
        gh.chmod(0o755)
        log = Path(folder, 'calls')
        log.touch()
        subprocess.run(['bash', str(SCRIPT)], check=True, stdout=subprocess.DEVNULL, env=dict(
            os.environ, PATH=f'{folder}{os.pathsep}{os.environ["PATH"]}', CALLS=str(log), OPEN_ISSUE=open_issue,
            FAILED=failed, PASSED=passed, GITHUB_SERVER_URL='https://example.test', GITHUB_REPOSITORY='o/r',
            GITHUB_RUN_ID='1', GITHUB_SHA='0123456789abcdef'))
        return log.read_text().splitlines()


class ReportNightly(unittest.TestCase):
    def test_the_first_failed_night_opens_an_issue(self):
        self.assertEqual(calls('true', 'false'), ['issue create -R'])

    def test_the_next_failed_night_leaves_it_alone(self):
        self.assertEqual(calls('true', 'false', '7'), [])

    def test_a_green_night_closes_it(self):
        self.assertEqual(calls('false', 'true', '7'), ['issue close 7'])
        self.assertEqual(calls('false', 'true'), [])

    def test_a_cancelled_night_says_nothing(self):
        self.assertEqual(calls('false', 'false', '7'), [])


if __name__ == '__main__':
    unittest.main()
