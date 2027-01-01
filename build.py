#!/usr/bin/env python3

import os
import glob
import contextlib
import pathlib
import platform
import zipfile
import urllib.request
import shutil
import hashlib
import re
import shlex
import subprocess
import argparse
import sys
from pathlib import Path

# Captured at import, while cwd is still the repo root: before Python 3.9 the main script's __file__
# stays relative (bpo-20443), so abspath() re-resolves it against the cwd -- and the ubuntu18.04
# packaging container runs 3.6 and chdir's into flutter/ before it reaches the libdrmtap code.
REPO_ROOT = os.path.dirname(os.path.abspath(__file__))

windows = platform.platform().startswith('Windows')
osx = platform.platform().startswith(
    'Darwin') or platform.platform().startswith("macOS")
# Prefer explicit local target dir so Cursor/sandbox CARGO_TARGET_DIR does not
# leave a stale librustdesk.dll in ./target/release while cargo writes elsewhere.
_cargo_target_env = os.environ.get('CARGO_TARGET_DIR', '')
_repo_target = os.path.join(REPO_ROOT, 'target')
if (not _cargo_target_env
        or 'cursor-sandbox-cache' in _cargo_target_env.replace('\\', '/').lower()
        or os.environ.get('NEODESK_FORCE_LOCAL_CARGO_TARGET') == '1'):
    os.environ['CARGO_TARGET_DIR'] = _repo_target
_cargo_target = os.environ['CARGO_TARGET_DIR']
hbb_name = 'neodesk' + ('.exe' if windows else '')
exe_path = os.path.join(_cargo_target, 'release', hbb_name)
if windows:
    win_arch = 'arm64' if platform.machine().lower() in ('arm64', 'aarch64') else 'x64'
    flutter_build_dir = f'build/windows/{win_arch}/runner/Release/'
elif osx:
    flutter_build_dir = 'build/macos/Build/Products/Release/'
else:
    flutter_build_dir = 'build/linux/x64/release/bundle/'
flutter_build_dir_2 = f'flutter/{flutter_build_dir}'
skip_cargo = False
RELEASE_BUILD = os.environ.get('NEODESK_RELEASE_BUILD') == 'true'

# The files and directories a NeoDesk desktop install places on Linux: the
# single source of truth for `neodesk --uninstall` (neodeskapp/neodesk-client
# #1478). build_flutter_deb writes them into the package as
# /usr/share/neodesk/files.list, so an install that unpacked the archive under
# / with no package record can still be removed. src/uninstall_linux.rs carries
# the same list as a fallback for installs made before files.list shipped, and
# scripts/validate_desktop_packaging.py keeps the two equal and checks that
# every file the package stages is listed.
UNINSTALL_FILES = [
    "/usr/bin/neodesk",
    "/usr/share/applications/neodesk.desktop",
    "/usr/share/applications/neodesk-link.desktop",
    "/usr/share/icons/hicolor/256x256/apps/neodesk.png",
    "/usr/share/icons/hicolor/scalable/apps/neodesk.svg",
    "/usr/lib/systemd/system/neodesk.service",
    "/usr/lib/systemd/system/neodesk-isolation.service",
]
UNINSTALL_DIRS = [
    "/usr/share/neodesk",
    "/usr/lib/neodesk",
    "/usr/share/fonts/truetype/neodesk",
]


def write_uninstall_files_list(path):
    """Writes the install manifest `neodesk --uninstall` reads: one `f <path>`
    line per installed file or symlink, one `d <path>` line per directory the
    app owns whole."""
    lines = ["# NeoDesk install manifest for `neodesk --uninstall`. Written by build.py."]
    lines += ["f " + p for p in UNINSTALL_FILES]
    lines += ["d " + p for p in UNINSTALL_DIRS]
    with open(path, "w") as handle:
        handle.write("\n".join(lines) + "\n")


def get_deb_arch() -> str:
    custom_arch = os.environ.get("DEB_ARCH")
    if custom_arch is None:
        return "amd64"
    return custom_arch

def get_deb_extra_depends() -> str:
    custom_arch = os.environ.get("DEB_ARCH")
    if custom_arch == "armhf": # for arm32v7 libsciter-gtk.so
        return ", libatomic1"
    return ""

def system2(cmd):
    exit_code = os.system(cmd)
    if exit_code != 0:
        sys.stderr.write(f"Error occurred when executing: `{cmd}`. Exiting.\n")
        sys.exit(-1)


def release_fetch_command(cmd):
    if RELEASE_BUILD:
        return f'bash "{REPO_ROOT}/.github/scripts/retry-fetch.sh" {cmd}'
    return cmd


def get_version():
    with open("Cargo.toml", encoding="utf-8") as fh:
        for line in fh:
            if line.startswith("version"):
                return line.replace("version", "").replace("=", "").replace('"', '').strip()
    return ''


def parse_rc_features(feature):
    available_features = {}
    apply_features = {}
    if not feature:
        feature = []

    def platform_check(platforms):
        if windows:
            return 'windows' in platforms
        elif osx:
            return 'osx' in platforms
        else:
            return 'linux' in platforms

    def get_all_features():
        features = []
        for (feat, feat_info) in available_features.items():
            if platform_check(feat_info['platform']):
                features.append(feat)
        return features

    if isinstance(feature, str) and feature.upper() == 'ALL':
        return get_all_features()
    elif isinstance(feature, list):
        if windows:
            # download third party is deprecated, we use github ci instead.
            # feature.append('PrivacyMode')
            pass
        for feat in feature:
            if isinstance(feat, str) and feat.upper() == 'ALL':
                return get_all_features()
            if feat in available_features:
                if platform_check(available_features[feat]['platform']):
                    apply_features[feat] = available_features[feat]
            else:
                print(f'Unrecognized feature {feat}')
        return apply_features
    else:
        raise Exception(f'Unsupported features param {feature}')


def make_parser():
    parser = argparse.ArgumentParser(description='Build script.')
    parser.add_argument(
        '-f',
        '--feature',
        dest='feature',
        metavar='N',
        type=str,
        nargs='+',
        default='',
        help='Integrate features, windows only.'
             'Available: [Not used for now]. Special value is "ALL" and empty "". Default is empty.')
    parser.add_argument('--flutter', action='store_true',
                        help='Build flutter package', default=False)
    parser.add_argument(
        '--hwcodec',
        action='store_true',
        help='Enable feature hwcodec' + (
            '' if windows or osx else ', need libva-dev.')
    )
    parser.add_argument(
        '--vram',
        action='store_true',
        help='Enable feature vram, only available on windows now.'
    )
    parser.add_argument(
        '--portable',
        action='store_true',
        help='Build windows portable'
    )
    parser.add_argument(
        '--unix-file-copy-paste',
        action='store_true',
        help='Build with unix file copy paste feature'
    )
    parser.add_argument(
        '--no-drm',
        action='store_true',
        help='Linux only: build without the DRM/KMS capture backend (on by default for Flutter '
             'builds; it bundles libdrmtap.so, dlopen-ed in-process by the root service)'
    )
    parser.add_argument(
        '--print-features',
        action='store_true',
        help='Print the cargo feature list these flags select, and exit without building. For a '
             'caller that runs its own cargo line and then packages with --skip-cargo: it can ask '
             'for the list rather than repeat it, so the two cannot drift.'
    )
    parser.add_argument(
        '--print-libdrmtap-digest',
        action='store_true',
        help='Fetch libdrmtap at the pinned commit, print the SHA-256 of its source tree for '
             'LIBDRMTAP_SOURCE_SHA256_PINNED, and exit.'
    )
    parser.add_argument(
        '--print-package-version',
        action='store_true',
        help='Print the version a deb or an rpm of this build carries (1.5.0~rc.4), and exit.'
    )
    parser.add_argument(
        '--skip-cargo',
        action='store_true',
        help='Skip cargo build process, only flutter version + Linux supported currently'
    )
    if windows:
        parser.add_argument(
            '--skip-portable-pack',
            action='store_true',
            help='Skip packing, only flutter version + Windows supported'
        )
    parser.add_argument(
        "--package",
        type=str
    )
    if osx:
        parser.add_argument(
            '--screencapturekit',
            action='store_true',
            help='Enable feature screencapturekit'
        )
    return parser


# Generate build script for docker
#
# it assumes all build dependencies are installed in environments
# Note: do not use it in bare metal, or may break build environments
def generate_build_script_for_docker():
    with open("/tmp/build.sh", "w") as f:
        f.write('''
            #!/bin/bash
            # environment
            export CPATH="$(clang -v 2>&1 | grep "Selected GCC installation: " | cut -d' ' -f4-)/include"
            # flutter
            pushd /opt
            wget https://storage.googleapis.com/flutter_infra_release/releases/stable/linux/flutter_linux_3.0.5-stable.tar.xz
            tar -xvf flutter_linux_3.0.5-stable.tar.xz
            export PATH=`pwd`/flutter/bin:$PATH
            popd
            # flutter_rust_bridge
            dart pub global activate ffigen --version 5.0.1
            pushd /tmp && git clone https://github.com/SoLongAndThanksForAllThePizza/flutter_rust_bridge --depth=1 && popd
            pushd /tmp/flutter_rust_bridge/frb_codegen && cargo install --path . --locked && popd
            pushd flutter && flutter pub get && popd
            ~/.cargo/bin/flutter_rust_bridge_codegen --rust-input ./src/flutter_ffi.rs --dart-output ./flutter/lib/generated_bridge.dart
            # install vcpkg
            pushd /opt
            export VCPKG_ROOT=`pwd`/vcpkg
            git clone https://github.com/microsoft/vcpkg
            vcpkg/bootstrap-vcpkg.sh
            popd
            $VCPKG_ROOT/vcpkg install --x-install-root="$VCPKG_ROOT/installed"
            # build rustdesk
            ./build.py --flutter --hwcodec
        ''')
    system2("chmod +x /tmp/build.sh")
    system2("bash /tmp/build.sh")


