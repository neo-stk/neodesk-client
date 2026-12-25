#!/usr/bin/env python3
"""Check report_nightly.sh with a stand-in gh: one issue, not one a night."""
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / 'report_nightly.sh'
GH = '''#!/bin/sh
case "$1 $2" in
  "issue list") echo "$OPEN_ISSUE" ;;
  api*) while [ "$1" != --jq ]; do shift; done; jq -r "$2" "$JOBS" ;;
  *) echo "$1 $2 $3" >> "$CALLS" ;;
esac
'''


def calls(jobs, passed, open_issue=''):
    """What the script does after a night with these jobs: (conclusion, runner)."""
    with tempfile.TemporaryDirectory() as folder:
        gh = Path(folder, 'gh')
        gh.write_text(GH)
        gh.chmod(0o755)
        page = Path(folder, 'jobs.json')
        page.write_text(json.dumps({'jobs': [
            {'name': 'a job', 'html_url': 'https://example.test/job', 'conclusion': conclusion, 'runner_name': runner}
            for conclusion, runner in jobs]}))
        log = Path(folder, 'calls')
        log.touch()
        subprocess.run(['bash', str(SCRIPT)], check=True, stdout=subprocess.DEVNULL, env=dict(
            os.environ, PATH=f'{folder}{os.pathsep}{os.environ["PATH"]}', CALLS=str(log), OPEN_ISSUE=open_issue,
            JOBS=str(page), PASSED=passed, GITHUB_SERVER_URL='https://example.test', GITHUB_REPOSITORY='o/r',
            GITHUB_RUN_ID='1', GITHUB_SHA='0123456789abcdef'))
        return log.read_text().splitlines()


GREEN = ('success', 'runner 1')
RED = ('failure', 'runner 2')


class ReportNightly(unittest.TestCase):
    def test_the_first_failed_night_opens_an_issue(self):
        self.assertEqual(calls([GREEN, RED], 'false'), ['issue create -R'])

    def test_a_job_that_ran_into_its_time_limit_counts_as_failed(self):
        self.assertEqual(calls([GREEN, ('cancelled', 'runner 3')], 'false'), ['issue create -R'])

    def test_the_next_failed_night_leaves_it_alone(self):
        self.assertEqual(calls([RED], 'false', '7'), [])

    def test_a_green_night_closes_it(self):
        self.assertEqual(calls([GREEN], 'true', '7'), ['issue close 7'])
        self.assertEqual(calls([GREEN], 'true'), [])

    def test_a_job_without_a_runner_says_nothing(self):
        self.assertEqual(calls([GREEN, ('cancelled', '')], 'false'), [])
        self.assertEqual(calls([GREEN, ('cancelled', None)], 'false', '7'), [])


if __name__ == '__main__':
    unittest.main()
