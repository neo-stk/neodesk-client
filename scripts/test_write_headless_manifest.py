#!/usr/bin/env python3
"""Check write_headless_manifest.py: the manifest lists NeoDesk Headless's
packages of one version under the names the updater asks for
(src/updater/release.rs), and nothing of Desktop's."""

from __future__ import annotations

import hashlib
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from write_headless_manifest import build_manifest  # noqa: E402


def packages(version: str) -> dict[str, tuple[str, str, str]]:
    return {
        f"neodesk-headless_{version}_amd64.deb": ("linux", "x86_64", "deb"),
        f"neodesk-headless_{version}_arm64.deb": ("linux", "aarch64", "deb"),
        f"neodesk-headless-{version}.x86_64.rpm": ("linux", "x86_64", "rpm"),
        f"neodesk-headless-{version}.aarch64.rpm": ("linux", "aarch64", "rpm"),
        f"neodesk-headless-{version}-linux-x86_64.tar.gz": ("linux", "x86_64", "tar.gz"),
        f"neodesk-headless-{version}-linux-aarch64.tar.gz": ("linux", "aarch64", "tar.gz"),
        f"neodesk-headless-{version}-windows-x86_64.zip": ("windows", "x86_64", "zip"),
    }


class WriteHeadlessManifest(unittest.TestCase):
    def folder(self, *names: str) -> Path:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        for name in names:
            (Path(tmp.name) / name).write_bytes(name.encode())
        return Path(tmp.name)

    def test_lists_every_package_and_nothing_of_desktop(self) -> None:
        for version in ("1.7.2", "1.8.0-rc.1"):
            want = packages(version)
            folder = self.folder(
                *want,
                f"neodesk-{version}-windows-x86_64.msi",
                f"neodesk-{version}-linux-x86_64.deb",
                "neodesk-desktop-manifest.json",
                "neodesk-headless-manifest.json",
                "SHA256SUMS",
            )
            manifest = build_manifest(folder, version, "abc")
            self.assertEqual(manifest["schema_version"], 1)
            self.assertEqual(manifest["sku"], "neodesk-headless")
            self.assertEqual(manifest["version"], version)
            self.assertEqual(manifest["source_commit"], "abc")
            self.assertEqual({a["name"]: (a["platform"], a["arch"], a["format"]) for a in manifest["assets"]}, want)
            for asset in manifest["assets"]:
                data = asset["name"].encode()
                self.assertEqual((asset["sha256"], asset["size"]), (hashlib.sha256(data).hexdigest(), len(data)))

    def test_refuses_another_version_or_name(self) -> None:
        for stray in (
            "neodesk-headless_1.7.1_amd64.deb",
            "neodesk-headless-1.7.1-windows-x86_64.zip",
            "neodesk-headless-1.7.2-rc.1.x86_64.rpm",
            "neodesk-headless_1.7.2_armhf.deb",
            "neodesk-headless-1.7.2-linux-x86_64.tar.gz.part",
        ):
            with self.subTest(stray), self.assertRaises(SystemExit):
                build_manifest(self.folder(*packages("1.7.2"), stray), "1.7.2", "abc")

    def test_refuses_a_folder_without_headless(self) -> None:
        with self.assertRaises(SystemExit):
            build_manifest(self.folder("neodesk-1.7.2-linux-x86_64.deb"), "1.7.2", "abc")


if __name__ == "__main__":
    unittest.main()
