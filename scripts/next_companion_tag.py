#!/usr/bin/env python3
"""Print or check the tag of a NeoDesk Companion release.

The Companion carries the client's version, the one in Cargo.toml, like
Desktop and Headless. A fix for one of them takes the next free last number,
so an app can skip numbers: Desktop 27.1.0, Companion 27.1.1, Desktop 27.1.2.

Reads the existing tags, one per line, from stdin and prints
companion-v<version>; fails when that is tagged already, because the version
in Cargo.toml then has to go up first. With --check it prints nothing and
fails unless the tag names that version, with or without a pre-release
suffix (companion-v27.1.0-rc.1).

    git tag -l 'companion-v*' | python3 scripts/next_companion_tag.py 27.1.0
    python3 scripts/next_companion_tag.py 27.1.0 --check companion-v27.1.0
"""

from __future__ import annotations

import re
import sys
from collections.abc import Iterable


class TagError(Exception):
    pass


def next_companion_tag(version: str, tags: Iterable[str]) -> str:
    tag = f"companion-v{version}"
    if tag in (t.strip() for t in tags):
        raise TagError(f"{tag} is already released; bump the version in Cargo.toml")
    return tag


def check_companion_tag(version: str, tag: str) -> None:
    if not re.fullmatch(re.escape(f"companion-v{version}") + r"(-[0-9A-Za-z.]+)?", tag):
        raise TagError(f"{tag} does not name the version in Cargo.toml, {version}")


def main() -> int:
    args = sys.argv[1:]
    check = len(args) == 3 and args[1] == "--check"
    if not (check or len(args) == 1) or not re.fullmatch(r"\d+\.\d+\.\d+", args[0]):
        print("usage: next_companion_tag.py <version> < tags | <version> --check <tag>", file=sys.stderr)
        return 2
    try:
        if check:
            check_companion_tag(args[0], args[2])
        else:
            print(next_companion_tag(args[0], sys.stdin))
    except TagError as e:
        print(f"::error::{e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
