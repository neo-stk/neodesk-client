#!/usr/bin/env python3
"""Fail a Companion build whose shipped library came out as a Desktop one.

build.py checks the build kind inside the run-on-arch container, where cargo and
build.py read the same environment. When the job's variables never reach that
container (neodeskapp/neodesk#559), build.py asks for a Desktop, the library is a
Desktop, and the container check passes. This runs on the runner afterwards,
where the job's own inputs are, and reads the marker common.rs compiles into the
shipped library, so it catches exactly that failure.

  NEODESK_GENERIC_SUPPORT=1 python3 scripts/check_build_kind.py <library> ...

A Companion is wanted when NEODESK_GENERIC_SUPPORT or NEODESK_SUPPORT_CONFIG_B64
is set; otherwise a Desktop. Exits non-zero when a library is missing, carries
the wrong marker, or carries none.
"""
from __future__ import annotations

import glob
import os
import sys
from collections.abc import Mapping, Sequence

COMPANION = b"NEODESK_BUILD_KIND=companion"
DESKTOP = b"NEODESK_BUILD_KIND=desktop"


def wants_companion(env: Mapping[str, str]) -> bool:
    return bool(env.get("NEODESK_GENERIC_SUPPORT", "").strip() or env.get("NEODESK_SUPPORT_CONFIG_B64", "").strip())


def wrong(path: str, companion: bool) -> str | None:
    """The reason the library at `path` is not the wanted kind, or None."""
    with open(path, "rb") as f:
        data = f.read()
    want, other = (COMPANION, DESKTOP) if companion else (DESKTOP, COMPANION)
    if want in data and other not in data:
        return None
    kind = "Companion" if companion else "Desktop"
    return f"{path}: a {kind} was asked for, but its library does not carry {want.decode()} (the build variables did not reach the container)"


def main(patterns: Sequence[str], env: Mapping[str, str]) -> int:
    companion = wants_companion(env)
    paths = [p for pattern in patterns for p in sorted(glob.glob(pattern))]
    if not paths:
        print("::error::check_build_kind: no library found to check", file=sys.stderr)
        return 1
    reasons = [reason for path in paths if (reason := wrong(path, companion))]
    for reason in reasons:
        print(f"::error::{reason}", file=sys.stderr)
    if reasons:
        return 1
    kind = "Companion" if companion else "Desktop"
    print(f"build-kind ok on the runner: a {kind}, {len(paths)} library file(s)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