# Downloading third party resources is deprecated.
# We can use this function in an offline build environment.
# Even in an online environment, we recommend building third-party resources yourself.
def download_extract_features(features, res_dir):
    import re

    proxy = ''

    def req(url):
        if not proxy:
            return url
        else:
            r = urllib.request.Request(url)
            r.set_proxy(proxy, 'http')
            r.set_proxy(proxy, 'https')
            return r

    for (feat, feat_info) in features.items():
        includes = feat_info['include'] if 'include' in feat_info and feat_info['include'] else []
        includes = [re.compile(p) for p in includes]
        excludes = feat_info['exclude'] if 'exclude' in feat_info and feat_info['exclude'] else []
        excludes = [re.compile(p) for p in excludes]

        print(f'{feat} download begin')
        download_filename = feat_info['zip_url'].split('/')[-1]
        checksum_md5_response = urllib.request.urlopen(
            req(feat_info['checksum_url']))
        for line in checksum_md5_response.read().decode('utf-8').splitlines():
            if line.split()[1] == download_filename:
                checksum_md5 = line.split()[0]
                filename, _headers = urllib.request.urlretrieve(feat_info['zip_url'],
                                                                download_filename)
                md5 = hashlib.md5(open(filename, 'rb').read()).hexdigest()
                if checksum_md5 != md5:
                    raise Exception(f'{feat} download failed')
                print(f'{feat} download end. extract bein')
                zip_file = zipfile.ZipFile(filename)
                zip_list = zip_file.namelist()
                for f in zip_list:
                    file_exclude = False
                    for p in excludes:
                        if p.match(f) is not None:
                            file_exclude = True
                            break
                    if file_exclude:
                        continue

                    file_include = False if includes else True
                    for p in includes:
                        if p.match(f) is not None:
                            file_include = True
                            break
                    if file_include:
                        print(f'extract file {f}')
                        zip_file.extract(f, res_dir)
                zip_file.close()
                os.remove(download_filename)
                print(f'{feat} extract end')


def external_resources(flutter, args, res_dir):
    features = parse_rc_features(args.feature)
    if not features:
        return

    print(f'Build with features {list(features.keys())}')
    if os.path.isdir(res_dir) and not os.path.islink(res_dir):
        shutil.rmtree(res_dir)
    elif os.path.exists(res_dir):
        raise Exception(f'Find file {res_dir}, not a directory')
    os.makedirs(res_dir, exist_ok=True)
    download_extract_features(features, res_dir)
    if flutter:
        os.makedirs(flutter_build_dir_2, exist_ok=True)
        for f in pathlib.Path(res_dir).iterdir():
            print(f'{f}')
            if f.is_file():
                shutil.copy2(f, flutter_build_dir_2)
            else:
                shutil.copytree(f, f'{flutter_build_dir_2}{f.stem}')


def linux_packaging_branch():
    """Which packaging path `main()` will take on THIS host.

    MUST mirror the elif chain in main() (pacman / yum / zypper / else), and exists so the drm
    backend is compiled in only where the package can carry libdrmtap: the `deb` branch
    (`build_flutter_deb`) and the pacman Flutter branch (PKGBUILD). The yum and zypper branches
    build Sciter rpms from res/rpm.spec and res/rpm-suse.spec, which do not.
    """
    if os.path.isfile('/usr/bin/pacman'):
        return 'pacman'
    if os.path.isfile('/usr/bin/yum'):
        return 'yum'
    if os.path.isfile('/usr/bin/zypper'):
        return 'zypper'
    return 'deb'


def get_features(args):
    features = ['inline'] if not args.flutter else []
    if args.hwcodec:
        features.append('hwcodec')
    if args.vram:
        features.append('vram')
    if args.flutter:
        features.append('flutter')
    if args.unix_file_copy_paste:
        features.append('unix-file-copy-paste')
    # The backend is off at runtime until the user turns on allow-drm-capture, so every Linux
    # Flutter package carries it.
    if (args.flutter and not (windows or osx) and not args.no_drm
            and linux_packaging_branch() in ('deb', 'pacman')):
        features.append('drm')
        # The display wake is its own compile gate on top of `drm`: it reaches a machine whose
        # screen went dark, which is the unattended case DRM capture is for. It is also switchable
        # at runtime; see OPTION_ENABLE_DRM_DISPLAY_WAKE.
        features.append('drm-wake')
    if osx:
        if args.screencapturekit:
            features.append('screencapturekit')
    print("features:", features)
    return features


def release_version(version):
    """NEODESK_RELEASE_VERSION, which the release workflow sets (1.5.0-rc.4),
    when it is `version` with a pre-release suffix, else `version`. The
    client reports the same version (hbb_common's release_version)."""
    release = os.environ.get('NEODESK_RELEASE_VERSION', '').strip()
    if re.fullmatch(re.escape(version) + r'-[0-9A-Za-z.]+', release):
        return release
    return version


def package_version(version):
    """The version of a deb or an rpm: a pre-release suffix goes after a ~,
    which sorts before the release in both (1.5.0~rc.4 < 1.5.0)."""
    return version.replace('-', '~', 1)


def control_file_content(version):
    return """Package: neodesk
Section: net
Priority: optional
Version: %s
Architecture: %s
Maintainer: NeoDesk <security@neode.sk>
Homepage: https://neode.sk
Depends: libgtk-3-0t64 | libgtk-3-0, libxcb-randr0, libxdo3 | libxdo4, libxfixes3, libxcb-shape0, libxcb-xfixes0, libasound2t64 | libasound2, libsystemd0, curl, libva2, libva-drm2, libva-x11-2, libgstreamer-plugins-base1.0-0, gstreamer1.0-pipewire, libxkbcommon-x11-0%s
Recommends: libayatana-appindicator3-1, libdrm2 (>= 2.4.101), libegl1, libgles2
Description: Remote desktop app for your own NeoDesk server
 NeoDesk Desktop lets you connect to other computers and lets people you allow connect to this one, through your own NeoDesk server.

""" % (package_version(release_version(version)), get_deb_arch(), get_deb_extra_depends())


def generate_control_file(version):
    control_file_path = "../res/DEBIAN/control"
    system2('/bin/rm -rf %s' % control_file_path)

    content = control_file_content(version)
    file = open(control_file_path, "w")
    file.write(content)
    file.close()


def ffi_bindgen_function_refactor():
    # workaround ffigen
    system2(
        'sed -i "s/ffi.NativeFunction<ffi.Bool Function(DartPort/ffi.NativeFunction<ffi.Uint8 Function(DartPort/g" flutter/lib/generated_bridge.dart')


# libdrmtap is fetched at build time from the rustdesk-org fork at a pinned
# commit — the same way rustdesk sources its other native build deps (vcpkg,
# flutter_rust_bridge, ...), rather than carrying a git submodule. It is the ONLY
# pin for the drm backend: rustdesk dlopens this .so at runtime and does not depend on
# the libdrmtap-sys crate (whose build.rs would statically link the C tree, a helper and
# libdrm/seccomp/cap). DRMTAP_REPO, DRMTAP_SHA and DRMTAP_PREBUILT_DIR override it for local testing
# or another fork, and each requires DRMTAP_ALLOW_UNPINNED=1 alongside it (see below).
# The commit is fetched directly by sha, so no branch or tag name takes part in the build: see
# build_libdrmtap_so(). This is the SINGLE source of truth for the pin, deliberately not duplicated in
# any workflow, so a bump is one edit here (plus the informational version comment in
# libs/scrap/Cargo.toml). This commit is libdrmtap v0.6.5.
LIBDRMTAP_REPO_PINNED = 'https://github.com/rustdesk-org/libdrmtap'
LIBDRMTAP_SHA_PINNED = '7cb07f45fb3a59037e9f4833e723d6cbfcd85496'
# SHA-256 over the source tree at LIBDRMTAP_SHA_PINNED (libdrmtap_source_digest). The commit id is a
# SHA-1 and names the tree; this second, independent hash means a changed tree cannot pass for the
# pinned one even where SHA-1 does not hold. A bump moves both lines together:
#   python3 build.py --print-libdrmtap-digest
LIBDRMTAP_SOURCE_SHA256_PINNED = '074f5212e258e40275d0b3f7e39ac700a6e1390c0058a03cc1fbacaa397e8801'
LIBDRMTAP_REPO = os.environ.get('DRMTAP_REPO', LIBDRMTAP_REPO_PINNED)
LIBDRMTAP_SHA = os.environ.get('DRMTAP_SHA', LIBDRMTAP_SHA_PINNED)
# Every way of getting a different .so than the pin needs the same explicit opt-in. Otherwise the
# claim this feature rests on -- that the privileged capture library is the reviewed object at
# LIBDRMTAP_SHA_PINNED -- would hold only as long as nobody happened to have one of these set, and a
# build that silently used something else would be indistinguishable from one that did not.
# DRMTAP_PREBUILT_DIR is in the list because it is the widest of the three: it skips both the fetch
# and the sha verification and hands over an object built from nothing this script can see.
DRMTAP_UNPINNED_OK = os.environ.get('DRMTAP_ALLOW_UNPINNED') == '1'


