#!/usr/bin/env python3
"""Check tidy_build_caches.py, which deletes caches on main."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from tidy_build_caches import superseded  # noqa: E402

MAIN = "refs/heads/main"
COMMIT, HASH_A, HASH_B = "9e593bb1" * 5, "ab" * 32, "cd" * 32


def cache(number: int, key: str, ref: str = MAIN) -> dict:
    return {"id": number, "key": key, "ref": ref, "created_at": f"2026-12-{number:02}T00:00:00Z"}


class TidyBuildCaches(unittest.TestCase):
    def ids(self, *caches: dict) -> list[int]:
        return [c["id"] for c in superseded(caches, MAIN)]

    def test_keeps_the_newest_of_each_platform(self) -> None:
        self.assertEqual(
            self.ids(
                cache(1, f"macos-aarch64-apple-darwin-rust-1.100.1-{HASH_A}"),
                cache(2, f"macos-x86_64-apple-darwin-rust-1.100.1-{HASH_A}"),
                cache(3, f"macos-aarch64-apple-darwin-rust-1.101.0-{HASH_B}"),
                cache(4, f"linux-x86_64-unknown-linux-gnu-rust-1.100.1-{HASH_A}"),
                cache(5, f"linux-aarch64-unknown-linux-gnu-rust-1.100.1-{HASH_A}"),
                cache(6, f"linux-x86_64-unknown-linux-gnu-rust-1.101.0-{HASH_B}"),
                cache(7, f"vcpkg-windows-2022-x64-windows-static-{COMMIT}-{HASH_A}-500"),
                cache(8, f"vcpkg-windows-11-arm-arm64-windows-static-{COMMIT}-{HASH_A}-500"),
                cache(9, f"vcpkg-windows-2022-x64-windows-static-{COMMIT}-{HASH_B}-501"),
                cache(10, f"linux-x86_64-unknown-linux-gnu-rust-quick-1.100.1-{HASH_A}"),
            ),
            [7, 4, 1],
        )

    def test_leaves_other_branches_and_other_caches_alone(self) -> None:
        key = "macos-aarch64-apple-darwin-rust-1.100.1-"
        self.assertEqual(
            self.ids(
                cache(1, key + HASH_A, "refs/pull/1/merge"),
                cache(2, key + HASH_B),
                cache(3, f"bridge-files-v1-flutter3.22.3-frb1.80.1-{HASH_A}"),
                cache(4, f"bridge-files-v1-flutter3.22.3-frb1.80.1-{HASH_B}"),
                cache(5, "SignCli-0.9.1-beta.26227.3"),
            ),
            [],
        )


if __name__ == "__main__":
    unittest.main()
