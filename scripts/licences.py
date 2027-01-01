#!/usr/bin/env python3
"""The licence texts of everything a package contains, in one file.

  licences.py check [--kind desktop|headless|all] [--out DIR]
      the Rust crates every build we ship links, with cargo-about, and the C
      libraries inside them, the Rust standard library, and the names in
      vcpkg.json and the MSI's projects. Compiles nothing and does all
      systems at once.
      DIR gets <kind>-<target>.json for the next command.
  licences.py file --crates DIR/<kind>-<target>.json [--features F]
                   [--vcpkg installed/<triplet>] [--pods flutter/macos/Pods]
                   [--notices NOTICES.Z] [--with NAME ...] --out FILE
      the file for a package: NeoDesk's own licence, then every part with
      its text.

Anything without a known licence is an error. res/licences/about.toml has the
licences we accept, res/licences/parts.json the parts no tool can answer for.
"""
import argparse
import concurrent.futures
import gzip
import html
import json
import os
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DATA = ROOT / 'res' / 'licences'
PARTS = json.loads((DATA / 'parts.json').read_text(encoding='utf-8'))
LICENCE_FILE = re.compile(r'(licen[cs]e|copying|notice)([-._].*)?$', re.I)
NOT_A_TEXT = re.compile(r'\.(rs|h|c|cc|cpp|py|toml|json|html)$', re.I)
NATIVE = re.compile(r'\.(c|cc|cpp|cxx|m|mm|s|asm|a|lib|o|so|dll|dylib)$', re.I)
COPYRIGHT = re.compile(r'copyright\s*(\(c\)|©|\d{4})', re.I)
# Folders of a crate that never end up in a build
SKIP_DIRS = {'tests', 'test', 'testsuite', 'examples', 'benches', 'docs', 'doc', 'assets', '.git', 'target'}

# What the packages are built with (build.py --print-features, and the
# Headless workflow)
UNIX = 'flutter,hwcodec,unix-file-copy-paste'
SHIPPED = [
    ('desktop', 'x86_64-unknown-linux-gnu', UNIX + ',drm,drm-wake'),
    ('desktop', 'aarch64-unknown-linux-gnu', UNIX + ',drm,drm-wake'),
    ('desktop', 'x86_64-pc-windows-msvc', 'flutter,hwcodec,vram'),
    ('desktop', 'aarch64-pc-windows-msvc', 'flutter,hwcodec'),
    ('desktop', 'x86_64-apple-darwin', UNIX),
    ('desktop', 'aarch64-apple-darwin', UNIX + ',screencapturekit'),
    ('headless', 'x86_64-unknown-linux-gnu', 'headless'),
    ('headless', 'aarch64-unknown-linux-gnu', 'headless'),
    ('headless', 'x86_64-pc-windows-msvc', 'headless'),
]
# The other programs in the Windows app's packages: the exe that unpacks the
# app, and the DLL of the virtual display
WINDOWS_PROGRAMS = ['libs/portable/Cargo.toml', 'libs/virtual_display/dylib/Cargo.toml']


class Unknown(Exception):
    pass


def read(path):
    return Path(path).read_text(encoding='utf-8', errors='replace').replace('\r\n', '\n').strip()


def part_text(part):
    return '\n\n'.join(read(DATA / t if (DATA / t).is_file() else ROOT / t) for t in part['texts'])


def licence_files(folder):
    return sorted(p for p in folder.iterdir()
                  if p.is_file() and LICENCE_FILE.match(p.name) and not NOT_A_TEXT.search(p.name))


def own_texts(package, licence):
    """The licence files a crate brings that cargo-about didn't recognise, such
    as license-mit: the ones named after the licence, or else all."""
    folder = Path(package['manifest_path']).parent
    files = licence_files(folder)
    # A crate from git can have its licence at the top of the repository
    while not files and (package.get('source') or '').startswith('git+') and not (folder / '.git').exists() \
            and folder != folder.parent:
        folder = folder.parent
        files = licence_files(folder)
    files = [p for p in files if p.suffix != '.spdx']
    word = licence.split('-')[0].lower()
    return [read(p) for p in [p for p in files if word in p.name.lower()] or files]


def native_without_text(folder):
    """{top folder or file: a C source or library in it} of a crate's native
    code that has no licence file next to it or above it. The crate's own
    licence doesn't say whose code that is."""
    found = {}
    for at, dirs, files in os.walk(folder):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        at = Path(at)
        if at != folder and licence_files(at):
            dirs[:] = []
            continue
        for name in sorted(files):
            if NATIVE.search(name):
                path = (at / name).relative_to(folder)
                found.setdefault(path.parts[0], path.as_posix())
    return found