def _prebuilt_dir_is_the_pinned_checkout(prebuilt_dir):
    # A .so built from this repo's own third_party/libdrmtap at the pinned sha is the pinned object,
    # not an override, so it must not need the opt-in. This is how CI hands the library from a step
    # that has meson to a packaging container that does not.
    src = os.path.join(REPO_ROOT, 'third_party', 'libdrmtap')
    try:
        inside = os.path.commonpath([os.path.abspath(prebuilt_dir), src]) == src
    except ValueError:
        return False
    if not inside or not os.path.isdir(os.path.join(src, '.git')):
        return False
    try:
        head = subprocess.check_output(['git', '-C', src, 'rev-parse', 'HEAD']).decode().strip()
    except (subprocess.SubprocessError, OSError):
        return False
    return head == LIBDRMTAP_SHA


def _validate_libdrmtap_pin():
    # Called from build_libdrmtap_so(), NOT at import: a build without drm (--no-drm) must stay
    # byte-identical to upstream in behaviour too, and leftover DRMTAP_* variables in the
    # environment (or a malformed sha) must not be able to fail a build that never touches
    # libdrmtap.
    # `or None` so an empty value reads as unset here exactly as it does in build_libdrmtap_so(),
    # which tests it for truthiness.
    prebuilt = os.environ.get('DRMTAP_PREBUILT_DIR') or None
    if prebuilt and _prebuilt_dir_is_the_pinned_checkout(prebuilt):
        prebuilt = None
    overridden = [
        name
        for name, value, pinned in (
            ('DRMTAP_REPO', LIBDRMTAP_REPO, LIBDRMTAP_REPO_PINNED),
            ('DRMTAP_SHA', LIBDRMTAP_SHA, LIBDRMTAP_SHA_PINNED),
            ('DRMTAP_PREBUILT_DIR', prebuilt, None),
        )
        if value != pinned
    ]
    if overridden and not DRMTAP_UNPINNED_OK:
        raise Exception(
            f'{", ".join(overridden)} would build libdrmtap from something other than the pinned '
            f'{LIBDRMTAP_REPO_PINNED} at {LIBDRMTAP_SHA_PINNED}. That is supported for local work and '
            'cross-builds, but it has to be deliberate: set DRMTAP_ALLOW_UNPINNED=1 as well.')
    if overridden:
        print(f'WARNING: libdrmtap is NOT the pinned build ({", ".join(overridden)} set)')
    # Both are interpolated into shell commands below, and both are env-overridable, so validate
    # their SHAPE before they get there. This is not only about a hostile environment: a truncated
    # or abbreviated sha would otherwise reach `git fetch` and fail with something far less obvious
    # than saying so here, and an abbreviated one would defeat the point of pinning.
    if not re.fullmatch(r'[0-9a-f]{40}', LIBDRMTAP_SHA):
        raise Exception(
            f'DRMTAP_SHA must be a full 40-character commit sha, got {LIBDRMTAP_SHA!r}')
    if not re.fullmatch(r'(https://|git@)[A-Za-z0-9._~:/@-]+', LIBDRMTAP_REPO):
        raise Exception(f'DRMTAP_REPO does not look like a git remote url: {LIBDRMTAP_REPO!r}')


def libdrmtap_source_digest(src):
    """SHA-256 over the committed tree at HEAD of the git checkout `src`: one line per file with its
    mode, path and the SHA-256 of its bytes, in path order. Read from git's objects, not from the
    working tree, so a build directory or an edited file in the checkout does not change it."""
    listing = subprocess.check_output(['git', '-C', src, 'ls-tree', '-r', '-z', '--full-tree', 'HEAD'])
    entries = []
    for record in listing.split(b'\0'):
        if not record:
            continue
        meta, path = record.split(b'\t', 1)
        mode, kind, obj = meta.split(b' ')
        if kind != b'blob':
            # A submodule (`commit`) would be a tree this digest cannot see into.
            raise Exception(f'libdrmtap at {src} has a {kind.decode()} entry {path.decode()!r}')
        content = subprocess.check_output(['git', '-C', src, 'cat-file', 'blob', obj.decode()])
        entries.append((path, mode, hashlib.sha256(content).hexdigest().encode()))
    h = hashlib.sha256()
    for path, mode, digest in sorted(entries):
        h.update(mode + b' ' + path + b' ' + digest + b'\n')
    return h.hexdigest()


def fetch_libdrmtap_source_digest():
    # Into a scratch directory, so a bump can be measured without touching third_party/.
    import tempfile
    with tempfile.TemporaryDirectory() as src:
        for cmd in (['init', '-q'], ['remote', 'add', 'origin', LIBDRMTAP_REPO_PINNED],
                    ['-c', 'http.followRedirects=false', 'fetch', '-q', '--depth', '1', 'origin',
                     LIBDRMTAP_SHA_PINNED],
                    ['checkout', '-q', 'FETCH_HEAD']):
            subprocess.check_call(['git', '-C', src] + cmd)
        return libdrmtap_source_digest(src)


def _verify_libdrmtap_source(src):
    # Only the pinned commit has a known digest; a deliberate override (DRMTAP_ALLOW_UNPINNED=1 with
    # another DRMTAP_SHA) is warned about in _validate_libdrmtap_pin and not checked here.
    if LIBDRMTAP_SHA != LIBDRMTAP_SHA_PINNED:
        return
    got = libdrmtap_source_digest(src)
    if got != LIBDRMTAP_SOURCE_SHA256_PINNED:
        shutil.rmtree(src, ignore_errors=True)
        raise Exception(
            f'libdrmtap at {src} has source SHA-256 {got}, expected {LIBDRMTAP_SOURCE_SHA256_PINNED} '
            f'for commit {LIBDRMTAP_SHA_PINNED}. The fetched tree is not the reviewed one; the '
            'checkout was removed. If the pin was bumped on purpose, update both lines in build.py.')
    print(f'[drm] libdrmtap source {LIBDRMTAP_SHA_PINNED} matches SHA-256 {got}')


def libdrmtap_license_path():
    # MIT: the licence text ships with every package that carries the library.
    return os.path.join(REPO_ROOT, 'third_party', 'libdrmtap', 'LICENSE')


def _single_real_so(paths, where):
    # Return the one real libdrmtap.so.0.* object among `paths`, failing if there are zero or several.
    # glob order is arbitrary, so silently taking [0] could ship a stale or wrong-arch object left
    # over from an earlier build; a mismatch should fail the build loudly instead.
    real = sorted(p for p in paths if os.path.isfile(p) and not os.path.islink(p))
    if len(real) != 1:
        raise Exception(
            f'expected exactly one real libdrmtap.so.0.* in {where}, found {len(real)}: {real}')
    return real[0]


