#!/usr/bin/env python3
"""Check release_target.sh against a gh that answers from a table."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "release_target.sh"
GH = """#!/usr/bin/env python3
import json, os, subprocess, sys
answers = json.loads(os.environ["ANSWERS"])
path, jq = sys.argv[2], sys.argv[4]
if path not in answers:
    sys.exit(f"gh: Not Found (HTTP 404): {path}")
subprocess.run(["jq", "-r", jq], input=json.dumps(answers[path]), text=True, check=True)
"""


def workflows(sha: str) -> list[dict]:
    return [{"name": "scripts", "sha": "0"}, {"name": "workflows", "sha": sha}]


class ReleaseTarget(unittest.TestCase):
    def target(self, tags: list[dict], main: str = "w1", **more: object) -> subprocess.CompletedProcess:
        answers = {
            "repos/o/r": {"default_branch": "main"},
            "repos/o/r/git/matching-refs/tags/v1.0.1": tags,
            "repos/o/r/contents/.github?ref=built": workflows("w1"),
            "repos/o/r/contents/.github?ref=main": workflows(main),
            **more,
        }
        with tempfile.TemporaryDirectory() as folder:
            gh = Path(folder) / "gh"
            gh.write_text(GH)
            gh.chmod(0o755)
            env = {**os.environ, "PATH": f"{folder}:{os.environ['PATH']}", "ANSWERS": json.dumps(answers), "GITHUB_REPOSITORY": "o/r"}
            return subprocess.run([SCRIPT, "v1.0.1", "built"], env=env, capture_output=True, text=True)

    def ref(self, name: str, sha: str, kind: str = "commit") -> dict:
        return {"ref": f"refs/tags/{name}", "object": {"type": kind, "sha": sha}}

    def test_a_missing_tag_goes_on_the_built_commit(self) -> None:
        done = self.target([self.ref("v1.0.10", "other")])
        self.assertEqual((done.returncode, done.stdout, done.stderr), (0, "built\n", ""))

    def test_an_existing_tag_needs_no_commit(self) -> None:
        self.assertEqual(self.target([self.ref("v1.0.1", "built")]).stdout, "")
        annotated = self.target([self.ref("v1.0.1", "t1", "tag")], **{"repos/o/r/git/tags/t1": {"object": {"sha": "built"}}})
        self.assertEqual((annotated.returncode, annotated.stdout), (0, ""))

    def test_a_tag_on_another_commit_stops_the_release(self) -> None:
        done = self.target([self.ref("v1.0.1", "other")])
        self.assertEqual(done.returncode, 1)
        self.assertIn("v1.0.1 is on other", done.stderr)

    def test_says_how_to_go_on_when_the_workflows_changed(self) -> None:
        done = self.target([], main="w2")
        self.assertEqual((done.returncode, done.stdout), (0, "built\n"))
        self.assertIn("git push origin built:refs/tags/v1.0.1", done.stderr)


if __name__ == "__main__":
    unittest.main()