def inner_texts(folder):
    """The licence files below a crate's own folder: the C library it brings."""
    for at, dirs, files in os.walk(folder):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
        if Path(at) == folder:
            continue
        for name in sorted(files):
            if LICENCE_FILE.match(name) and not NOT_A_TEXT.search(name):
                yield Path(at, name)


def cargo_about(manifest, target, features):
    tool = os.environ.get('CARGO_ABOUT') or shutil.which('cargo-about')
    if not tool:
        raise SystemExit('cargo-about is missing: cargo install --locked cargo-about --version 0.9.3')
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp, 'out.json')
        command = [tool, 'generate', '--config', str(DATA / 'about.toml'), '--manifest-path', str(manifest),
                   '--format', 'json', '--locked', '--target', target, '--output-file', str(out)]
        if features:
            command += ['--features', features.replace(',', ' ')]
        run = subprocess.run(command, capture_output=True, text=True, encoding='utf-8', errors='replace')
        if run.returncode != 0:
            log = [l for l in run.stderr.splitlines() if 'WARN' not in l]
            raise Unknown(f'cargo-about for {target}:\n' + '\n'.join(log))
        return json.loads(out.read_text(encoding='utf-8'))


def crates(target, features, manifest=ROOT / 'Cargo.toml'):
    """[{name, version, licence, text}] of the crates of one build."""
    data = cargo_about(manifest, target, features)
    found, packages = {}, {}
    for entry in data['crates']:
        package = entry['package']
        packages[(package['name'], package['version'])] = package
    for licence in data['licenses']:
        for use in licence['used_by']:
            package = use['crate']
            text = licence['text'].replace('\r\n', '\n').strip()
            # No text of its own: cargo-about gives the licence's standard
            # text, which names nobody
            texts = [text]
            if not licence.get('source_path'):
                texts = own_texts(package, licence['id'])
                if not texts:
                    by = 'By ' + ', '.join(package['authors']) + '\n\n' if package.get('authors') else ''
                    texts = [by + text]
            found.setdefault((package['name'], package['version']), []).extend((licence['id'], t) for t in texts)
    parts, unknown = [], []
    for key, package in sorted(packages.items()):
        name, version = key
        folder = Path(package['manifest_path']).parent
        ours = ROOT in folder.parents or folder == ROOT
        known = PARTS['crates'].get(name)
        if name in PARTS['by-source']:
            parts.append(dict(name=name, version=version, licence='', text='', by_source=name))
        elif known:
            parts.append(dict(name=name, version=version, licence=known['licence'], text=part_text(known)))
        elif key in found:
            if not (ours and all(i.startswith('AGPL') for i, _ in found[key])):
                parts += [dict(name=name, version=version, licence=i, text=t) for i, t in found[key]]
        elif not ours:
            unknown.append(f'{name} {version} ({package.get("source") or folder})')
        if not ours and name not in PARTS['by-source']:
            for path in inner_texts(folder):
                parts.append(dict(name=f'{name}: {path.parent.relative_to(folder).as_posix()}', version=version,
                                  licence='', text=read(path)))
            for place, example in native_without_text(folder).items():
                part = PARTS['native'].get(name, {}).get(place)
                if not part:
                    unknown.append(f'{name} {version}: the native code in {place} ({example}) has no licence text')
                elif isinstance(part, dict):
                    parts.append(dict(name=f"{name}: {part['name']}", version=version, licence=part['licence'],
                                      text=part_text(part)))
        part = PARTS['own-crates'].get(name) if ours else None
        if part and part['target'] in target:
            parts.append(dict(name=part['name'], version='', licence=part['licence'], text=part_text(part)))
    # Built by a build script and linked, so cargo sees a build dependency
    metadata = json.loads(subprocess.run(
        ['cargo', 'metadata', '--locked', '--format-version', '1', '--manifest-path', str(manifest)],
        capture_output=True, text=True, encoding='utf-8', check=True).stdout)
    versions = {p['name']: p for p in metadata['packages']}
    sources = {d['name'] for p in metadata['packages'] if (p['name'], p['version']) in packages
               for d in p['dependencies'] if d['kind'] == 'build' and d['name'].endswith('-src')}
    for name in sorted(sources & set(versions)):
        part, source = PARTS['source-crates'].get(name), versions[name]
        if not part:
            unknown.append(f"{name} {source['version']}, the source of a library the build compiles")
            continue
        parts.append(dict(name=part['name'], version=source['version'].split('+')[-1], licence=part['licence'],
                          text=read(Path(source['manifest_path']).parent / part['file'])))
    if unknown:
        raise Unknown(f'No licence known for these crates in the build for {target}. Look the licence up and add '
                      'it to res/licences/parts.json:\n  ' + '\n  '.join(unknown))
    return parts