def build_libdrmtap_so():
    # Build libdrmtap.so from the rustdesk-org fork, fetched at the pinned LIBDRMTAP_SHA. The
    # pivot dlopen-s this .so in-process in the root service (which already holds
    # CAP_SYS_ADMIN) — no setcap helper, no privileged child. Only the shared
    # library target is built (the source also carries a helper binary we do not
    # ship). Returns the path to the built versioned .so (e.g. libdrmtap.so.0.4.x).
    _validate_libdrmtap_pin()
    # Allow a caller (e.g. CI) to build the .so ahead of time and hand it in via
    # DRMTAP_PREBUILT_DIR (must contain the real libdrmtap.so.0.* object).
    prebuilt_dir = os.environ.get('DRMTAP_PREBUILT_DIR')
    if prebuilt_dir:
        # DRMTAP_PREBUILT_DIR explicitly names the artifact source, so honor it strictly: fail
        # (rather than silently falling back to a source build) if it holds no single real .so.
        prebuilt = glob.glob(os.path.join(prebuilt_dir, 'libdrmtap.so.0.*'))
        so = _single_real_so(prebuilt, f'DRMTAP_PREBUILT_DIR={prebuilt_dir}')
        # The pinned checkout this was built from (how CI hands the library over) is checked like a
        # fresh fetch; an unpinned prebuilt directory was already refused or warned about above.
        if _prebuilt_dir_is_the_pinned_checkout(prebuilt_dir):
            _verify_libdrmtap_source(os.path.join(REPO_ROOT, 'third_party', 'libdrmtap'))
        # Check the stub case HERE too, not only on the source path below. This is the widest
        # override of the three -- no fetch, no sha verification, an object built by something this
        # script cannot see -- so it is the likeliest to hand over a CPU-only build, and skipping the
        # assertion on exactly this path would leave the check guarding only the case that was
        # already trustworthy. The helper check rides along for the same reason, and it matters
        # more here than anywhere: this is the branch the packaging workflow takes.
        _assert_so_has_egl(so)
        _assert_so_has_no_helper(so)
        return so
    # Fetch the pinned source if it is not already present. third_party/libdrmtap is not a submodule
    # anymore; it is git-ignored. The commit is fetched BY SHA rather than by cloning a branch:
    # `clone --depth 1 --branch main` only ever fetches the tip, so the moment upstream pushes to
    # `main` the pinned commit is not in the shallow clone at all and the build fails on an unreachable
    # object. Fetching the sha needs no branch name, so it keeps working across every upstream push and
    # is immune to a ref being moved or repointed.
    src = os.path.join(REPO_ROOT, 'third_party', 'libdrmtap')
    if not os.path.exists(os.path.join(src, 'meson.build')):
        if os.path.isdir(src):
            shutil.rmtree(src)
        os.makedirs(src, exist_ok=True)
        system2(f'git -C "{src}" init -q')
        system2(f'git -C "{src}" remote add origin {LIBDRMTAP_REPO}')
        # No HTTP redirects: a renamed or moved repository fails the fetch instead of quietly
        # serving the pin from wherever the redirect points.
        system2(release_fetch_command(
            f'git -C "{src}" -c http.followRedirects=false fetch --depth 1 origin {LIBDRMTAP_SHA}'))
        system2(f'git -C "{src}" checkout -q FETCH_HEAD')
    # Verify the pin whenever the source is a GIT checkout. A fetch by sha cannot resolve to anything
    # else, so this now guards the OTHER case: a reused checkout left by an earlier build at a
    # different pin, which is what a bump leaves behind. Reject and remove it so the next run re-fetches
    # cleanly. A NON-git tree placed here on purpose (a developer building unreleased local libdrmtap
    # source) has nothing to verify and is used as-is.
    if os.path.isdir(os.path.join(src, '.git')):
        got_sha = subprocess.check_output(
            ['git', '-C', src, 'rev-parse', 'HEAD']).decode().strip()
        if got_sha != LIBDRMTAP_SHA:
            shutil.rmtree(src, ignore_errors=True)
            raise Exception(
                f'libdrmtap at {src} is {got_sha}, expected {LIBDRMTAP_SHA} '
                f'(stale checkout from a different pin; removed, re-run to re-fetch)')
        _verify_libdrmtap_source(src)
    build_dir = os.path.join(src, 'build-pkg')
    # Configure a fresh dir, or RE-configure one an earlier build left behind. Without the second
    # branch a build-pkg created before this option was added keeps its old configuration, meson
    # skips setup, and the compile produces a helper-enabled .so. The assertion below then fails
    # the build rather than shipping it, so this is a developer-build correctness fix and not a
    # security one -- but it turns a confusing failure into no failure at all.
    if not os.path.exists(os.path.join(build_dir, 'build.ninja')):
        # -Dhelper=disabled: rustdesk never uses the privileged helper. The capture context is
        # opened only in the root service (every drmtap_open lives in src/ipc/drm.rs), which
        # already has CAP_SYS_ADMIN, and the unprivileged side opens a render node instead. Without
        # this the library still carries the fallback: a fork/exec that walks six hardcoded paths,
        # two of them under /usr/local, and execs the first that passes access(X_OK) with no check
        # of its owner or mode -- inside the ROOT process. The option compiles that path out
        # entirely. Requested by the maintainer on rustdesk#16242.
        system2(f'meson setup "{build_dir}" "{src}" --buildtype=release -Dhelper=disabled')
    else:
        system2(f'meson configure "{build_dir}" -Dhelper=disabled')
    # Build only the shared library, not the bundled helper binary or the static archive. Since
    # libdrmtap 0.4.11 the project is `both_libraries` (a version-scripted .so + a static .a), so the
    # bare `drmtap` target is ambiguous ("drmtap:shared_library" vs "drmtap:static_library"); ask for
    # the shared one explicitly (rustdesk dlopens the .so and never needs the archive).
    system2(f'meson compile -C "{build_dir}" drmtap:shared_library')
    sos = glob.glob(os.path.join(build_dir, 'libdrmtap.so.0.*'))
    # keep the real object (libdrmtap.so.0.4.x), not the .so/.so.0 symlinks or meson's .p dir, and
    # require exactly one so a stale object from an earlier build is never silently picked.
    so = _single_real_so(sos, f'the libdrmtap meson build dir {build_dir}')
    _assert_so_has_egl(so)
    _assert_so_has_no_helper(so)
    return so


def _assert_so_has_no_helper(so_path):
    # Asserted on the ARTIFACT for the same reason the EGL check is: a build flag cannot notice a
    # stale object left by an earlier build, or one substituted by hand, and `-Dhelper=disabled` is
    # silently accepted by meson versions that predate the option. What the option removes is the
    # whole fork/exec path, so the produced .so imports no socketpair and carries none of the
    # helper search paths; both go to zero, measured on libdrmtap 0.5.6 (4 -> 0 and 3 -> 0).
    #
    # This matters because the object is loaded by the ROOT service. With the path compiled in, a
    # caller that ever lost CAP_SYS_ADMIN would exec whatever sits at the first of six hardcoded
    # locations that passes access(X_OK), without checking its owner or its mode.
    with open(so_path, 'rb') as f:
        blob = f.read()
    found = [m.decode() for m in (b'socketpair', b'/usr/libexec/drmtap-helper') if m in blob]
    if found:
        raise Exception(
            f'{so_path} still carries the privileged-helper fallback ({", ".join(found)}). '
            f'It must be built with -Dhelper=disabled: rustdesk captures as root and never uses '
            f'the helper, so this is a fork/exec path in the privileged process that nothing '
            f'reaches. Delete third_party/libdrmtap/build-pkg and rebuild.')


def _assert_so_has_egl(so_path):
    # libdrmtap treats egl/glesv2 as OPTIONAL dependencies: without their headers and pkg-config
    # files, meson silently builds a CPU-only stub. That stub still exports every symbol the loader
    # checks for, so nothing downstream notices -- and the split architecture depends entirely on the
    # unprivileged side EGL-detiling the scanout it receives. The result is a build where DRM capture
    # quietly degrades to PipeWire on every tiled-scanout host, which is most of them.
    #
    # Assert on the ARTIFACT rather than passing an option that demands it: `-Degl=enabled` exists
    # only in libdrmtap past 0.4.15, and checking what was actually produced also catches a stale or
    # hand-substituted object, which a build flag cannot.
    #
    # EGL is reached by lazy dlopen, on purpose, so that the privileged service never links the GPU
    # stack. That means there is no DT_NEEDED to look for and an ELF-level check reports "no EGL" on a
    # perfectly good library; the dlopen name and an extension symbol are what a CPU-only stub really
    # lacks.
    try:
        with open(so_path, 'rb') as f:
            blob = f.read()
    except OSError as err:
        raise Exception(f'cannot read the built libdrmtap at {so_path}: {err}') from err
    missing = [m for m in (b'libEGL.so.1', b'eglCreateImageKHR') if m not in blob]
    if missing:
        raise Exception(
            f'{so_path} looks like a CPU-only libdrmtap stub (missing '
            f'{", ".join(m.decode() for m in missing)}): the EGL detile path the split capture '
            'depends on is not in it, and DRM capture would silently fall back to PipeWire. '
            'Install the EGL development packages and rebuild (Debian/Ubuntu: libegl-dev '
            'libgles2-mesa-dev; Arch: mesa libglvnd).')


def assert_so_satisfies_the_runtime_abi_gate(so_path):
    """The .so we are about to ship must be one the RUNTIME will actually accept.

    `abi_accepted` in libs/scrap/src/common/drmtap_dl.rs is the only place the pinned library's
    version is ever validated, and it runs at dlopen time on the USER's machine. Nothing in the
    build or in CI compared the two, so the pin and the gate could drift apart and every existing
    assertion would still pass: the EGL check does not look at the version, the CI symbol contract
    does not call drmtap_version(), and the deb-contents regex matches any `libdrmtap.so.0.X.Y`.
    A green pipeline could therefore produce a deb in which DRM capture can never start, and the
    only symptom on the host is one log line before it falls back to the portal.

    So parse the gate out of the Rust and apply it here, to the object being staged. This is the
    same rule, not a copy of the numbers: if someone bumps the constants, this reads the new ones.
    """
    m = re.search(r'libdrmtap\.so\.(\d+)\.(\d+)\.(\d+)', os.path.basename(so_path))
    if not m:
        # Not a versioned soname (a local dev build, say). The gate cannot be evaluated, and
        # inventing a verdict would be worse than saying so.
        print(f'[drm] cannot read a version out of {so_path}; skipping the ABI-gate cross-check')
        return
    so_ver = tuple(int(g) for g in m.groups())
    # REPO_ROOT, not abspath(__file__): both callers have chdir'd into flutter/ by now.
    gate_path = os.path.join(REPO_ROOT, 'libs', 'scrap', 'src', 'common', 'drmtap_dl.rs')
    with open(gate_path) as f:
        gate_src = f.read()

    def _const(name):
        mm = re.search(rf'const {name}: c_int = (\d+);', gate_src)
        return int(mm.group(1)) if mm else None

    major, minor = _const('DRMTAP_ABI_MAJOR'), _const('DRMTAP_ABI_MINOR')
    mm = re.search(r'const DRMTAP_MIN_MINOR_PATCH: \(c_int, c_int\) = \((\d+), (\d+)\);', gate_src)
    floor = (int(mm.group(1)), int(mm.group(2))) if mm else None
    if major is None or minor is None or floor is None:
        raise Exception(
            'could not parse the libdrmtap ABI gate out of drmtap_dl.rs (DRMTAP_ABI_MAJOR / '
            'DRMTAP_ABI_MINOR / DRMTAP_MIN_MINOR_PATCH). The gate moved and this check did not; '
            'fix the check rather than removing it, or the pin and the gate can drift silently.')
    accepted = so_ver[0] == major and so_ver[1] <= minor and (so_ver[1], so_ver[2]) >= floor
    if not accepted:
        raise Exception(
            f'the libdrmtap being packaged is {so_ver[0]}.{so_ver[1]}.{so_ver[2]}, which the '
            f'runtime loader would REFUSE: drmtap_dl.rs accepts major {major}, from '
            f'{floor[0]}.{floor[1]} up to minor {minor}. Shipping it produces a deb whose DRM capture can never '
            'start. Move the build pin and the gate together, or fix whichever one is wrong.')
    print(f'[drm] libdrmtap {so_ver[0]}.{so_ver[1]}.{so_ver[2]} satisfies the runtime ABI gate '
          f'(major {major}, {floor[0]}.{floor[1]} up to minor {minor})')


