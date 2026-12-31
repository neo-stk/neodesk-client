#!/usr/bin/env python3
"""Checks NeoDesk's own language keys (nd-*) against the code and the language files.

The language files are src/lang/<name>.rs: en.rs has the English texts,
template.rs every key with an empty text, the others the translations. The
check reads the files in the mod list of src/lang.rs plus template.rs, and
the Dart and Rust code in flutter/lib, src (without src/lang) and libs.

It fails with one line per problem, grouped by rule, when:
  1. the code uses an nd- key that en.rs lacks;
  2. a language file lacks an nd- key that en.rs has, has one that en.rs
     lacks, or has one twice;
  3. an nd- text has other placeholders ({}, {0}, %s, $1, ...) than its
     English text;
  4. en.rs has an nd- key that the code doesn't use;
  5. a language file doesn't parse line by line as ("key", "value"), with
     the Rust escapes \\" \\\\ \\n \\t \\r \\' \\u{...}, or an nd- text is
     empty outside template.rs.

"Uses" means:
  - a string literal in Dart or Rust code that is a whole nd- key
    ('nd-home-title', "nd-desc:Mute"), outside comments. Strings that look
    like keys but name something else (widget keys, option names, IPC
    keys) are listed in NOT_TEXT;
  - a key the code builds at run time, from the RUNTIME_KEYS table below.
    Each entry names where the key is built and where the rest of the key
    comes from; the check reads that from the code. An entry that can't be
    read from the code is a prefix: it marks every key under it as used and
    needs at least one of them in en.rs.
A literal in Rust test code (a mod tests block, or a tests.rs file) counts
for rule 1 but not for rule 4: a key only a test names is unused.

Every language file has to be complete. If COMPLETE names files, the other
files may lack nd- keys; every other rule applies to them.

Run from anywhere:
  python3 scripts/check_lang_keys.py                  the check, exit 1 on problems
  python3 scripts/check_lang_keys.py --only en,de     check only these language files
  python3 scripts/check_lang_keys.py --all            every language file must be complete
  python3 scripts/check_lang_keys.py --list-unused    nd- keys of en.rs the code doesn't use
  python3 scripts/check_lang_keys.py --list-missing   per language file, the nd- keys it lacks
  python3 scripts/check_lang_keys.py --list-runtime   the keys RUNTIME_KEYS builds
"""

from __future__ import annotations

import argparse
import bisect
import os
import re
import sys
from collections import Counter
from dataclasses import dataclass, field

# Language files (names without .rs) that must have every nd- key of en.rs.
# None means every file of the mod list in src/lang.rs, plus template.rs.
# A tuple limits it to the named files, for a language that is added before
# its texts are there.
COMPLETE: tuple[str, ...] | None = None

# Where the code that uses the keys lives, relative to the repository root.
CODE_DIRS = ("flutter/lib", "src", "libs")
LANG_DIR = "src/lang"
GENERATED = re.compile(r"(generated_bridge.*|.*\.g|.*\.freezed|generated_plugin_registrant)\.dart$")

# A whole nd- key: kebab case, or a setting description "nd-desc:<label>".
KEY = re.compile(r"nd-[a-z0-9]+(?:-[a-z0-9]+)*|nd-desc:.+")

