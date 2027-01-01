#!/usr/bin/env python3
"""Tests for licences.py: a part without a licence text stops the build.

    python3 scripts/test_licences.py
"""

import json
import plistlib
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import licences  # noqa: E402

LOCK = '''PODS:
  - FlutterMacOS (1.0.0)
  - FMDB (2.7.12):
    - FMDB/standard (= 2.7.12)
  - FMDB/standard (2.7.12)
  - sqflite (0.0.2):
    - FlutterMacOS
    - FMDB (>= 2.7.5)

DEPENDENCIES:
  - FlutterMacOS (from `Flutter/ephemeral`)

SPEC REPOS:
  trunk:
    - FMDB

EXTERNAL SOURCES:
  FlutterMacOS:
    :path: Flutter/ephemeral
'''


class Licences(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.dir = Path(folder.name)

    def write(self, name, text=''):
        path = self.dir / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding='utf-8')
        return path

    def test_native_code_needs_a_licence_file_next_to_it(self):
        self.write('LICENSE', "the crate's own")
        self.write('vendor/libplanted/src/planted.c')
        self.write('tests/only_a_test.c')
        self.assertEqual(licences.native_without_text(self.dir), {'vendor': 'vendor/libplanted/src/planted.c'})
        self.write('vendor/libplanted/COPYING', 'its text')
        self.assertEqual(licences.native_without_text(self.dir), {})

    def test_a_crates_own_text_replaces_the_template(self):
        package = {'manifest_path': str(self.write('Cargo.toml')), 'source': 'registry+x'}
        self.assertEqual(licences.own_texts(package, 'MIT'), [])
        self.write('license-mit', 'Copyright (c) Somebody')
        self.write('license-apache-2.0', 'Apache')
        self.assertEqual(licences.own_texts(package, 'MIT'), ['Copyright (c) Somebody'])

    def pods(self, entries):
        self.write('Manifest.lock', LOCK)
        path = self.write('Target Support Files/Pods-Runner/Pods-Runner-acknowledgements.plist')
        path.write_bytes(plistlib.dumps({'PreferenceSpecifiers': entries}))
        return licences.pods(self.dir)

    def test_a_pod_from_outside_needs_a_text(self):
        with self.assertRaisesRegex(licences.Unknown, 'FMDB'):
            self.pods([{'Title': 'sqflite', 'FooterText': 'BSD'}])
        parts = self.pods([{'Title': 'FMDB', 'License': 'MIT', 'FooterText': 'Copyright (c) Flying Meat'}])
        self.assertEqual(parts, [dict(name='FMDB', version='2.7.12', licence='MIT', text='Copyright (c) Flying Meat')])

    def test_a_crate_of_the_standard_library_needs_a_text(self):
        page = ('<h2 id="in-tree-files">In-tree files</h2><p>License: MIT</p>'
                '<h3>📦 planted-1.0.0</h3><p><b>License:</b> Odd</p>%s')
        self.write('licenses/MIT.txt', 'the MIT text')
        with self.assertRaisesRegex(licences.Unknown, 'planted-1.0.0'):
            licences.standard_library(self.write('page.html', page % ''))
        parts = licences.standard_library(self.write('page.html', page % '<pre>A &#38; B</pre>'))
        self.assertIn('the MIT text', parts[0]['text'])
        self.assertEqual((parts[1]['name'], parts[1]['text']), ('Rust standard library: planted-1.0.0', 'A & B'))

    def test_the_source_tree_names_only_known_parts(self):
        self.assertEqual(licences.named_parts(), [])

    def test_a_new_library_in_the_source_tree_is_found(self):
        ports = [{'name': 'aom'}, {'name': 'libplanted'}, {'name': 'cpu-features', 'platform': 'android'}]
        self.write('vcpkg.json', json.dumps({'dependencies': ports}))
        self.write('res/msi/CustomActions/packages.config', '<package id="Planted.Native" version="1" />')
        self.write('src/planted.c', '/* Copyright 2020 Somebody */')
        self.write('src/ours.c', '/* The tray icon */')
        with mock.patch.object(licences, 'ROOT', self.dir):
            unknown = licences.named_parts()
        self.assertEqual([u.split(' (')[0].split(',')[0] for u in unknown],
                         ['vcpkg port libplanted', 'NuGet package Planted.Native', 'src/planted.c'])

    def test_only_two_parts_are_exceptions(self):
        self.assertEqual(sorted(licences.PARTS['by-source']), ['hwcodec', 'impersonate_system'])


if __name__ == '__main__':
    unittest.main()