def stage_libdrmtap_into_deb(so_path):
    # Put the built libdrmtap object plus its soname symlink into the staged deb. Only the soname
    # symlink is needed: libdrmtap is resolved by ABSOLUTE path (/usr/lib/neodesk/libdrmtap.so.0) at
    # the in-process dlopen site (drmtap_dl.rs), so the deb does NOT drop /usr/lib/neodesk into the
    # system-wide /etc/ld.so.conf.d search path, which would let this private library shadow a system
    # library for every binary on the host (Debian Policy 10.2 forbids that). No ld.so.conf.d drop-in
    # and no ldconfig trigger are shipped, so the stock postinst is used unchanged.
    assert_so_satisfies_the_runtime_abi_gate(so_path)
    so_basename = os.path.basename(so_path)
    system2('mkdir -p tmpdeb/usr/lib/neodesk')
    # Quoted: so_path comes from the repo root or from DRMTAP_PREBUILT_DIR, either of which can
    # contain a space, and an unquoted interpolation would split the argument and fail obscurely.
    system2(f'cp "{so_path}" tmpdeb/usr/lib/neodesk/')
    system2(f'ln -sf "{so_basename}" tmpdeb/usr/lib/neodesk/libdrmtap.so.0')
    stage_libdrmtap_license('tmpdeb/usr/lib/neodesk')


def stage_libdrmtap_license(dest_dir):
    lic = libdrmtap_license_path()
    if not os.path.isfile(lic):
        raise Exception(f'no libdrmtap licence at {lic}; the MIT licence must ship with the library')
    shutil.copyfile(lic, os.path.join(dest_dir, 'LICENSE.libdrmtap'))


# CI verified the lockfile before calling build.py, so the build must use that resolution.
FLUTTER_PUB_FLAG = ' --no-pub' if os.environ.get('NEODESK_FLUTTER_LOCKED') == '1' else ''


def add_licence_file(app_dir, features):
    """THIRD-PARTY-LICENSES.txt in the app's folder: the licence of NeoDesk
    and of everything in the package. The About page opens it. The build
    workflows look the crates up (licences.yml) and name the folder; a local
    build without them goes without the file."""
    crates = os.environ.get('NEODESK_LICENCE_CRATES')
    if not crates:
        print('No NEODESK_LICENCE_CRATES: the app comes without its licence texts '
              '(python3 scripts/licences.py check --out DIR makes them)')
        return
    arm = platform.machine().lower() in ('arm64', 'aarch64')
    arch = 'aarch64' if arm else 'x86_64'
    vcpkg_arch = 'arm64' if arm else 'x64'
    if windows:
        target, triplet, extra = f'{arch}-pc-windows-msvc', f'{vcpkg_arch}-windows-static', 'windows msi'
        assets = 'data/flutter_assets'
    elif osx:
        target, triplet, extra = f'{arch}-apple-darwin', f'{vcpkg_arch}-osx', ''
        assets = '../Frameworks/App.framework/Resources/flutter_assets'
    else:
        target, triplet, extra = f'{arch}-unknown-linux-gnu', f'{vcpkg_arch}-linux', ''
        extra = 'libdrmtap' if 'drm' in features.split(',') else ''
        assets = 'data/flutter_assets'
    command = [sys.executable, os.path.join(REPO_ROOT, 'scripts', 'licences.py'), 'file',
               '--crates', os.path.join(crates, f'desktop-{target}.json'), '--features', features,
               '--vcpkg', os.path.join(os.environ['VCPKG_ROOT'], 'installed', triplet),
               '--notices', os.path.join(app_dir, assets, 'NOTICES.Z'),
               '--with', 'app'] + extra.split()
    if osx:
        command += ['--pods', os.path.join(REPO_ROOT, 'flutter', 'macos', 'Pods')]
    subprocess.run(command + ['--out', os.path.join(app_dir, 'THIRD-PARTY-LICENSES.txt')], check=True)


def build_flutter_deb(version, features):
    if not skip_cargo:
        system2(f'cargo build --locked --features {features} --lib --release')
        ffi_bindgen_function_refactor()
    os.chdir('flutter')
    system2(f'flutter build linux --release{FLUTTER_PUB_FLAG}')
    check_build_kind(os.path.join(flutter_build_dir, 'lib', 'librustdesk.so'))
    # Before the licence file, which reads its licence
    libdrmtap_so = build_libdrmtap_so() if 'drm' in features.split(',') else None
    add_licence_file(flutter_build_dir, features)
    system2('mkdir -p tmpdeb/usr/bin/')
    system2('mkdir -p tmpdeb/usr/share/neodesk')
    system2('mkdir -p tmpdeb/usr/share/neodesk/files/systemd/')
    system2('mkdir -p tmpdeb/usr/share/icons/hicolor/256x256/apps/')
    system2('mkdir -p tmpdeb/usr/share/icons/hicolor/scalable/apps/')
    system2('mkdir -p tmpdeb/usr/share/applications/')
    system2('mkdir -p tmpdeb/usr/share/polkit-1/actions')
    system2('mkdir -p tmpdeb/usr/share/fonts/truetype/neodesk/')
    system2('rm tmpdeb/usr/bin/neodesk || true')
    system2(
        f'cp -r {flutter_build_dir}/* tmpdeb/usr/share/neodesk/')
    system2(
        'cp ../res/neodesk.service tmpdeb/usr/share/neodesk/files/systemd/')
    system2(
        'cp ../res/neodesk-isolation.service tmpdeb/usr/share/neodesk/files/systemd/')
    system2(
        'cp ../res/128x128@2x.png tmpdeb/usr/share/icons/hicolor/256x256/apps/neodesk.png')
    system2(
        'cp ../res/scalable.svg tmpdeb/usr/share/icons/hicolor/scalable/apps/neodesk.svg')
    system2(
        'cp ../res/neodesk.desktop tmpdeb/usr/share/applications/neodesk.desktop')
    system2(
        'cp ../res/neodesk-link.desktop tmpdeb/usr/share/applications/neodesk-link.desktop')
    # The marker font tells the console's support page that NeoDesk is installed.
    system2(
        'cp ../res/marker-font/NeoDeskMarker.ttf tmpdeb/usr/share/fonts/truetype/neodesk/')
    system2(
        "echo \"#!/bin/sh\" >> tmpdeb/usr/share/neodesk/files/polkit && chmod a+x tmpdeb/usr/share/neodesk/files/polkit")
    # The manifest `neodesk --uninstall` reads. It ships inside the package's
    # own tree, so the Companion archive (dpkg-deb -x of this deb) carries it.
    write_uninstall_files_list('tmpdeb/usr/share/neodesk/files.list')
    # Bundle libdrmtap.so only when this build actually enabled the `drm` feature (not with
    # --no-drm). The root service dlopens it in-process by absolute path.
    # `features` is the comma-joined string, so split it: a bare substring test would also match any
    # future feature merely containing "drm" (drm-lease, vaapi-drm).
    if libdrmtap_so:
        # Same artifact assertion as the --package path. Under --skip-cargo nothing here rebuilt the
        # binary, so `features` says what was ASKED for while the staged bundle can be anything.
        assert_staged_binary_is_drm()
        stage_libdrmtap_into_deb(libdrmtap_so)

    system2('mkdir -p tmpdeb/DEBIAN')
    generate_control_file(version)
    system2('cp -a ../res/DEBIAN/* tmpdeb/DEBIAN/')
    md5_file_folder("tmpdeb/")
    system2('dpkg-deb -b tmpdeb neodesk.deb;')

    system2('/bin/rm -rf tmpdeb/')
    system2('/bin/rm -rf ../res/DEBIAN/control')
    os.rename('neodesk.deb', '../neodesk-%s.deb' % version)
    os.chdir("..")