# Strings in the code that look like nd- keys but are not texts. Widget
# keys, ValueKey('nd-...'), are not texts either and are recognised by
# their place (NOT_TEXT_CONTEXT).
NOT_TEXT = {
    # Keys of mainGetCommon / mainSetCommon between Flutter and Rust
    # (src/flutter_ffi.rs).
    "nd-chat-front": "Flutter tells Rust the chat window is in front",
    "nd-chat-notify": "chat notification switch",
    "nd-mac-unmanaged": "whether the Mac Companion waits for an administrator",
    "nd-install-waits": "whether the server waits for an administrator after the install",
    "nd-installed-standing": "install page asks for the installed client",
    "nd-companion-install": "onboarding installs the Companion",
    "nd-device-managed": "whether an organization manages the computer",
    "nd-receiver-install": "onboarding installs the Companion (old name)",
    "nd-screenshot": "the Companion takes a screenshot",
    "nd-server-allow": "the Server page asks an administrator to allow the server",
    "nd-server-allow-command": "the command the Server page shows for that",
    "nd-server-offer": "whether the Server page offers that",
    "nd-offered-invite-end": "the Companion ends the invite a setup file offers",
    "nd-support-dismiss": "onboarding closes the support window",
    "nd-tickets-about": "the Companion asks for the ticket server",
    "nd-update-build": "update check: build can install",
    "nd-update-channel": "update channel option",
    "nd-update-check": "update check request",
    "nd-update-installed": "install page marks an update as installed",
    # Event channel of the chat bridge (nd_chat_bridge.dart, src/nd_chat.rs).
    "nd-chat": "chat event channel",
    # Option names in the config.
    "nd-server-managed": "kOptionServerManaged / sync.rs",
    "nd-server-managed-own": "sync.rs OPTION_SERVER_MANAGED_OWN",
    "nd-set-server-key": "server_rights.rs SET_KEY, an administrator sets the server with this key",
    "nd-set-server-by": "server_rights.rs SET_BY, who sets the server with that key, and how",
    "nd-allowed-server": "server_rights.rs OPTION, the server an administrator allowed full rights",
    "nd-new-service": "server_rights.rs NEW_SERVICE, an install set up the service and it has never started",
    "nd-invited-install": "server_rights.rs INVITED_TAKEN, the install by an invite whose word was taken back",
    "nd-server-over-http": "server_rights.rs OVER_HTTP, the key of the server last joined over plain HTTP",
    "nd-org-approval": "kOptionNdOrgApproval / onboard/companion.rs ORG_APPROVAL_OPTION",
    "nd-min-kx-version": "kx_minimum.rs OPTION, the server's minimum key exchange version",
    "nd-sealed-server": "kx_minimum.rs SERVER_OPTION, the server whose sealed answer the device keeps",
    "nd-root-answered": "root_channel.rs ANSWERED_OPTION, the server that has answered the root channel",
    "nd-root-hybrid": "root_channel.rs HYBRID_OPTION, when its server last showed a key of format 2",
    "nd-root-server": "root_channel.rs SERVER_OPTION, the server the root service last worked for",
    "nd-unattended-access": "kOptionNdUnattendedAccess / onboard/unattended_off.rs OPTION, the server's decision about unattended access",
    "nd-console-password": "kOptionNdConsolePassword / nd_device_password.rs OPTION, how it stands with the password the server's console set",
    "nd-wazuh-notice": "kOptionNdWazuhNotice / src/fleet/wazuh/mod.rs NOTICE_OPTION, what became of a former server's Wazuh agent",
    "nd-fleet-resources": "src/fleet/resources.rs STATE_OPTION",
    "nd-fleet-runs": "src/fleet/mod.rs LEDGER_OPTION",
    "nd-update-notice-closed": "desktop_home_page.dart local option",
    "nd-org-managed": "onboard/mod.rs OPTION_ORG_MANAGED",
    "nd-org-session-rules": "onboard/companion.rs SESSION_RULES_OPTION",
    "nd-org-shell": "headless.rs OPTION_ORG_SHELL, the shell rules of the organization's policy",
    "nd-install-preset": "onboard/companion.rs PRESET_TAKEN",
    "nd-trusted-secret": "client.rs peer-config option, the caller's trusted-device secret for this device (#1298)",
    "nd-idle-server": "idle_time.rs SERVER_OPTION, the server the person's yes to idle time is for",
    "nd-audit-file": "hbbs_http/sync.rs OPTION_AUDIT_FILE, the device audit file switch",
    "nd-audit-file-names": "hbbs_http/sync.rs OPTION_AUDIT_FILE_NAMES, file names in that file",
    "nd-companion-just-installed": "onboard/mod.rs OPTION_JUST_INSTALLED, local option",
    "nd-scam-warning-session": "onboard/scam_guard.rs SESSION_SEEN, local option",
    "nd-scam-warning-password": "onboard/scam_guard.rs PASSWORD_SEEN, local option",
    "nd-restart-notify-mail": "kOptionNdRestartNotifyMail / restart_notice.rs OPTION_MAIL, local option",
    # Global event of the restart notice (src/restart_notice.rs EVENT,
    # kEventNdRestartNotice).
    "nd-restart-notice": "global event name",
    # IPC message names (src/ipc.rs IPC_TICKETS_UNREAD, companion_move.rs).
    "nd-tickets-unread": "IPC name",
    "nd-move-invite": "IPC name",
    "nd-move-end": "IPC name",
    "nd-enrollment-outcome": "IPC name",
    "nd-service-log-dir": "IPC name",
    # Version tag of the enrollment proof (src/hbbs_http/enrollment.rs).
    "nd-enrollment-v1": "enrollment proof version",
    # Signing labels of the device attestation (src/attestation/mod.rs).
    "nd-attest-bind-v1": "attestation binding label",
    "nd-attest-chal-v1": "attestation challenge label",
    # The isolation note the server process writes for the windows
    # (src/response/mod.rs NOTE_OPTION, isolation_notice.dart).
    "nd-isolation-note": "response/mod.rs NOTE_OPTION, option",
    "nd-locks-left": "ipc.rs OPTION_LOCKS_LEFT, option",
    "nd-install-proxy": "ipc.rs OPTION_PROXY_NOTE, option",
    # ICMPv6 type names of nftables in the isolation's rules
    # (src/response/rules.rs).
    "nd-router-solicit": "nftables ICMPv6 type",
    "nd-router-advert": "nftables ICMPv6 type",
    "nd-neighbor-solicit": "nftables ICMPv6 type",
    "nd-neighbor-advert": "nftables ICMPv6 type",
    "nd-redirect": "nftables ICMPv6 type",
    # An option of a test in hbb_common.
    "nd-trusted-window-test": "config.rs, a setting that a window stores",
    # Widget keys inside a conditional, where NOT_TEXT_CONTEXT doesn't see them.
    "nd-chat-helper": "ValueKey in nd_chat_page.dart",
}

