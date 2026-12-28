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

    def test_keeps_a_systems_only_cache_when_others_are_refreshed(self) -> None:
        # The Intel Mac build was cancelled, so it saved no new cache, while the
        # other systems saved one. Its one cache is the newest of its family and
        # must stay; only the genuinely superseded old caches go. Otherwise the
        # Intel type check would have no cache to restore (it builds no cache of
        # its own) and would fall back to building vcpkg from source.
        self.assertEqual(
            self.ids(
                cache(1, f"vcpkg-macos-15-intel-x64-osx-{COMMIT}-{HASH_A}-100"),  # the only Intel cache
                cache(2, f"vcpkg-macos-26-arm64-osx-{COMMIT}-{HASH_A}-100"),      # old arm
                cache(3, f"vcpkg-ubuntu-22.04-x64-linux-{COMMIT}-{HASH_A}-100"),  # old linux
                cache(4, f"vcpkg-macos-26-arm64-osx-{COMMIT}-{HASH_B}-200"),      # new arm
                cache(5, f"vcpkg-ubuntu-22.04-x64-linux-{COMMIT}-{HASH_B}-200"),  # new linux
            ),
            [3, 2],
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