DRMTAP_DLOPEN_MARKER = b'/usr/lib/neodesk/libdrmtap.so.0'
# Present only when `drm-wake` is compiled in: the runtime option constant is itself
# #[cfg(feature = "drm-wake")] (src/ipc/drm.rs). The dlopen marker above cannot stand in for it -
# `--features drm` alone produces a binary that carries the dlopen path and NO wake code, and that
# is exactly the deb this assertion is here to refuse.
DRMTAP_WAKE_MARKER = b'enable-drm-display-wake'


def _carries_drmtap_marker(path, marker=DRMTAP_DLOPEN_MARKER):
    # Chunked, with an overlap of len(marker)-1 so the marker cannot be missed at a chunk boundary:
    # librustdesk.so is ~45 MB and there is no reason to hold it all in memory, and the `with`
    # closes deterministically instead of relying on refcounting.
    with open(path, 'rb') as f:
        tail = b''
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                return False
            if marker in tail + chunk:
                return True
            tail = chunk[-(len(marker) - 1):]


def assert_staged_binary_is_drm():
    """The staged BINARY must really be a drm build before libdrmtap is packaged with it. Under
    `--skip-cargo` (how CI packages) nothing here rebuilt the binary, so `features` says what was
    asked for while the staged bundle can be anything. The marker is the absolute dlopen path from
    drmtap_dl.rs, present only when the feature is compiled in -- assert what was produced, not
    what was asked for.
    """
    binaries = [p for p in glob.glob('tmpdeb/usr/share/neodesk/lib/librustdesk.so')
                + glob.glob('tmpdeb/usr/share/neodesk/neodesk') if os.path.isfile(p)]
    if not any(_carries_drmtap_marker(p) for p in binaries):
        raise Exception(
            f'the build enabled drm but the staged bundle does not look like a drm build (no '
            f'{DRMTAP_DLOPEN_MARKER.decode()} dlopen path in {binaries or "any staged binary"}); '
            'the cargo line that produced it is missing the feature: --features ...,drm,drm-wake '
            '(or pass --no-drm)')
    # And the WAKE half: get_features enables `drm-wake` with `drm`, and the dlopen marker above
    # does not tell them apart -- `--features drm` alone carries it and has no wake code at all.
    if not any(_carries_drmtap_marker(p, DRMTAP_WAKE_MARKER) for p in binaries):
        raise Exception(
            f'the build enabled drm but the staged binary has no {DRMTAP_WAKE_MARKER.decode()} '
            f'marker in {binaries or "any staged binary"}, so it was built without `drm-wake`; '
            'the cargo line that produced it is missing the feature: --features ...,drm,drm-wake')


def build_deb_from_folder(version, binary_folder):
    os.chdir('flutter')
    system2('mkdir -p tmpdeb/usr/bin/')
    system2('mkdir -p tmpdeb/usr/share/neodesk')
    system2('mkdir -p tmpdeb/usr/share/neodesk/files/systemd/')
    system2('mkdir -p tmpdeb/usr/share/icons/hicolor/256x256/apps/')
    system2('mkdir -p tmpdeb/usr/share/icons/hicolor/scalable/apps/')
    system2('mkdir -p tmpdeb/usr/share/applications/')
    system2('mkdir -p tmpdeb/usr/share/polkit-1/actions')
    system2('mkdir -p tmpdeb/usr/share/fonts/truetype/neodesk/')
    system2('rm tmpdeb/usr/bin/neodesk || true')
    system2(
        f'cp -r ../{binary_folder}/* tmpdeb/usr/share/neodesk/')
    system2(
        'cp ../res/neodesk.service tmpdeb/usr/share/neodesk/files/systemd/')
    system2(
        'cp ../res/neodesk-isolation.service tmpdeb/usr/share/neodesk/files/systemd/')
    system2(
        'cp ../res/128x128@2x.png tmpdeb/usr/share/icons/hicolor/256x256/apps/neodesk.png')
    system2(
        'cp ../res/scalable.svg tmpdeb/usr/share/icons/hicolor/scalable/apps/neodesk.svg')
    system2(
        'cp ../res/neodesk.desktop tmpdeb/usr/share/applications/neodesk.desktop')
    system2(
        'cp ../res/neodesk-link.desktop tmpdeb/usr/share/applications/neodesk-link.desktop')
    # The marker font tells the console's support page that NeoDesk is installed.
    system2(
        'cp ../res/marker-font/NeoDeskMarker.ttf tmpdeb/usr/share/fonts/truetype/neodesk/')
    system2(
        "echo \"#!/bin/sh\" >> tmpdeb/usr/share/neodesk/files/polkit && chmod a+x tmpdeb/usr/share/neodesk/files/polkit")
    # The manifest `neodesk --uninstall` reads. It ships inside the package's
    # own tree, so the Companion archive (dpkg-deb -x of this deb) carries it.
    write_uninstall_files_list('tmpdeb/usr/share/neodesk/files.list')
    # Where the capture library comes from for a `--package <folder>` drm build. Two shapes are
    # supported, because two exist in practice: a bundle that already carries libdrmtap.so.0.*
    # (someone staged it, e.g. a CI artifact), and a plain bundle, which is what every build path
    # here actually produces -- the flutter deb builds the library straight into the staged deb, so
    # nothing ever puts it inside the bundle folder.
    bundled_glob = glob.glob('tmpdeb/usr/share/neodesk/libdrmtap.so.0.*')
    bundle_carries_so = any(os.path.isfile(p) and not os.path.islink(p) for p in bundled_glob)
    # `--package` compiles nothing, so only the staged binary knows whether it is a drm build; a
    # Sciter or --no-drm bundle must not get libdrmtap.
    want_drm = any(_carries_drmtap_marker(p)
                   for p in glob.glob('tmpdeb/usr/share/neodesk/lib/librustdesk.so')
                   + glob.glob('tmpdeb/usr/share/neodesk/neodesk') if os.path.isfile(p))
    if bundle_carries_so and not want_drm:
        raise Exception(
            'the staged bundle carries libdrmtap.so.0.* but the binary is not a drm build')
    if want_drm:
        # The dlopen marker decided want_drm; this also asserts the drm-wake half.
        assert_staged_binary_is_drm()
        if bundle_carries_so:
            so = _single_real_so(bundled_glob, 'the staged drm bundle')
            # The THIRD artifact source, and the last one that was missing the check: --package
            # takes the .so straight out of a bundle somebody else produced, so it has the same
            # exposure as DRMTAP_PREBUILT_DIR (see the comment on that branch). A CPU-only stub
            # would ship, the loader would accept it, and capture would degrade to PipeWire
            # without a word. A bundle produced before the helper was disabled is caught here too,
            # which is the point: it must not be repackaged into a deb.
            _assert_so_has_egl(so)
            _assert_so_has_no_helper(so)
            stage_libdrmtap_into_deb(so)
            system2(f'rm -f "{so}"')
            system2('rm -f tmpdeb/usr/share/neodesk/libdrmtap.so tmpdeb/usr/share/neodesk/libdrmtap.so.0')
        else:
            # Build it here, exactly as the flutter deb path does (build_libdrmtap_so asserts the
            # EGL backend itself). The library is independent of the staged binary.
            stage_libdrmtap_into_deb(build_libdrmtap_so())

    system2('mkdir -p tmpdeb/DEBIAN')
    generate_control_file(version)
    system2('cp -a ../res/DEBIAN/* tmpdeb/DEBIAN/')
    md5_file_folder("tmpdeb/")
    system2('dpkg-deb -b tmpdeb neodesk.deb;')

    system2('/bin/rm -rf tmpdeb/')
    system2('/bin/rm -rf ../res/DEBIAN/control')
    os.rename('neodesk.deb', '../neodesk-%s.deb' % version)
    os.chdir("..")


# Resolved at import, before the build changes into flutter/.
XCODE_APP_INFO = Path(__file__).resolve().parent / "flutter/macos/Runner/Configs/AppInfo.xcconfig"


def macos_app_name():
    """The macOS bundle's name: PRODUCT_NAME of the Xcode project.

    "NeoDesk Desktop", or "NeoDesk Companion" in a Companion build, whose
    workflow renames the project before it builds.
    """
    xcconfig = XCODE_APP_INFO
    for line in xcconfig.read_text(encoding="utf-8").splitlines():
        key, _, value = line.partition("=")
        if key.strip() == "PRODUCT_NAME":
            return value.strip()
    raise Exception(f"PRODUCT_NAME not found in {xcconfig}")


def companion_build():
    """A NeoDesk Companion build: the generic one or one with an embedded config."""
    return bool(os.environ.get('NEODESK_GENERIC_SUPPORT') or os.environ.get('NEODESK_SUPPORT_CONFIG_B64'))