def standard_library(page=None):
    """The Rust standard library, which is in every program, from the page its
    toolchain has about it: the library, then each crate it is built with."""
    if page is None:
        sysroot = subprocess.run(['rustc', '--print', 'sysroot'], capture_output=True, text=True, check=True, cwd=str(ROOT))
        page = Path(sysroot.stdout.strip(), 'share', 'doc', 'rust', 'COPYRIGHT-library.html')
    page = Path(page)
    if not page.is_file():
        raise Unknown(f'The Rust toolchain has no licence texts of its standard library at {page}')

    def plain(part):
        lines = [l.strip() for l in html.unescape(re.sub(r'<[^>]+>', '', part)).splitlines()]
        return '\n'.join(l for l in lines if l)

    def standard_texts(names):
        return [read(p) for p in sorted((page.parent / 'licenses').glob('*.txt')) if p.stem in names]

    library, *crates = re.split(r'<h3>', read(page))
    library = plain(library[library.index('id="in-tree-files"'):].partition('>')[2])
    parts = [dict(name='Rust standard library', version='', licence='Apache-2.0 OR MIT',
                  text='\n\n'.join([library] + standard_texts(library)))]
    unknown = []
    for crate in crates:
        name = plain(crate.partition('</h3>')[0]).split()[-1]
        if name.rpartition('-')[0] in PARTS['standard-library-other-systems']:
            continue
        licence = re.search(r'<b>License:</b>(.*?)</p>', crate, re.S)
        licence = plain(licence.group(1)) if licence else ''
        texts = [html.unescape(t).strip() for t in re.findall(r'<pre>(.*?)</pre>', crate, re.S)]
        texts = [t for t in texts if t] or standard_texts(licence)
        if not texts:
            unknown.append(name)
        parts += [dict(name=f'Rust standard library: {name}', version='', licence=licence, text=t) for t in texts]
    if unknown or not crates:
        raise Unknown(f'{page} has no licence text for: ' + (', '.join(unknown) or 'any crate'))
    return parts


def named_parts():
    """What the source tree names and a build would find out late: the vcpkg
    ports, the NuGet packages of the MSI, and files of ours that carry
    somebody else's copyright."""
    unknown = []
    for port in json.loads(read(ROOT / 'vcpkg.json'))['dependencies']:
        if port.get('platform') != 'android' and port['name'] not in PARTS['vcpkg']:
            unknown.append(f"vcpkg port {port['name']} (vcpkg.json)")
    listed = PARTS['nuget'] + PARTS['nuget-build-only']
    for path in sorted((ROOT / 'res' / 'msi').glob('*/*')):
        if path.name == 'packages.config' or path.suffix == '.wixproj':
            for name in re.findall(r'<(?:package id|PackageReference Include)="([^"]+)"', read(path)):
                if name not in listed:
                    unknown.append(f'NuGet package {name} ({path.relative_to(ROOT).as_posix()})')
    known = {p.get('file') for p in PARTS['own-crates'].values()} | {
        p.get('file') for parts in PARTS['with'].values() for p in parts}
    for top in ('src', 'libs', 'res/msi', 'flutter/linux', 'flutter/macos', 'flutter/windows'):
        for at, dirs, files in os.walk(ROOT / top):
            dirs[:] = [d for d in dirs if d not in ('target', 'build', 'Pods', 'ephemeral', '.git')]
            for name in files:
                path = Path(at, name)
                if not re.search(r'\.(c|cc|cpp|h|hpp|m|mm|swift|rs)$', name):
                    continue
                relative = path.relative_to(ROOT).as_posix()
                if relative not in known and COPYRIGHT.search('\n'.join(read(path).split('\n')[:40])):
                    unknown.append(f'{relative}, which names another copyright holder')
    return unknown


