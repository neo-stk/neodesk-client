#!/usr/bin/env bash
# Tells the maintainers about the nightly checks (nightly.yml) in one issue:
# opened by the first failed night, left alone by the next ones, closed by a
# night in which everything passed. A job that ran into its time limit counts
# as failed: GitHub calls it cancelled, and it has a runner. A job that found
# no runner says nothing.
#
# PASSED is "true" or "false"; gh needs GH_TOKEN.
set -euo pipefail
TITLE="The nightly checks fail on main"
RUN="${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}"

open="$(gh issue list -R "${GITHUB_REPOSITORY}" --state open --search "\"${TITLE}\" in:title" --json number,title \
  --jq "[.[] | select(.title == \"${TITLE}\")][0].number // empty")"

jobs="$(gh api --paginate "repos/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}/jobs?per_page=100" \
  --jq '.jobs[] | select(.conclusion == "failure" or (.conclusion == "cancelled" and (.runner_name // "") != "")) | "- [\(.name)](\(.html_url))"')"

if [ -n "${jobs}" ]; then
  if [ -n "${open}" ]; then
    echo "#${open} is open already"
    exit 0
  fi
  gh issue create -R "${GITHUB_REPOSITORY}" --title "${TITLE}" --label bug --body "These jobs failed or ran into their time limit on ${GITHUB_SHA:0:9}:

${jobs}

Run: ${RUN}

The next green night closes this issue."
elif [ "${PASSED}" = true ] && [ -n "${open}" ]; then
  gh issue close "${open}" -R "${GITHUB_REPOSITORY}" --comment "Everything passed on ${GITHUB_SHA:0:9}: ${RUN}"
fi
