#!/usr/bin/env python3
"""Name the build caches of main that a newer one has replaced.

Reads the JSON lines of the caches (id, key, ref, created_at) and prints the
ids to delete. A build cache's key ends in hashes of Cargo.lock, the compiler
or the ports, so every change of those leaves the old entry behind. The
entries of one platform are the same key without the hashes: the newest stays.
Everything else, such as the bridge files, is left alone.

  gh api --paginate "repos/<repo>/actions/caches?ref=refs/heads/main&per_page=100" \
    --jq '.actions_caches[]' | python3 scripts/tidy_build_caches.py refs/heads/main
"""

from __future__ import annotations

import json
import re
import sys
from collections.abc import Iterable

# Rust on Windows and macOS (Swatinem/rust-cache), Rust on Linux, vcpkg
FAMILIES = (
    re.compile(r"^(?P<family>.+-build-for-.+)-[0-9a-f]{8}-[0-9a-f]{8}$"),
    re.compile(r"^(?P<family>linux-.+-rust)-[0-9.]+-[0-9a-f]{64}$"),
    re.compile(r"^(?P<family>vcpkg-.+)-[0-9a-f]{40}-[0-9a-f]{64}-[0-9]+$"),
)


def family(key: str) -> str | None:
    for pattern in FAMILIES:
        if match := pattern.match(key):
            return match["family"]
    return None


def superseded(caches: Iterable[dict], ref: str) -> list[dict]:
    newest: dict[str, dict] = {}
    old: list[dict] = []
    for cache in sorted(caches, key=lambda c: c["created_at"], reverse=True):
        name = family(cache["key"])
        if name is None or cache["ref"] != ref:
            continue
        if name in newest:
            old.append(cache)
        else:
            newest[name] = cache
    return old


def main() -> None:
    caches = [json.loads(line) for line in sys.stdin if line.strip()]
    for cache in superseded(caches, sys.argv[1]):
        print(cache["id"], cache["key"])


if __name__ == "__main__":
    main()