# A string right after one of these is a widget key, not a text.
NOT_TEXT_CONTEXT = re.compile(r"\b(?:Value)?Key\(\s*(?:const\s+)?$")

# Strings that start with nd- and are built at run time (Dart '$x', Rust
# "{}") or end in a separator (a prefix for starts_with), but are not
# texts: the keys of main_get_common between Flutter and Rust for the chat
# and the tickets (src/flutter_ffi.rs, src/nd_chat.rs, src/nd_tickets.rs).
NOT_TEXT_HEADS = {
    "nd-chat-",
    "nd-tickets-",
    "nd-chat-upload:",
    "nd-chat-download:",
    "nd-tickets-request:",
    "nd-offered-invite:",
    "nd-tickets-download:",
    # restartNoticeText (dialog.dart) takes only keys of the restart notice;
    # Rust names them (restart_notice.rs, restart_watch.rs).
    "nd-restart-",
}


@dataclass
class Source:
    """Calls of [call] in [file] whose argument [arg] is the variable part of a key.

    arg is a regular expression matched right after "call(" that ends in the
    string literal (group "s"). Every call of [call] in the file must match,
    so a call with a variable instead of a literal fails the check.
    """

    file: str
    call: str
    arg: str


@dataclass
class RuntimeKey:
    """An nd- key the code builds at run time.

    template is the key with {} for the variable part. site is a regular
    expression that finds the place in [file] where the key is built; the
    check fails when it is gone, so the table follows the code. sources say
    where the variable part comes from; without sources the entry is a
    prefix (the template's part before {}) that marks every key under it as
    used. required: every built key must be in en.rs (False where the code
    shows nothing when the key has no text, as translateOrNull does).
    """

    name: str
    file: str
    site: str
    template: str
    sources: list[Source] = field(default_factory=list)
    required: bool = False


_LIT = r"""(?P<q>['"])(?P<s>(?:(?!(?P=q))[^\\$\n])*)(?P=q)"""

RUNTIME_KEYS = [
    # The description under a setting's switch: SettingsRow(description:
    # translateOrNull('nd-desc:$label')) in _OptionCheckBox and in the
    # switchRow helper of the network section. label is the setting's own
    # key, the second argument of _OptionCheckBox(context, 'label', ...) or
    # the first of switchRow('label', ...). A setting without a description
    # shows none. The settings search writes its descriptions out in full in
    # flutter/lib/desktop/pages/settings/settings_index.dart, so those are
    # plain literals.
    RuntimeKey(
        name="setting descriptions",
        file="flutter/lib/desktop/pages/desktop_setting_page.dart",
        site=r"translateOrNull\('nd-desc:\$label'\)",
        template="nd-desc:{}",
        sources=[
            Source("flutter/lib/desktop/pages/desktop_setting_page.dart", "_OptionCheckBox", r"\s*context\s*,\s*" + _LIT),
            Source("flutter/lib/desktop/pages/desktop_setting_page.dart", "switchRow", r"\s*" + _LIT),
        ],
    ),
    # The lead line under a settings section's title: _Card(title: 'key')
    # shows translateOrNull('$title-lead'). title is the section's key, the
    # title: argument of _Card. A section without a lead shows none.
    RuntimeKey(
        name="section leads",
        file="flutter/lib/desktop/pages/desktop_setting_page.dart",
        site=r"translateOrNull\('\$title-lead'\)",
        template="{}-lead",
        sources=[
            Source("flutter/lib/desktop/pages/desktop_setting_page.dart", "_Card", r"\s*title\s*:\s*" + _LIT),
        ],
    ),
]

# Placeholders a text can carry; each kind is counted on its own.
PLACEHOLDER = re.compile(r"\{\}|\{\d+\}|\{[A-Za-z_]\w*\}|%(?:\d+\$)?[sd]|\$\d+")


# ---------------------------------------------------------------------------
# Language files


@dataclass
class Entry:
    line: int
    key: str
    value: str


@dataclass
class LangFile:
    name: str
    entries: list[Entry]
    errors: list[tuple[int, str]]

    def nd(self) -> list[Entry]:
        return [e for e in self.entries if e.key.startswith("nd-")]


_ESCAPES = {'"': '"', "\\": "\\", "n": "\n", "t": "\t", "r": "\r", "'": "'"}