def check_build_kind(lib):
    """Fail a Companion build whose compiled library came out as Desktop because
    its build variables never reached cargo (e.g. the Linux container not seeing
    the job's environment). `lib` is the built library, which carries the marker
    common.rs compiles in from the `companion_build` cfg (build.rs). Each system
    passes the library it has in hand once the build has made it."""
    if not os.path.isfile(lib):
        raise SystemExit(f'build-kind check: {lib} is not there to check')
    want = b'NEODESK_BUILD_KIND=companion' if companion_build() else b'NEODESK_BUILD_KIND=desktop'
    wrong = b'NEODESK_BUILD_KIND=desktop' if companion_build() else b'NEODESK_BUILD_KIND=companion'
    kind = 'Companion' if companion_build() else 'Desktop'
    with open(lib, 'rb') as f:
        data = f.read()
    if wrong in data or want not in data:
        raise SystemExit(
            f'build-kind check failed: a {kind} build, but {lib} does not carry '
            f'{want.decode()}: the build variables did not reach cargo'
            f'{"" if wrong in data else ", or the linker dropped the marker"}.')
    print(f'build-kind check ok: a {kind} build, {want.decode()} in {lib}')


def name_macos_bundle(name):
    """Names the Xcode product (the bundle, its executable and the menu bar
    name) `name`. The project builds "NeoDesk Desktop"; a Companion build,
    in CI or the console's local builder, makes "NeoDesk Companion.app"."""
    current = macos_app_name()
    if current == name:
        return
    root = XCODE_APP_INFO.parents[2]
    for relative in ('Runner/Configs/AppInfo.xcconfig', 'Runner.xcodeproj/project.pbxproj',
                     'Runner.xcodeproj/xcshareddata/xcschemes/Runner.xcscheme'):
        path = root / relative
        path.write_text(path.read_text(encoding='utf-8').replace(current, name), encoding='utf-8')
    print(f'macOS bundle: {name}.app')


def build_flutter_dmg(version, features):
    if companion_build():
        name_macos_bundle('NeoDesk Companion')
    if not skip_cargo:
        # The library and the service are all the bundle takes; the other programs
        # would each be linked with LTO for nothing.
        # set minimum osx build target, now is 10.14, which is the same as the flutter xcode project
        system2(
            f'MACOSX_DEPLOYMENT_TARGET=10.14 cargo build --locked --features {features} --lib --bin service --release')
    # copy dylib
    system2(
        "cp target/release/liblibrustdesk.dylib target/release/librustdesk.dylib")
    check_build_kind(os.path.join('target', 'release', 'librustdesk.dylib'))
    os.chdir('flutter')
    # cargo builds a single-arch dylib for the host; restrict Xcode to the same arch
    # so the universal-by-default ARCHS_STANDARD doesn't try to link a missing slice.
    # FLUTTER_XCODE_* env vars are forwarded to xcodebuild as build settings.
    mac_arch = 'arm64' if platform.machine().lower() in ('arm64', 'aarch64') else 'x86_64'
    # NDVersion in the Info.plist: the Companion's own version, or the release
    # with its suffix, which the bundle's version can't have. The background
    # service compares it (src/platform/macos/run_copy.rs).
    nd_version = os.environ.get('NEODESK_COMPANION_VERSION', '').strip() or release_version(version)
    xcode_env = (f'FLUTTER_XCODE_ARCHS={mac_arch} FLUTTER_XCODE_ONLY_ACTIVE_ARCH=YES '
                 f'FLUTTER_XCODE_ND_VERSION={shlex.quote(nd_version)}')
    flutter_build = f'flutter build macos --release{FLUTTER_PUB_FLAG}'
    if RELEASE_BUILD:
        # Flutter installs CocoaPods dependencies in config-only mode, before Xcode compiles.
        system2(f'{xcode_env} {release_fetch_command(flutter_build + " --config-only")}')
    system2(f'{xcode_env} {flutter_build}')
    app = macos_app_name()
    bundle = f'./build/macos/Build/Products/Release/{app}.app'
    system2(f'cp -rf ../target/release/service "{bundle}/Contents/MacOS/"')
    # The background service's program for the Secure Enclave. CryptoKit is in
    # macOS since 10.15; an older one can't start it, and nothing else needs it.
    swift_target = 'arm64-apple-macosx11.0' if mac_arch == 'arm64' else 'x86_64-apple-macosx10.15'
    system2(f'xcrun --sdk macosx swiftc -O -swift-version 5 -target {swift_target} '
            f'-o "{bundle}/Contents/MacOS/enclave-key" ../src/attestation/macos/enclave_key.swift')
    add_licence_file(f'{bundle}/Contents/Resources', features)
    reseal_macos_bundle(bundle)
    os.chdir("..")


def reseal_macos_bundle(bundle):
    """Xcode seals the bundle before the service goes into Contents/MacOS, so
    the seal no longer covers every file and macOS calls a downloaded copy
    damaged. An ad-hoc signed bundle is signed again over the service; the
    entitlements, identifier and hardened runtime stay as Xcode set them. A
    bundle Xcode signed with a certificate is left to whoever signs it."""
    details = subprocess.run(['codesign', '-dv', bundle], capture_output=True, text=True)
    if 'Signature=adhoc' not in details.stderr:
        print(f'{bundle} is not ad-hoc signed, leaving its signature alone')
        return
    for program in ('service', 'enclave-key'):
        system2(f'codesign --force --sign - "{bundle}/Contents/MacOS/{program}"')
    system2(f'codesign --force --sign - --preserve-metadata=identifier,entitlements,requirements,flags,runtime "{bundle}"')
    system2(f'codesign --verify --deep --strict --verbose=2 "{bundle}"')


def build_flutter_arch_manjaro(version, features):
    if not skip_cargo:
        system2(f'cargo build --locked --features {features} --lib --release')
    ffi_bindgen_function_refactor()
    os.chdir('flutter')
    system2(f'flutter build linux --release{FLUTTER_PUB_FLAG}')
    system2(f'strip {flutter_build_dir}/lib/librustdesk.so')
    check_build_kind(os.path.join(flutter_build_dir, 'lib', 'librustdesk.so'))
    # PKGBUILD installs the library from third_party/libdrmtap/build-pkg.
    if 'drm' in features.split(','):
        build_libdrmtap_so()
    add_licence_file(flutter_build_dir, features)
    os.chdir('../res')
    system2('HBB=`pwd`/.. FLUTTER=1 makepkg -f')


def build_flutter_windows(version, features, skip_portable_pack):
    if not skip_cargo:
        system2(f'cargo build --locked --features {features} --lib --release')
        dll = os.path.join(_cargo_target, 'release', 'librustdesk.dll')
        if not os.path.exists(dll):
            print("cargo build failed, please check rust source code.")
            exit(-1)
    os.chdir('flutter')
    system2(f'flutter build windows --release{FLUTTER_PUB_FLAG}')
    os.chdir('..')
    # Always refresh the core DLL into the Flutter runner output (CMake install can
    # leave a stale copy if the previous run locked librustdesk.dll).
    shutil.copy2(os.path.join(_cargo_target, 'release', 'librustdesk.dll'),
                 os.path.join(flutter_build_dir_2, 'librustdesk.dll'))
    check_build_kind(os.path.join(flutter_build_dir_2, 'librustdesk.dll'))
    # cargo's own copy in release/: newer cargo keeps release/deps for its
    # build files only
    shutil.copy2(os.path.join(_cargo_target, 'release', 'dylib_virtual_display.dll'),
                 flutter_build_dir_2)
    add_licence_file(flutter_build_dir_2, features)
    if skip_portable_pack:
        return
    os.chdir('libs/portable')
    system2('pip3 install -r requirements.txt')
    system2(
        f'python3 ./generate.py -f ../../{flutter_build_dir_2} -o . -e ../../{flutter_build_dir_2}/neodesk.exe')
    os.chdir('../..')
    if os.path.exists('./neodesk_portable.exe'):
        os.replace('./target/release/rustdesk-portable-packer.exe',
                   './neodesk_portable.exe')
    else:
        os.rename('./target/release/rustdesk-portable-packer.exe',
                  './neodesk_portable.exe')
    print(
        f'output location: {os.path.abspath(os.curdir)}/neodesk_portable.exe')
    os.rename('./neodesk_portable.exe', f'./neodesk-{version}-install.exe')
    print(
        f'output location: {os.path.abspath(os.curdir)}/neodesk-{version}-install.exe')


