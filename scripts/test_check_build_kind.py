#!/usr/bin/env python3
"""Check check_build_kind.py, the runner-side build-kind guard."""
from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_build_kind as cbk  # noqa: E402


def library(marker: bytes) -> str:
    path = Path(tempfile.mkdtemp()) / "librustdesk.so"
    path.write_bytes(b"\x00\x01ELF padding " + marker + b" more bytes\x00")
    return str(path)


class CheckBuildKind(unittest.TestCase):
    def test_a_companion_build_passes(self) -> None:
        self.assertEqual(cbk.main([library(cbk.COMPANION)], {"NEODESK_GENERIC_SUPPORT": "1"}), 0)

    def test_a_companion_wanted_but_desktop_built_fails(self) -> None:
        # The #559 failure: the variables did not reach the container, so cargo
        # built a Desktop while the job asked for a Companion. The container
        # check passes; this must not.
        self.assertEqual(cbk.main([library(cbk.DESKTOP)], {"NEODESK_GENERIC_SUPPORT": "1"}), 1)

    def test_an_embedded_config_counts_as_a_companion(self) -> None:
        self.assertEqual(cbk.main([library(cbk.DESKTOP)], {"NEODESK_SUPPORT_CONFIG_B64": "c2lnbmVk"}), 1)

    def test_a_desktop_build_passes(self) -> None:
        self.assertEqual(cbk.main([library(cbk.DESKTOP)], {}), 0)

    def test_a_desktop_job_with_a_companion_library_fails(self) -> None:
        self.assertEqual(cbk.main([library(cbk.COMPANION)], {}), 1)

    def test_a_library_without_a_marker_fails(self) -> None:
        self.assertEqual(cbk.main([library(b"nothing here")], {"NEODESK_GENERIC_SUPPORT": "1"}), 1)

    def test_a_missing_library_fails(self) -> None:
        self.assertEqual(cbk.main(["/no/such/path/*.so"], {"NEODESK_GENERIC_SUPPORT": "1"}), 1)

    def test_empty_variables_mean_a_desktop(self) -> None:
        self.assertEqual(cbk.main([library(cbk.DESKTOP)], {"NEODESK_GENERIC_SUPPORT": "", "NEODESK_SUPPORT_CONFIG_B64": ""}), 0)


if __name__ == "__main__":
    unittest.main()