def parse_rust_string(s: str, i: int) -> tuple[str, int]:
    """Reads the Rust string literal at s[i] ('"'); returns its value and the index after it.

    Raises ValueError with a reason when the literal is not closed or has
    an escape other than \\" \\\\ \\n \\t \\r \\' \\u{...}.
    """
    if i >= len(s) or s[i] != '"':
        raise ValueError("expected a string")
    i += 1
    out = []
    while True:
        if i >= len(s):
            raise ValueError("string not closed")
        c = s[i]
        if c == '"':
            return "".join(out), i + 1
        if c != "\\":
            out.append(c)
            i += 1
            continue
        nxt = s[i + 1] if i + 1 < len(s) else ""
        if nxt in _ESCAPES:
            out.append(_ESCAPES[nxt])
            i += 2
            continue
        if nxt == "u":
            m = re.compile(r"u\{([0-9a-fA-F]{1,6})\}").match(s, i + 1)
            if not m:
                raise ValueError("bad \\u escape, write \\u{XXXX}")
            cp = int(m.group(1), 16)
            if cp > 0x10FFFF or 0xD800 <= cp <= 0xDFFF:
                raise ValueError(f"\\u{{{m.group(1)}}} is not a character")
            out.append(chr(cp))
            i = m.end()
            continue
        raise ValueError(f"escape \\{nxt} is not allowed" if nxt else "string not closed")


def parse_entry(line: str) -> tuple[str, str]:
    """Parses one line ("key", "value"), with an optional // comment after it."""
    i = len(line) - len(line.lstrip())
    if not line.startswith("(", i):
        raise ValueError('expected ("key", "value"),')
    i = _skip_ws(line, i + 1)
    key, i = parse_rust_string(line, i)
    i = _skip_ws(line, i)
    if not line.startswith(",", i):
        raise ValueError("expected , after the key")
    i = _skip_ws(line, i + 1)
    value, i = parse_rust_string(line, i)
    i = _skip_ws(line, i)
    if not line.startswith("),", i):
        raise ValueError("expected ), after the value")
    rest = line[i + 2 :].strip()
    if rest and not rest.startswith("//"):
        raise ValueError(f"unexpected text after the entry: {rest[:30]}")
    return key, value


def _skip_ws(s: str, i: int) -> int:
    while i < len(s) and s[i] in " \t":
        i += 1
    return i


def parse_lang_file(path: str, name: str) -> LangFile:
    with open(path, encoding="utf-8") as f:
        text = f.read()
    if text.startswith("\ufeff"):
        text = text[1:]
    lines = text.split("\n")
    entries: list[Entry] = []
    errors: list[tuple[int, str]] = []
    start = next((i for i, l in enumerate(lines) if l.strip() == "["), None)
    end = None
    if start is not None:
        end = next((i for i in range(start + 1, len(lines)) if lines[i].strip().startswith("].")), None)
    if start is None or end is None:
        return LangFile(name, [], [(1, "no [ ... ].iter() list of entries")])
    for no, line in enumerate(lines, 1):
        s = line.strip()
        if not s or s.startswith("//"):
            continue
        inside = start < no - 1 < end
        if not inside:
            if s.startswith('("'):
                errors.append((no, "entry outside the [ ... ] list"))
            continue
        try:
            key, value = parse_entry(line)
        except ValueError as e:
            errors.append((no, str(e)))
            continue
        entries.append(Entry(no, key, value))
    return LangFile(name, entries, errors)


def lang_names(root: str) -> list[str]:
    """The files of the mod list in src/lang.rs, then template."""
    with open(os.path.join(root, "src", "lang.rs"), encoding="utf-8") as f:
        mods = re.findall(r"^mod (\w+);", f.read(), re.M)
    return mods + ["template"]


# ---------------------------------------------------------------------------
# Code


@dataclass
class Literal:
    pos: int
    value: str  # with \x00 where Dart interpolates a value
    interpolated: bool


_IDENT = re.compile(r"[A-Za-z0-9_$]")
_DART_TOKEN = re.compile(r"""//|/\*|'''|\"\"\"|'|"|\{|\}""")
_DART_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")


def _skip_block_comment(src: str, i: int) -> int:
    depth = 0
    tok = re.compile(r"/\*|\*/")
    while True:
        m = tok.search(src, i)
        if not m:
            return len(src)
        depth += 1 if m.group() == "/*" else -1
        i = m.end()
        if depth == 0:
            return i


def scan_dart(src: str) -> tuple[list[Literal], list[tuple[int, int]]]:
    """String literals of Dart source and the spans of its comments."""
    lits: list[Literal] = []
    comments: list[tuple[int, int]] = []
    _dart_code(src, 0, lits, comments, nested=False)
    return lits, comments


