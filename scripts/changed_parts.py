#!/usr/bin/env python3
"""Which checks a pull request needs, from the files it changes.

Reads the changed paths from stdin, one per line, and prints a line
"<part>=true" or "<part>=false" for the Tests workflow:

  rust         the app's Rust tests on Linux
  rust_flutter the same tests with the flutter feature Desktop is built with
  libraries    the tests of hbb_common, scrap and the portable launcher
  flutter      the Flutter tests
  macos        the type check for macOS
  windows      the type check for Windows

A path no rule names needs everything, so a new folder is checked until
someone decides otherwise.

Mac runners are scarce, so shared Rust code doesn't ask for one here: it is
checked for macOS on main, after the merge.

  gh api --paginate repos/<repo>/pulls/<n>/files --jq '.[]|.filename,.previous_filename//empty' \
    | python3 scripts/changed_parts.py
"""
import re
import sys

PARTS = ('rust', 'rust_flutter', 'libraries', 'flutter', 'macos', 'windows')
EVERYTHING = set(PARTS)
SHARED = {'rust', 'windows'}
# Sessions and file transfers, most of which only the flutter feature compiles
SESSION = SHARED | {'rust_flutter'}

# The first rule that matches a path decides
RULES = [
    (r'.*\.md|docs/.*|release-notes/.*|LICENCE|\.gitignore|\.github/ISSUE_TEMPLATE/.*', set()),
    # The scripts job runs on every pull request, and these workflows and the
    # packaging have checks of their own
    (r'scripts/.*|packaging/.*|res/update/.*|\.github/(?!workflows/(tests|bridge)\.yml).*', set()),
    # Texts: languages_fit_test.dart and others read them
    (r'src/lang/.*', {'rust', 'flutter'}),
    # The Dart side of the bridge is made from these
    (r'src/flutter[^/]*\.rs', SESSION | {'flutter'}),
    (r'src/lang\.rs', SHARED | {'flutter'}),
    (r'src/client(\.rs|/.*)|src/ui_(cm_|session_|)interface\.rs', SESSION),
    # Mac files, wherever they are; src/service.rs is the Mac's service program
    (r'src/(.*/)?mac(os)?(\.rs|\.mm|/.*)|src/platform/(privileges_scripts/.*|delegate\.rs)|src/service\.rs', {'rust', 'macos'}),
    (r'src/platform/windows.*|src/privacy_mode/win_.*|src/headless/windows\.rs', {'rust', 'windows'}),
    (r'src/platform/linux.*|src/platform/gtk_sudo\.rs', {'rust'}),
    (r'src/.*', SHARED),
    (r'build\.rs', SHARED | {'macos'}),
    (r'libs/portable/.*', {'libraries'}),
    # Rust tests read flutter/lib (src/lang.rs, src/ui_session_interface.rs)
    # and flutter/test/nd/home_status_cases.txt (src/tray_model.rs)
    (r'flutter/(lib|test)/.*', {'rust', 'flutter'}),
    (r'flutter/.*', {'flutter'}),
]


def parts(paths):
    needed = set()
    for path in paths:
        needed |= next((found for rule, found in RULES if re.fullmatch(rule, path)), EVERYTHING)
    return needed


def main():
    needed = parts(line.strip() for line in sys.stdin if line.strip())
    for part in PARTS:
        print(f'{part}={str(part in needed).lower()}')


if __name__ == '__main__':
    main()