def pods(folder):
    """The CocoaPods of the macOS app that come from outside, such as a library
    a Flutter plugin asks for. The plugins are pods too and are in NOTICES.Z."""
    lock = Path(folder, 'Manifest.lock')
    if not lock.is_file():
        raise Unknown(f'No {lock}: pod install writes it')
    lock = read(lock) + '\n'
    outside = re.search(r'^SPEC REPOS:\n((?: +.*\n)+)', lock, re.M)
    names = re.findall(r'^    - "?([^"\n]+)"?$', outside.group(1), re.M) if outside else []
    texts = {}
    for path in Path(folder, 'Target Support Files').glob('Pods-*/*-acknowledgements.plist'):
        with open(str(path), 'rb') as f:
            for entry in plistlib.load(f)['PreferenceSpecifiers']:
                texts[entry.get('Title')] = (entry.get('License', ''), entry.get('FooterText', '').strip())
    parts, unknown = [], []
    for name in sorted(names):
        licence, text = texts.get(name, ('', ''))
        if not text:
            unknown.append(name)
            continue
        version = re.search(r'^  - "?' + re.escape(name) + r'(?:/[^ ]+)? \(([^)]+)\)', lock, re.M)
        parts.append(dict(name=name, version=version.group(1) if version else '', licence=licence, text=text))
    if unknown:
        raise Unknown('These CocoaPods come without a licence text:\n  ' + '\n  '.join(unknown))
    return parts


def vcpkg(installed):
    """The ports of a vcpkg triplet folder. Each port installs its licence."""
    parts, unknown = [], []
    for port in sorted(p for p in (Path(installed) / 'share').iterdir() if p.is_dir()):
        if port.name in PARTS['vcpkg-build-only'] or not (port / 'vcpkg.spdx.json').is_file():
            continue
        copyright = port / 'copyright'
        licence = PARTS['vcpkg'].get(port.name)
        if not copyright.is_file() or not licence:
            unknown.append(port.name)
            continue
        text = read(copyright)
        # FFmpeg's port installs the text of the licence its options give it
        if port.name == 'ffmpeg':
            licence = next((name for start, name in PARTS['ffmpeg'].items() if start in ' '.join(text.split())[:200]), None)
            if not licence:
                unknown.append('ffmpeg: ' + text[:80])
                continue
        spdx = json.loads((port / 'vcpkg.spdx.json').read_text(encoding='utf-8'))
        version = next((p.get('versionInfo', '') for p in spdx['packages'] if p['name'] == port.name), '')
        parts.append(dict(name=port.name, version=version, licence=licence, text=text))
    if unknown:
        raise Unknown('No licence known for these vcpkg ports. Look the licence up and add it to '
                      'res/licences/parts.json:\n  ' + '\n  '.join(unknown))
    return parts


def flutter(notices):
    """The packages in the NOTICES.Z that `flutter build` puts into the app."""
    text = gzip.decompress(Path(notices).read_bytes()).decode('utf-8')
    parts, names = [], set()
    for block in re.split(r'\n-{80}\n', text):
        packages, _, licence = block.partition('\n\n')
        packages = packages.split('\n')
        names.update(packages)
        parts.append(dict(name=', '.join(packages), version='', licence='', text=licence.strip()))
    lock = (ROOT / 'flutter' / 'pubspec.lock').read_text(encoding='utf-8')
    used = re.findall(r'^  (\S+):\n    dependency: (?!"direct dev")', lock, re.M)
    unknown = [n for n in used if n not in names and n not in PARTS['flutter-without-notice']]
    if unknown:
        raise Unknown('These Flutter packages come without a licence:\n  ' + '\n  '.join(unknown))
    return parts