def _dart_code(src, i, lits, comments, nested):
    depth = 0
    while True:
        m = _DART_TOKEN.search(src, i)
        if not m:
            return len(src)
        t = m.group()
        i = m.start()
        if t == "//":
            j = src.find("\n", i)
            j = len(src) if j < 0 else j
            comments.append((i, j))
            i = j
        elif t == "/*":
            j = _skip_block_comment(src, i)
            comments.append((i, j))
            i = j
        elif t == "{":
            depth += 1
            i += 1
        elif t == "}":
            if nested and depth == 0:
                return i + 1
            depth -= 1
            i += 1
        else:
            raw = i > 0 and src[i - 1] == "r" and (i < 2 or not _IDENT.match(src[i - 2]))
            i = _dart_string(src, i, t, raw, lits, comments)


def _dart_string(src, i, quote, raw, lits, comments):
    start = i
    i += len(quote)
    triple = len(quote) == 3
    stop = re.compile(re.escape(quote) + (r"" if triple else r"|\n") + (r"" if raw else r"|\\|\$"))
    buf = []
    interp = False
    while True:
        m = stop.search(src, i)
        if not m:
            buf.append(src[i:])
            i = len(src)
            break
        buf.append(src[i : m.start()])
        t = m.group()
        i = m.end()
        if t == quote or t == "\n":
            break
        if t == "\\":
            nxt = src[i : i + 1]
            buf.append({"n": "\n", "t": "\t", "r": "\r"}.get(nxt, nxt))
            i += 1
        elif src.startswith("{", i):
            interp = True
            buf.append("\x00")
            i = _dart_code(src, i + 1, lits, comments, nested=True)
        else:
            n = _DART_NAME.match(src, i)
            if n:
                interp = True
                buf.append("\x00")
                i = n.end()
            else:
                buf.append("$")
    lits.append(Literal(start, "".join(buf), interp))
    return i


_RUST_TOKEN = re.compile(r"""//|/\*|(?<![A-Za-z0-9_])(?:br|cr|r)(?=#*")|"|'""")
_RUST_CHAR = re.compile(r"""'(?:\\(?:u\{[0-9a-fA-F]{1,6}\}|x[0-9a-fA-F]{2}|.)|[^\\'\n])'""")
_RUST_STR = re.compile(r'(?:[^"\\]|\\.)*"', re.S)
_RUST_UNESCAPE = re.compile(r"\\(\n\s*|u\{[0-9a-fA-F]{1,6}\}|x[0-9a-fA-F]{2}|.)", re.S)


def _rust_unescape(body: str) -> str:
    def one(m):
        e = m.group(1)
        if e[0] == "\n":
            return ""
        if e[0] == "u":
            return chr(int(e[2:-1], 16))
        if e[0] == "x":
            return chr(int(e[1:], 16))
        return {"n": "\n", "t": "\t", "r": "\r", "0": "\0"}.get(e, e)

    return _RUST_UNESCAPE.sub(one, body)


def scan_rust(src: str) -> tuple[list[Literal], list[tuple[int, int]]]:
    """String literals of Rust source and the spans of its comments and literals."""
    lits: list[Literal] = []
    spans: list[tuple[int, int]] = []
    i = 0
    while True:
        m = _RUST_TOKEN.search(src, i)
        if not m:
            break
        t = m.group()
        i = m.start()
        if t == "//":
            j = src.find("\n", i)
            j = len(src) if j < 0 else j
            spans.append((i, j))
            i = j
        elif t == "/*":
            j = _skip_block_comment(src, i)
            spans.append((i, j))
            i = j
        elif t == "'":
            c = _RUST_CHAR.match(src, i)
            if c:
                spans.append((i, c.end()))
                i = c.end()
            else:
                i += 1  # a lifetime
        elif t == '"':
            s = _RUST_STR.match(src, i + 1)
            j = s.end() if s else len(src)
            body = src[i + 1 : j - 1]
            lits.append(Literal(i, _rust_unescape(body), bool(re.search(r"\{[A-Za-z0-9_]*\}", body))))
            spans.append((i, j))
            i = j
        else:  # raw string r"..." / r#"..."#
            hashes = re.compile(r"#*").match(src, m.end()).group()
            open_end = m.end() + len(hashes) + 1
            close = '"' + hashes
            j = src.find(close, open_end)
            j = len(src) if j < 0 else j
            body = src[open_end:j]
            lits.append(Literal(i, body, bool(re.search(r"\{[A-Za-z0-9_]*\}", body))))
            spans.append((i, j + len(close)))
            i = j + len(close)
    return lits, spans


def _mask(src: str, spans: list[tuple[int, int]]) -> str:
    """src with the spans blanked out, keeping newlines and positions."""
    parts = []
    last = 0
    for s, e in spans:
        parts.append(src[last:s])
        parts.append(re.sub(r"[^\n]", " ", src[s:e]))
        last = e
    parts.append(src[last:])
    return "".join(parts)


