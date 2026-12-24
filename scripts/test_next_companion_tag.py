#!/usr/bin/env python3
"""Check next_companion_tag.py, which names and checks a Companion release."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from next_companion_tag import TagError, check_companion_tag, next_companion_tag  # noqa: E402


class NextCompanionTag(unittest.TestCase):
    def test_takes_the_version_of_the_client(self) -> None:
        tags = ["companion-v1.0.1\n", "desktop-v27.1.0\n", "companion-v27.1.0-rc.1\n"]
        self.assertEqual(next_companion_tag("27.1.0", tags), "companion-v27.1.0")

    def test_refuses_a_released_version(self) -> None:
        with self.assertRaises(TagError):
            next_companion_tag("27.1.0", ["companion-v27.1.0\n"])

    def test_a_tag_names_the_version_of_the_client(self) -> None:
        check_companion_tag("27.1.0", "companion-v27.1.0")
        check_companion_tag("27.1.0", "companion-v27.1.0-rc.1")
        for tag in ("companion-v27.1.1", "companion-v27.1.01", "companion-v1.0.2", "desktop-v27.1.0"):
            with self.assertRaises(TagError):
                check_companion_tag("27.1.0", tag)


if __name__ == "__main__":
    unittest.main()
