#!/usr/bin/env bash
# Tells the maintainers about the nightly checks (nightly.yml) in one issue:
# opened by the first failed night, left alone by the next ones, closed by a
# night in which everything passed. A night that was cancelled or found no
# runner says nothing.
#
# FAILED and PASSED are "true" or "false"; gh needs GH_TOKEN.
set -euo pipefail
TITLE="The nightly checks fail on main"
RUN="${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}"

open="$(gh issue list -R "${GITHUB_REPOSITORY}" --state open --search "\"${TITLE}\" in:title" --json number,title \
  --jq "[.[] | select(.title == \"${TITLE}\")][0].number // empty")"

if [ "${FAILED}" = true ]; then
  if [ -n "${open}" ]; then
    echo "#${open} is open already"
    exit 0
  fi
  jobs="$(gh api --paginate "repos/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}/jobs?per_page=100" \
    --jq '.jobs[] | select(.conclusion == "failure") | "- [\(.name)](\(.html_url))"')"
  gh issue create -R "${GITHUB_REPOSITORY}" --title "${TITLE}" --label bug --body "These jobs failed on ${GITHUB_SHA:0:9}:

${jobs}

Run: ${RUN}

The next green night closes this issue."
elif [ "${PASSED}" = true ] && [ -n "${open}" ]; then
  gh issue close "${open}" -R "${GITHUB_REPOSITORY}" --comment "Everything passed on ${GITHUB_SHA:0:9}: ${RUN}"
fi