_TEST_FILE = re.compile(r"(^|_)tests?\.rs$")
_TEST_MOD = re.compile(r"^(?:#\[cfg\(test\)\][ \t]*\n(?:[ \t]*#\[[^\n]*\n)*[ \t]*)?(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*\{", re.M)


def rust_test_spans(src: str, spans: list[tuple[int, int]]) -> list[tuple[int, int]]:
    """Spans of mod blocks under #[cfg(test)], and of a top-level mod test / mod tests."""
    code = _mask(src, spans)
    out = []
    for m in _TEST_MOD.finditer(code):
        if not (m.group().startswith("#[cfg(test)]") or m.group(1) in ("test", "tests")):
            continue
        depth = 0
        j = m.end() - 1
        while j < len(code):
            if code[j] == "{":
                depth += 1
            elif code[j] == "}":
                depth -= 1
                if depth == 0:
                    break
            j += 1
        out.append((m.start(), j + 1))
    return out


@dataclass
class Use:
    where: str
    test: bool


@dataclass
class CodeScan:
    uses: dict[str, list[Use]] = field(default_factory=dict)
    unlisted: list[str] = field(default_factory=list)
    templates: list[tuple[str, int, str]] = field(default_factory=list)  # (rel, line, value)


def code_files(root: str):
    for base in CODE_DIRS:
        top = os.path.join(root, base)
        for dirpath, dirnames, files in os.walk(top):
            rel_dir = os.path.relpath(dirpath, root).replace(os.sep, "/")
            if rel_dir == LANG_DIR or rel_dir.startswith(LANG_DIR + "/"):
                dirnames[:] = []
                continue
            dirnames.sort()
            for name in sorted(files):
                if name.endswith(".dart") and not GENERATED.search(name) or name.endswith(".rs"):
                    yield f"{rel_dir}/{name}", os.path.join(dirpath, name)


def scan_code(root: str) -> CodeScan:
    scan = CodeScan()
    for rel, path in code_files(root):
        with open(path, encoding="utf-8", errors="replace") as f:
            src = f.read()
        dart = rel.endswith(".dart")
        lits, spans = scan_dart(src) if dart else scan_rust(src)
        tests = [] if dart else rust_test_spans(src, spans)
        whole_test = not dart and (_TEST_FILE.search(rel.rsplit("/", 1)[-1]) or "/tests/" in rel)
        starts = [0] + [m.end() for m in re.finditer("\n", src)]
        for lit in lits:
            v = lit.value
            if "nd-" not in v:
                continue
            line = bisect.bisect_right(starts, lit.pos)
            where = f"{rel}:{line}"
            test = bool(whole_test) or any(s <= lit.pos < e for s, e in tests)
            if not lit.interpolated and KEY.fullmatch(v):
                if v in NOT_TEXT or NOT_TEXT_CONTEXT.search(src[max(0, lit.pos - 40) : lit.pos]):
                    continue
                scan.uses.setdefault(v, []).append(Use(where, test))
                continue
            if test or not v.startswith("nd-"):
                continue
            # Built at run time or a prefix: the part before the variable.
            head = re.split(r"\x00|\{[A-Za-z0-9_]*\}", v)[0] if lit.interpolated else v
            if not lit.interpolated and not re.search(r"[-:]$", v):
                continue  # a sentence or a path that starts with nd-, not a key
            if head in NOT_TEXT_HEADS or NOT_TEXT_CONTEXT.search(src[max(0, lit.pos - 40) : lit.pos]):
                continue
            scan.templates.append((rel, line, v))
    return scan


# ---------------------------------------------------------------------------
# Run-time keys


@dataclass
class Built:
    key: str
    where: str


def resolve_runtime(root: str, table: list[RuntimeKey]):
    """The keys each RUNTIME_KEYS entry builds, and problems with the table."""
    built: dict[str, list[Built]] = {}
    problems: list[str] = []
    cache: dict[str, str | None] = {}

    def source_of(rel):
        if rel not in cache:
            path = os.path.join(root, rel)
            if not os.path.exists(path):
                cache[rel] = None
            else:
                with open(path, encoding="utf-8") as f:
                    src = f.read()
                _, comments = scan_dart(src) if rel.endswith(".dart") else scan_rust(src)
                if rel.endswith(".rs"):
                    comments = [c for c in comments if src.startswith(("//", "/*"), c[0])]
                cache[rel] = _mask(src, comments)
        return cache[rel]

    def line_of(src, pos):
        return src.count("\n", 0, pos) + 1

    for entry in table:
        src = source_of(entry.file)
        if src is None:
            problems.append(f"{entry.name}: {entry.file} is gone")
            continue
        site = re.search(entry.site, src)
        if not site:
            problems.append(f"{entry.name}: {entry.file} no longer builds {entry.template}")
            continue
        site_at = f"{entry.file}:{line_of(src, site.start())}"
        built[entry.name] = []
        if not entry.sources:
            continue
        for source in entry.sources:
            ssrc = source_of(source.file)
            if ssrc is None:
                problems.append(f"{entry.name}: {source.file} is gone")
                continue
            calls = 0
            for m in re.finditer(r"\b" + re.escape(source.call) + r"\(", ssrc):
                if re.search(r"\bWidget\s+$", ssrc[max(0, m.start() - 20) : m.start()]):
                    continue  # the definition
                calls += 1
                a = re.compile(source.arg).match(ssrc, m.end())
                at = f"{source.file}:{line_of(ssrc, m.start())}"
                if not a:
                    problems.append(f"{entry.name}: can't read the key from {source.call}() at {at}")
                    continue
                key = entry.template.replace("{}", a.group("s"))
                built[entry.name].append(Built(key, f"{at} via {site_at}"))
            if calls == 0:
                problems.append(f"{entry.name}: no {source.call}() calls left in {source.file}")
    return built, problems


