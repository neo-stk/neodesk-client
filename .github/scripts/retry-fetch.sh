#!/usr/bin/env bash
# Retry fetch commands independently of unpacking and checksum verification.
set -u

for attempt in 1 2 3; do
  "$@" && exit 0
  status=$?
  if [ "$attempt" -eq 3 ]; then
    exit "$status"
  fi
  printf 'Fetch failed (exit %s, attempt %s/3). Retrying in 5 seconds.\n' "$status" "$attempt" >&2
  sleep 5
done
