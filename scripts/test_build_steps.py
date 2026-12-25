#!/usr/bin/env python3
"""Runs the steps of the desktop builds that read only this repository.

The builds do them before they compile, on runners with a long queue. A change
of a file they patch, rename or read breaks them, so the pull request checks
run them on Linux first, in a copy of the commit. The commands come out of
the workflow file: a step that is renamed there fails here.
"""
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = '.github/workflows/flutter-build.yml'

# (job, step): the Companion's name is the one that has to be put in
STEPS = [
    ('build-for-windows-flutter', 'Name the app in the file properties'),
    ('build-for-macOS', 'Name the app bundle'),
    ('build-rustdesk-linux', 'Name the app in the launcher entries'),
    ('build-for-windows-flutter', 'Patch NeoDesk sources for Flutter 3.44 (Arm64)'),
]


def run(command, copy, env=None):
    done = subprocess.run(command, cwd=copy, env=dict(os.environ, **(env or {})), text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    return done.returncode, done.stdout


def fresh_copy(folder, name):
    copy = os.path.join(folder, name)
    subprocess.run(['git', 'clone', '--quiet', '--shared', str(ROOT), copy], check=True)
    # Also what isn't committed yet, for a run on somebody's computer
    diff = subprocess.run(['git', 'diff', '--binary', '--ignore-submodules', 'HEAD'], cwd=str(ROOT), stdout=subprocess.PIPE, check=True).stdout
    if diff:
        subprocess.run(['git', 'apply', '--whitespace=nowarn'], cwd=copy, input=diff, check=True)
    return copy


def msi_sources(folder):
    """preprocess.py writes the MSI's sources from the app's folder. A stand-in
    for the app answers what it asks for."""
    copy = fresh_copy(folder, 'msi')
    app = os.path.join(folder, 'app')
    os.makedirs(os.path.join(app, 'data'))
    for name in ('librustdesk.dll', 'data/app.so', 'THIRD-PARTY-LICENSES.txt'):
        Path(app, name).write_text('x')
    version = re.search(r'^version = "(.*)"', Path(ROOT, 'Cargo.toml').read_text(encoding='utf-8'), re.M).group(1)
    exe = Path(app, 'neodesk.exe')
    exe.write_text(f'#!/bin/sh\ncase "$1" in --version) echo {version} ;; --build-date) echo "2026-01-01 00:00" ;; esac\n')
    exe.chmod(0o755)
    code, output = run([sys.executable, 'preprocess.py', '--arp', '-d', app, '--app-name', 'NeoDesk Desktop'],
                       os.path.join(copy, 'res', 'msi'))
    if code == 0:
        import xml.dom.minidom
        for file in Path(copy, 'res', 'msi').rglob('*.wx[sl]'):
            try:
                xml.dom.minidom.parse(str(file))
            except Exception as err:
                return 1, f'{file.relative_to(copy)}: {err}'
        files = Path(copy, 'res/msi/Package/Components/RustDesk.wxs').read_text(encoding='utf-8')
        if 'THIRD-PARTY-LICENSES.txt' not in files:
            return 1, 'the files of the app are not in RustDesk.wxs'
    return code, output


def linux_features(folder):
    """The Linux app is compiled and packed with one feature list, and
    licences.py has the same."""
    sys.path.insert(0, str(ROOT / 'scripts'))
    import licences
    code, output = run([sys.executable, 'build.py', '--flutter', '--hwcodec', '--unix-file-copy-paste', '--print-features'], str(ROOT))
    built = set(output.strip().splitlines()[-1].split(',')) if code == 0 else set()
    listed = next(set(f.split(',')) for kind, target, f in licences.SHIPPED
                  if kind == 'desktop' and target == 'x86_64-unknown-linux-gnu')
    return (0, '') if built == listed else (1, f'build.py: {sorted(built)}\nscripts/licences.py: {sorted(listed)}\n{output}')


def ignored_checks():
    """bash goes on after a failed line that starts with "!", so as a check it
    counts only as the last line of a step."""
    found = []
    for file in sorted(Path(ROOT, '.github/workflows').glob('*.yml')):
        for job in yaml.safe_load(file.read_text(encoding='utf-8'))['jobs'].values():
            for step in job.get('steps', []):
                lines = [line.strip() for line in step.get('run', '').splitlines() if line.strip()]
                found += [f'{file.name}, {step.get("name")}: {line}' for line in lines[:-1] if line.startswith('! ')]
    return (1, '\n'.join(found)) if found else (0, '')


def main():
    jobs = yaml.safe_load(Path(ROOT, WORKFLOW).read_text(encoding='utf-8'))['jobs']
    results = []
    with tempfile.TemporaryDirectory() as folder:
        for number, (job, name) in enumerate(STEPS):
            step = next((s for s in jobs[job]['steps'] if s.get('name') == name), None)
            if step is None or '${{' in step['run']:
                results.append((name, 1, f'{WORKFLOW} has no such step in {job}, or it needs an expression'))
                continue
            code, output = run(['bash', '-eo', 'pipefail', '-c', step['run']], fresh_copy(folder, str(number)),
                               {'APP_DISPLAY_NAME': 'NeoDesk Companion'})
            results.append((name, code, output))
        code, output = run(['git', 'apply', '--check', '.github/patches/flutter_3.22_bridge_pubspec.lock.diff'], str(ROOT))
        results.append(('The lock patch of the bridge job', code, output))
        results.append(('The sources of the MSI', *msi_sources(folder)))
        results.append(('The features of the Linux app', *linux_features(folder)))
        results.append(('The checks of the workflows stop their step', *ignored_checks()))
    for name, code, output in results:
        print(f"{name}: {'ok' if code == 0 else 'FAILED'}")
        if code != 0:
            print(output)
    sys.exit(1 if any(code for _, code, _ in results) else 0)


if __name__ == '__main__':
    main()