def entry_prefix(entry: RuntimeKey) -> str:
    return entry.template.split("{}")[0]


def _is_listed(entry_table, rel, value):
    """Whether a run-time nd- string is the site of a RUNTIME_KEYS entry."""
    for entry in entry_table:
        if entry.file == rel and entry_prefix(entry) and value.startswith(entry_prefix(entry)):
            return True
    return False


# ---------------------------------------------------------------------------
# The check


@dataclass
class Report:
    groups: list[tuple[str, list[str]]] = field(default_factory=list)

    def add(self, title: str, lines: list[str]):
        if lines:
            self.groups.append((title, lines))

    def count(self) -> int:
        return sum(len(lines) for _, lines in self.groups)


def placeholders(text: str) -> Counter:
    return Counter(PLACEHOLDER.findall(text))


def _describe(c: Counter) -> str:
    return ", ".join(f"{n}x {p}" for p, n in sorted(c.items())) or "none"


def load_langs(root: str, names: list[str]) -> dict[str, LangFile]:
    out = {}
    for name in names:
        path = os.path.join(root, LANG_DIR, name + ".rs")
        if not os.path.exists(path):
            out[name] = LangFile(name, [], [(0, "file is missing")])
        else:
            out[name] = parse_lang_file(path, name)
    return out


def used_keys(root: str, en_keys: set[str]):
    """(uses for rule 1, uses for rule 4, keys built at run time, problems with the table)."""
    scan = scan_code(root)
    built, table_problems = resolve_runtime(root, RUNTIME_KEYS)
    for rel, line, value in scan.templates:
        if not _is_listed(RUNTIME_KEYS, rel, value):
            shown = value.replace("\x00", "$…")
            table_problems.append(f"{rel}:{line}: builds '{shown}', which RUNTIME_KEYS doesn't list")
    for key in sorted(NOT_TEXT):
        if key in en_keys:
            table_problems.append(f"NOT_TEXT lists {key}, but en.rs has it as a text")
    return scan, built, table_problems


def check(root: str, only: list[str] | None = None, all_complete: bool = False) -> Report:
    report = Report()
    names = lang_names(root)
    if only is not None:
        names = [n for n in names if n in only]
    langs = load_langs(root, sorted(set(names) | {"en"}))
    en = langs["en"]
    en_nd = {}
    for e in en.nd():
        en_nd.setdefault(e.key, e)
    scan, built, table_problems = used_keys(root, set(en_nd))

    # 1. Keys the code uses that en.rs lacks.
    lines = []
    for key in sorted(scan.uses):
        if key not in en_nd:
            lines.append(f"{key}  ({', '.join(u.where for u in scan.uses[key][:3])})")
    for entry in RUNTIME_KEYS:
        if entry.required:
            for b in built.get(entry.name, []):
                if b.key.startswith("nd-") and b.key not in en_nd:
                    lines.append(f"{b.key}  (built at {b.where})")
        if not entry.sources and entry.name in built and entry_prefix(entry).startswith("nd-"):
            if not any(k.startswith(entry_prefix(entry)) for k in en_nd):
                lines.append(f"{entry_prefix(entry)}*  (no key under the prefix of {entry.name})")
    report.add("1. The code uses nd- keys that en.rs lacks:", lines)
    report.add("1. The tables of scripts/check_lang_keys.py (RUNTIME_KEYS, NOT_TEXT) don't match the code:", table_problems)

    # 5. Parse errors, before the rules that read the entries.
    parse = []
    empty = []
    for name in names_in_order(names, langs):
        lf = langs[name]
        for no, msg in lf.errors:
            parse.append(f"{name}.rs:{no}: {msg}")
        if name != "template":
            for e in lf.nd():
                if e.value == "":
                    empty.append(f"{name}.rs:{e.line}: {e.key}")

    # 2. Key sets.
    complete = None if all_complete else COMPLETE
    for name in names_in_order(names, langs):
        lf = langs[name]
        seen: dict[str, list[int]] = {}
        for e in lf.nd():
            seen.setdefault(e.key, []).append(e.line)
        twice = [f"{k} (lines {', '.join(map(str, ls))})" for k, ls in sorted(seen.items()) if len(ls) > 1]
        report.add(f"2. {name}.rs has nd- keys twice:", twice)
        if name == "en":
            continue
        extra = [f"{k}  ({name}.rs:{seen[k][0]})" for k in sorted(seen) if k not in en_nd]
        report.add(f"2. {name}.rs has nd- keys that en.rs lacks:", extra)
        if complete is None or name in complete:
            missing = [k for k in sorted(en_nd) if k not in seen]
            report.add(f"2. {name}.rs lacks nd- keys that en.rs has:", missing)

    # 3. Placeholders.
    lines = []
    for name in names_in_order(names, langs):
        if name in ("en", "template"):
            continue
        for e in langs[name].nd():
            ref = en_nd.get(e.key)
            if ref is None or e.value == "":
                continue
            a, b = placeholders(e.value), placeholders(ref.value)
            if a != b:
                lines.append(f"{name}.rs:{e.line}: {e.key} has {_describe(a)}, en.rs has {_describe(b)}")
    report.add("3. nd- texts with other placeholders than en.rs:", lines)

    # 4. Keys en.rs has that the code doesn't use.
    unused = unused_keys(en_nd, scan, built)
    report.add(
        "4. en.rs has nd- keys the code doesn't use:",
        [f"{k}  (en.rs:{en_nd[k].line})" for k in unused],
    )

    report.add("5. Language files that don't parse:", parse)
    report.add("5. Empty nd- texts:", empty)
    return report