def main():
    global skip_cargo
    parser = make_parser()
    args = parser.parse_args()

    # Before anything with a side effect: this is a query, and a caller uses it to build the very
    # binary it will then package. `get_features` stays the single definition of what a flag
    # combination means; a caller that hardcodes the list instead is one edit away from compiling
    # something other than what it ships.
    if args.print_features:
        # stdout carries the list and nothing else, so a caller can use it directly in a command
        # substitution. `get_features` prints a human-readable line of its own; send that to stderr
        # for this call rather than silencing it, which would change what every other path prints.
        with contextlib.redirect_stdout(sys.stderr):
            feats = ','.join(get_features(args))
        print(feats)
        return
    if args.print_package_version:
        print(package_version(release_version(get_version())))
        return
    if args.print_libdrmtap_digest:
        print(fetch_libdrmtap_source_digest())
        return

    if os.path.exists(exe_path):
        os.unlink(exe_path)
    if os.path.isfile('/usr/bin/pacman'):
        system2('git checkout src/ui/common.tis')
    version = get_version()
    features = ','.join(get_features(args))
    flutter = args.flutter
    if not flutter:
        system2('python3 res/inline-sciter.py')
    print(args.skip_cargo)
    if args.skip_cargo:
        skip_cargo = True
    portable = args.portable
    package = args.package
    if package:
        build_deb_from_folder(version, package)
        return
    res_dir = 'resources'
    external_resources(flutter, args, res_dir)
    if windows:
        # build virtual display dynamic library
        os.chdir('libs/virtual_display/dylib')
        system2('cargo build --locked --release')
        os.chdir('../../..')

        if flutter:
            build_flutter_windows(version, features, args.skip_portable_pack)
            return
        system2('cargo build --locked --release --features ' + features)
        # system2('upx.exe target/release/rustdesk.exe')
        system2('mv target/release/rustdesk.exe target/release/neodesk.exe')
        pa = os.environ.get('P')
        if pa:
            # https://certera.com/kb/tutorial-guide-for-safenet-authentication-client-for-code-signing/
            system2(
                f'signtool sign /a /v /p {pa} /debug /f .\\cert.pfx /t http://timestamp.digicert.com  '
                'target\\release\\neodesk.exe')
        else:
            print('Not signed')
        os.makedirs(res_dir, exist_ok=True)
        system2(
            f'cp -rf target/release/neodesk.exe {res_dir}')
        os.chdir('libs/portable')
        system2('pip3 install -r requirements.txt')
        system2(
            f'python3 ./generate.py -f ../../{res_dir} -o . -e ../../{res_dir}/neodesk-{version}-install.exe')
        system2(f'mv ../../{res_dir}/neodesk-{version}-install.exe ../..')
    elif os.path.isfile('/usr/bin/pacman'):
        # pacman -S -needed base-devel
        system2("sed -i 's/pkgver=.*/pkgver=%s/g' res/PKGBUILD" % version)
        if flutter:
            build_flutter_arch_manjaro(version, features)
        else:
            system2('cargo build --locked --release --features ' + features)
            system2('git checkout src/ui/common.tis')
            system2('strip target/release/rustdesk')
            system2('ln -s res/pacman_install && ln -s res/PKGBUILD')
            system2('HBB=`pwd` makepkg -f')
        system2('mv neodesk-%s-0-x86_64.pkg.tar.zst neodesk-%s-manjaro-arch.pkg.tar.zst' % (
            version, version))
        # pacman -U ./rustdesk.pkg.tar.zst
    elif os.path.isfile('/usr/bin/yum'):
        system2('cargo build --locked --release --features ' + features)
        system2('strip target/release/rustdesk')
        system2(
            "sed -i 's/Version:    .*/Version:    %s/g' res/rpm.spec" % version)
        system2('HBB=`pwd` rpmbuild -ba res/rpm.spec')
        system2(
            'mv $HOME/rpmbuild/RPMS/x86_64/neodesk-%s-0.x86_64.rpm ./neodesk-%s-fedora28-centos8.rpm' % (
                version, version))
        # yum localinstall rustdesk.rpm
    elif os.path.isfile('/usr/bin/zypper'):
        system2('cargo build --locked --release --features ' + features)
        system2('strip target/release/rustdesk')
        system2(
            "sed -i 's/Version:    .*/Version:    %s/g' res/rpm-suse.spec" % version)
        system2('HBB=`pwd` rpmbuild -ba res/rpm-suse.spec')
        system2(
            'mv $HOME/rpmbuild/RPMS/x86_64/neodesk-%s-0.x86_64.rpm ./neodesk-%s-suse.rpm' % (
                version, version))
        # yum localinstall rustdesk.rpm
    else:
        if flutter:
            if osx:
                build_flutter_dmg(version, features)
                pass
            else:
                # system2(
                #     'mv target/release/bundle/deb/rustdesk*.deb ./flutter/rustdesk.deb')
                build_flutter_deb(version, features)
        else:
            system2('cargo --locked bundle --release --features ' + features)
            if osx:
                system2(
                    'strip "target/release/bundle/osx/NeoDesk Desktop.app/Contents/MacOS/NeoDesk Desktop"')
                system2(
                    'cp libsciter.dylib "target/release/bundle/osx/NeoDesk Desktop.app/Contents/MacOS/"')
                # https://github.com/sindresorhus/create-dmg
                system2('/bin/rm -rf *.dmg')
                pa = os.environ.get('P')
                if pa:
                    system2('''
    # buggy: rcodesign sign ... path/*, have to sign one by one
    # install rcodesign via cargo install apple-codesign
    #rcodesign sign --p12-file ~/.p12/rustdesk-developer-id.p12 --p12-password-file ~/.p12/.cert-pass --code-signature-flags runtime ./target/release/bundle/osx/RustDesk.app/Contents/MacOS/rustdesk
    #rcodesign sign --p12-file ~/.p12/rustdesk-developer-id.p12 --p12-password-file ~/.p12/.cert-pass --code-signature-flags runtime ./target/release/bundle/osx/RustDesk.app/Contents/MacOS/libsciter.dylib
    #rcodesign sign --p12-file ~/.p12/rustdesk-developer-id.p12 --p12-password-file ~/.p12/.cert-pass --code-signature-flags runtime ./target/release/bundle/osx/RustDesk.app
    # goto "Keychain Access" -> "My Certificates" for below id which starts with "Developer ID Application:"
    codesign -s "Developer ID Application: {0}" --force --options runtime  "./target/release/bundle/osx/NeoDesk Desktop.app/Contents/MacOS/"*
    codesign -s "Developer ID Application: {0}" --force --options runtime  "./target/release/bundle/osx/NeoDesk Desktop.app"
    '''.format(pa))
                system2(
                    'create-dmg "NeoDesk Desktop %s.dmg" "target/release/bundle/osx/NeoDesk Desktop.app"' % version)
                os.rename('NeoDesk Desktop %s.dmg' %
                          version, 'neodesk-%s.dmg' % version)
                if pa:
                    system2('''
    # https://pyoxidizer.readthedocs.io/en/apple-codesign-0.14.0/apple_codesign.html
    # https://pyoxidizer.readthedocs.io/en/stable/tugger_code_signing.html
    # https://developer.apple.com/developer-id/
    # goto xcode and login with apple id, manager certificates (Developer ID Application and/or Developer ID Installer) online there (only download and double click (install) cer file can not export p12 because no private key)
    #rcodesign sign --p12-file ~/.p12/rustdesk-developer-id.p12 --p12-password-file ~/.p12/.cert-pass --code-signature-flags runtime ./rustdesk-{1}.dmg
    codesign -s "Developer ID Application: {0}" --force --options runtime ./rustdesk-{1}.dmg
    # https://appstoreconnect.apple.com/access/api
    # https://gregoryszorc.com/docs/apple-codesign/stable/apple_codesign_getting_started.html#apple-codesign-app-store-connect-api-key
    # p8 file is generated when you generate api key (can download only once)
    rcodesign notary-submit --api-key-path ../.p12/api-key.json  --staple rustdesk-{1}.dmg
    # verify:  spctl -a -t exec -v /Applications/RustDesk.app
    '''.format(pa, version))
                else:
                    print('Not signed')
            else:
                # build deb package
                system2(
                    'mv target/release/bundle/deb/rustdesk*.deb ./rustdesk.deb')
                system2('dpkg-deb -R rustdesk.deb tmpdeb')
                system2('mkdir -p tmpdeb/usr/share/neodesk/files/systemd/')
                system2('mkdir -p tmpdeb/usr/share/icons/hicolor/256x256/apps/')
                system2('mkdir -p tmpdeb/usr/share/icons/hicolor/scalable/apps/')
                system2(
                    'cp res/neodesk.service tmpdeb/usr/share/neodesk/files/systemd/')
                system2(
                    'cp res/128x128@2x.png tmpdeb/usr/share/icons/hicolor/256x256/apps/neodesk.png')
                system2(
                    'cp res/scalable.svg tmpdeb/usr/share/icons/hicolor/scalable/apps/neodesk.svg')
                system2(
                    'cp res/neodesk.desktop tmpdeb/usr/share/applications/neodesk.desktop')
                system2(
                    'cp res/neodesk-link.desktop tmpdeb/usr/share/applications/neodesk-link.desktop')
                os.system('cp -a DEBIAN/* tmpdeb/DEBIAN/')
                system2('strip tmpdeb/usr/bin/rustdesk')
                system2('mkdir -p tmpdeb/usr/share/neodesk')
                system2('mv tmpdeb/usr/bin/rustdesk tmpdeb/usr/share/neodesk/neodesk')
                system2('cp libsciter-gtk.so tmpdeb/usr/share/neodesk/')
                md5_file_folder("tmpdeb/")
                system2('dpkg-deb -b tmpdeb neodesk.deb; /bin/rm -rf tmpdeb/')
                os.rename('neodesk.deb', 'neodesk-%s.deb' % version)


def md5_file(fn):
    md5 = hashlib.md5(open('tmpdeb/' + fn, 'rb').read()).hexdigest()
    system2('echo "%s  /%s" >> tmpdeb/DEBIAN/md5sums' % (md5, fn))

def md5_file_folder(base_dir):
    base_path = Path(base_dir)
    for file in base_path.rglob('*'):
        # dpkg -V cannot check a link, and reports a listed one as changed on every install.
        if file.is_file() and not file.is_symlink() and 'DEBIAN' not in file.parts:
            relative_path = file.relative_to(base_path)
            md5_file(str(relative_path))


if __name__ == "__main__":
    main()
