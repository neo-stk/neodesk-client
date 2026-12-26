#!/usr/bin/env python3
"""Compiles and runs the tests of modules that need only the standard library.

Each of them is a crate of its own here, so it can't use anything of the app
(`crate::...`). In exchange its tests run on every system within seconds. The
Windows build runs this before it compiles the app, and the pull request checks
run it on Linux.
"""
import concurrent.futures
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MODULES = [
    'src/platform/windows/install_commands.rs',
    'src/platform/windows/link_schemes.rs',
    'src/platform/marker_font.rs',
    'src/platform/macos/renamed_bundle.rs',
    'src/onboard/grants.rs',
    'src/onboard/device_key.rs',
    'src/onboard/install_file.rs',
    'src/onboard/companion_policy.rs',
    'src/onboard/scam_guard.rs',
    'src/hbbs_http/pairing_proof.rs',
    'src/fleet/quote.rs',
    'src/tray_model.rs',
]


def run(module, folder):
    binary = os.path.join(folder, Path(module).stem + '_test' + ('.exe' if os.name == 'nt' else ''))
    for command in (['rustc', '--edition', '2021', '--test', module, '-o', binary], [binary]):
        done = subprocess.run(command, cwd=str(ROOT), stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        if done.returncode != 0:
            return module, False, done.stdout.decode('utf-8', 'replace')
    return module, True, done.stdout.decode('utf-8', 'replace')


def main():
    failed = False
    with tempfile.TemporaryDirectory() as folder, concurrent.futures.ThreadPoolExecutor(4) as pool:
        for module, passed, output in pool.map(lambda m: run(m, folder), MODULES):
            result = next((line for line in output.splitlines() if line.startswith('test result')), '')
            print(f"{module}: {result if passed else 'FAILED'}", flush=True)
            if not passed:
                failed = True
                print(output, flush=True)
    sys.exit(1 if failed else 0)


if __name__ == '__main__':
    main()