def names_in_order(names, langs):
    return [n for n in names if n in langs]


def unused_keys(en_nd, scan: CodeScan, built) -> list[str]:
    used = {k for k, uses in scan.uses.items() if any(not u.test for u in uses)}
    for entry in RUNTIME_KEYS:
        if entry.name not in built:
            continue
        used |= {b.key for b in built[entry.name]}
        if not entry.sources:
            used |= {k for k in en_nd if k.startswith(entry_prefix(entry))}
    return [k for k in sorted(en_nd) if k not in used]


def repo_root() -> str:
    return os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description="Check the nd- language keys against the code.")
    p.add_argument("--root", default=repo_root(), help="repository root (default: the one this script is in)")
    p.add_argument("--only", help="comma-separated language files to check, e.g. en,de,template")
    p.add_argument("--all", action="store_true", help="every language file must have every nd- key")
    p.add_argument("--list-unused", action="store_true", help="list the nd- keys of en.rs the code doesn't use")
    p.add_argument("--list-missing", action="store_true", help="list, per language file, the nd- keys it lacks")
    p.add_argument("--list-runtime", action="store_true", help="list the keys the run-time table builds")
    args = p.parse_args(argv)
    root = args.root

    only = None
    if args.only:
        only = [n.strip().removesuffix(".rs") for n in args.only.split(",") if n.strip()]
        known = set(lang_names(root))
        bad = [n for n in only if n not in known]
        if bad:
            print(f"--only: not in the mod list of src/lang.rs: {', '.join(bad)}", file=sys.stderr)
            return 2

    if args.list_unused or args.list_missing or args.list_runtime:
        langs = load_langs(root, ["en"])
        en_nd = {}
        for e in langs["en"].nd():
            en_nd.setdefault(e.key, e)
        scan, built, problems = used_keys(root, set(en_nd))
        if args.list_runtime:
            for entry in RUNTIME_KEYS:
                print(f"{entry.name}: {entry.template} ({'required' if entry.required else 'optional'})")
                if not entry.sources:
                    print(f"  prefix {entry_prefix(entry)}: {sum(k.startswith(entry_prefix(entry)) for k in en_nd)} key(s) in en.rs")
                for b in built.get(entry.name, []):
                    mark = "" if b.key in en_nd else "  (no text)"
                    print(f"  {b.key}  {b.where.split(' via ')[0]}{mark}")
            for line in problems:
                print(f"  problem: {line}")
        if args.list_unused:
            for k in unused_keys(en_nd, scan, built):
                print(k)
        if args.list_missing:
            names = lang_names(root)
            if only is not None:
                names = [n for n in names if n in only]
            for name, lf in load_langs(root, names).items():
                if name == "en":
                    continue
                have = {e.key for e in lf.nd()}
                missing = [k for k in sorted(en_nd) if k not in have]
                for k in missing:
                    print(f"{name}.rs: {k}")
        return 0

    report = check(root, only=only, all_complete=args.all)
    if report.count():
        for title, lines in report.groups:
            print(title)
            for line in lines:
                print("  " + line)
        print(f"{report.count()} problem(s).")
        return 1
    print("The nd- language keys match the code.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
