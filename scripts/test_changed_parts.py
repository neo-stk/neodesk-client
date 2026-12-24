#!/usr/bin/env python3
"""Check changed_parts.py: a rule too narrow lets a broken system through."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from changed_parts import EVERYTHING, SYSTEMS, parts  # noqa: E402


class ChangedParts(unittest.TestCase):
    def test_shared_rust_is_checked_for_every_system(self):
        for path in ('src/client.rs', 'src/service.rs', 'src/server/connection.rs', 'src/platform/mod.rs',
                     'src/privacy_mode.rs', 'build.rs'):
            self.assertEqual(parts([path]), SYSTEMS, path)

    def test_what_no_rule_names_needs_everything(self):
        for path in ('libs/hbb_common', 'libs/scrap/src/lib.rs', 'Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml',
                     '.cargo/config.toml', 'vcpkg.json', '.gitmodules', '.github/workflows/tests.yml',
                     'something/new.txt'):
            self.assertEqual(parts([path]), EVERYTHING, path)

    def test_one_system_does_not_ask_for_the_other(self):
        self.assertEqual(parts(['src/platform/macos/run_copy.rs', 'src/platform/macos.mm']), {'rust', 'macos'})
        self.assertEqual(parts(['src/platform/windows.rs']), {'rust', 'windows'})

    def test_dart_and_texts_need_no_other_system(self):
        self.assertEqual(parts(['flutter/lib/main.dart', 'src/lang/de.rs']), {'rust', 'flutter'})

    def test_the_parts_of_all_files_add_up(self):
        self.assertEqual(parts(['README.md']), set())
        self.assertEqual(parts(['README.md', 'src/platform/windows.rs', 'src/platform/macos.rs']), SYSTEMS)


if __name__ == '__main__':
    unittest.main()
