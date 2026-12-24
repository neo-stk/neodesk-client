#!/usr/bin/env bash
# Downloads the crates of Cargo.lock beside the next steps of a build job.
# The build caches hold no crate sources, and their git repositories take
# cargo two minutes. cargo locks its folder, so a build that starts earlier
# waits for this one, and fetches what is missing if it failed.
#
#   fetch-crates.sh <target> [cargo home]
set -euo pipefail
if [ -n "${2:-}" ]; then
  mkdir -p "$2"
  export CARGO_HOME="$2"
fi
nohup cargo fetch --locked --target "$1" > "${RUNNER_TEMP}/fetch-crates.log" 2>&1 < /dev/null &