def write(groups, out):
    own = read(ROOT / 'LICENCE')
    by_source = sorted({p['by_source'] for _, parts in groups for p in parts if p.get('by_source')})
    groups = [(title, [p for p in parts if not p.get('by_source')]) for title, parts in groups]
    lines = ['NeoDesk is free software under the GNU Affero General Public License, version 3.',
             'It is based on RustDesk, copyright Purslane Ltd. and the RustDesk contributors.',
             'The source code: https://github.com/neo-stk/neodesk-client', '',
             'It contains the parts below. This file has NeoDesk\'s licence first and then the',
             'licence texts that came with the parts. A text that several parts share is here once.', '']
    texts, order = {}, []
    for title, parts in groups:
        if not parts:
            continue
        lines += [title, '-' * len(title)]
        for part in parts:
            key = ' '.join(part['text'].split())
            if key not in texts:
                texts[key] = (len(order) + 1, part['text'], [])
                order.append(key)
            number, _, names = texts[key]
            label = f"{part['name']} {part['version']}".strip()
            if label not in names:
                names.append(label)
            licence = f", {part['licence']}" if part['licence'] else ''
            lines.append(f'{label}{licence} [{number}]')
        lines.append('')
    if by_source:
        title = 'Parts listed by source'
        lines += [title, '-' * len(title)]
        for name in by_source:
            entry = PARTS['by-source'][name]
            lines.append(entry['line'])
            if entry['texts']:
                lines += ['', part_text(entry), '']
        lines.append('')
    # The same part can come up twice, such as a crate with two licence files
    lines = [l for i, l in enumerate(lines) if not l or i == 0 or l != lines[i - 1]]
    rule = '=' * 80
    lines += [rule, 'NeoDesk', rule, '', own, '']
    for key in order:
        number, text, names = texts[key]
        shown = ', '.join(names[:40]) + (f' and {len(names) - 40} more' if len(names) > 40 else '')
        lines += [rule, f'[{number}] {shown}', rule, '', text, '']
    Path(out).parent.mkdir(parents=True, exist_ok=True)
    # Windows' editor shows the lines either way
    with open(str(out), 'w', encoding='utf-8', newline='\n') as f:
        f.write('\n'.join(lines))
    print(f'{out}: {sum(len(p) for _, p in groups)} parts, {len(order)} texts')


def extra(names):
    parts = []
    for name in names:
        if name in PARTS['by-source']:
            parts.append(dict(name=name, version='', licence='', text='', by_source=name))
        for part in PARTS['with'][name]:
            parts.append(dict(name=part['name'], version='', licence=part['licence'], text=part_text(part)))
    return parts


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest='command')
    sub.required = True  # Python 3.6, in the Linux build container
    p = sub.add_parser('check')
    p.add_argument('--kind', default='all', choices=['desktop', 'headless', 'all'])
    p.add_argument('--out')
    p = sub.add_parser('file')
    p.add_argument('--crates', required=True)
    p.add_argument('--features', help='what this build is made with; an error when the crates are for another list')
    p.add_argument('--vcpkg')
    p.add_argument('--notices')
    p.add_argument('--pods')
    p.add_argument('--with', dest='extra', nargs='*', default=[], choices=sorted(PARTS['with']))
    p.add_argument('--out', required=True)
    args = parser.parse_args()
    try:
        if args.command == 'check':
            errors = []
            unknown = named_parts()
            if unknown:
                errors.append('No licence known for these parts of our packages. Look the licence up and add it to '
                              'res/licences/parts.json:\n  ' + '\n  '.join(unknown))
            std = standard_library()
            print(f'Rust standard library: {len(std)} entries')
            with concurrent.futures.ThreadPoolExecutor(4) as pool:
                jobs = []
                for kind, target, features in SHIPPED:
                    if args.kind in (kind, 'all'):
                        programs = [pool.submit(crates, target, features)]
                        if kind == 'desktop' and 'windows' in target:
                            programs += [pool.submit(crates, target, '', ROOT / m) for m in WINDOWS_PROGRAMS]
                        jobs.append((kind, target, features, programs))
                for kind, target, features, programs in jobs:
                    parts, before = [], len(errors)
                    for job in programs:
                        try:
                            parts += [p for p in job.result() if p not in parts]
                        except Unknown as err:
                            errors.append(str(err))
                    if len(errors) > before:
                        continue
                    print(f'{kind} {target} ({features}): {len(parts)} entries')
                    if args.out:
                        Path(args.out).mkdir(parents=True, exist_ok=True)
                        Path(args.out, f'{kind}-{target}.json').write_text(
                            json.dumps(dict(features=features, parts=parts, std=std)), encoding='utf-8')
            if errors:
                raise Unknown('\n\n'.join(dict.fromkeys(errors)))
        else:
            made = json.loads(read(args.crates))
            if args.features and set(args.features.split(',')) != set(made['features'].split(',')):
                raise Unknown(f"This build has the features {args.features}, and SHIPPED in scripts/licences.py "
                              f"has {made['features']}. Correct the list there.")
            write([('Rust crates and the libraries inside them', made['parts']),
                   ('Rust standard library', made['std']),
                   ('Codecs and other native libraries', vcpkg(args.vcpkg) if args.vcpkg else []),
                   ('Libraries of the macOS app', pods(args.pods) if args.pods else []),
                   ('Other files in the package', extra(args.extra)),
                   ('Flutter and its packages', flutter(args.notices) if args.notices else [])], args.out)
    except Unknown as err:
        sys.exit(str(err))


if __name__ == '__main__':
    main()
