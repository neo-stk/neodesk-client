#!/usr/bin/env python3
"""Check release_tag.sh against a gh that keeps the tags in a file."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "release_tag.sh"
GH = """#!/usr/bin/env python3
import json, os, subprocess, sys
from pathlib import Path
state = Path(os.environ["STATE"])
s = json.loads(state.read_text())
if sys.argv[2:4] == ["-X", "POST"]:
    s["tries"] += 1
    refused = s["tries"] <= s["refuse"]
    if not refused:
        ref, sha = (a.split("=", 1)[1] for a in (sys.argv[6], sys.argv[8]))
        s["refs"].append({"ref": ref, "object": {"type": "commit", "sha": sha}})
    state.write_text(json.dumps(s))
    sys.exit("gh: Resource not accessible by integration (HTTP 403)" if refused else 0)
path, jq = sys.argv[2], sys.argv[4]
answer = s["refs"] if "matching-refs" in path else {"object": {"sha": "built"}}
subprocess.run(["jq", "-r", jq], input=json.dumps(answer), text=True, check=True)
"""


def ref(name: str, sha: str, kind: str = "commit") -> dict:
    return {"ref": f"refs/tags/{name}", "object": {"type": kind, "sha": sha}}


class ReleaseTag(unittest.TestCase):
    def run_script(self, refs: list[dict], refuse: int = 0) -> tuple[subprocess.CompletedProcess, dict]:
        with tempfile.TemporaryDirectory() as folder:
            gh, state = Path(folder) / "gh", Path(folder) / "state"
            gh.write_text(GH)
            gh.chmod(0o755)
            state.write_text(json.dumps({"refs": refs, "tries": 0, "refuse": refuse}))
            env = {**os.environ, "PATH": f"{folder}:{os.environ['PATH']}", "STATE": str(state),
                   "GITHUB_REPOSITORY": "o/r", "RELEASE_TAG_WAITS": "0 0 0"}
            done = subprocess.run([SCRIPT, "v1.0.1", "built"], env=env, capture_output=True, text=True)
            return done, json.loads(state.read_text())

    def test_a_missing_tag_is_made_on_the_built_commit(self) -> None:
        done, state = self.run_script([ref("v1.0.10", "other")])
        self.assertEqual((done.returncode, state["refs"][1:]), (0, [ref("v1.0.1", "built")]), done.stderr)

    def test_a_tag_on_the_built_commit_stays(self) -> None:
        for there in (ref("v1.0.1", "built"), ref("v1.0.1", "t1", "tag")):
            done, state = self.run_script([there])
            self.assertEqual((done.returncode, state["tries"]), (0, 0), done.stderr)

    def test_a_tag_on_another_commit_stops_the_release(self) -> None:
        done, state = self.run_script([ref("v1.0.1", "other")])
        self.assertEqual((done.returncode, state["tries"]), (1, 0))
        self.assertIn("v1.0.1 is on other", done.stderr)

    def test_a_refusal_is_tried_again_and_then_explained(self) -> None:
        # The last try counts too
        done, state = self.run_script([], refuse=2)
        self.assertEqual((done.returncode, state["tries"]), (0, 3), done.stderr)
        done, _ = self.run_script([], refuse=9)
        self.assertEqual(done.returncode, 1)
        self.assertIn("git push origin built:refs/tags/v1.0.1", done.stderr)


if __name__ == "__main__":
    unittest.main()
