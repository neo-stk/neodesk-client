#!/usr/bin/env python3
"""Check changed_parts.py: a rule too narrow lets a broken system through."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from changed_parts import EVERYTHING, SESSION, SHARED, parts  # noqa: E402


class ChangedParts(unittest.TestCase):
    def test_shared_rust_is_checked_for_windows_and_waits_for_no_mac(self):
        for path in ('src/server/service.rs', 'src/platform/mod.rs', 'src/privacy_mode.rs'):
            self.assertEqual(parts([path]), SHARED, path)
        self.assertEqual(parts(['src/lang.rs']), SHARED | {'flutter'})

    def test_session_code_runs_the_tests_with_the_flutter_feature(self):
        for path in ('src/client.rs', 'src/client/io_loop.rs', 'src/ui_cm_interface.rs',
                     'src/ui_session_interface.rs', 'src/ui_interface.rs'):
            self.assertEqual(parts([path]), SESSION, path)
        for path in ('src/flutter.rs', 'src/flutter_ffi.rs'):
            self.assertEqual(parts([path]), SESSION | {'flutter'}, path)
        self.assertIn('rust_flutter', parts(['libs/hbb_common']))

    def test_every_mac_file_asks_for_the_mac(self):
        for path in ('src/fleet/wazuh/mac.rs', 'src/whiteboard/macos.rs', 'src/privacy_mode/macos.rs',
                     'src/resource_control/drives/macos.rs', 'src/resource_control/macos/health.rs',
                     'src/platform/macos.mm', 'src/platform/privileges_scripts/update.scpt', 'src/service.rs',
                     'build.rs'):
            self.assertIn('macos', parts([path]), path)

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
        self.assertEqual(parts(['README.md', 'src/platform/windows.rs', 'src/platform/macos.rs']), SHARED | {'macos'})


if __name__ == '__main__':
    unittest.main()
