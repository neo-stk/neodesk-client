#!/usr/bin/env bash
# Prints the commit a release has to name for its tag, or nothing when the tag
# is there already.
#
#   release_target.sh <tag> <commit>
#
# GitHub may refuse a job's token a release on a commit whose workflow files
# differ from the default branch's ("Resource not accessible by integration",
# HTTP 403; see "Create a release" in GitHub's REST documentation). Then the
# release needs a tag pushed by a person, and names no commit. Needs GH_TOKEN
# and GITHUB_REPOSITORY.
set -euo pipefail

if [ "$#" -ne 2 ]; then
  sed -n '5p' "$0" >&2
  exit 2
fi
tag="$1" commit="$2"
repo="repos/${GITHUB_REPOSITORY}"

# The refs that start with the name: an exact lookup answers 404 for a missing
# tag, which looks like any other failure
found="$(gh api "${repo}/git/matching-refs/tags/${tag}" \
  --jq ".[] | select(.ref == \"refs/tags/${tag}\") | .object.type + \" \" + .object.sha")"
if [ -n "${found}" ]; then
  tagged="${found#* }"
  if [ "${found%% *}" = "tag" ]; then
    tagged="$(gh api "${repo}/git/tags/${tagged}" --jq .object.sha)"
  fi
  if [ "${tagged}" != "${commit}" ]; then
    echo "::error::${tag} is on ${tagged}, but this run built ${commit}" >&2
    exit 1
  fi
  exit 0
fi

workflows() {
  gh api "${repo}/contents/.github?ref=$1" --jq '.[] | select(.name == "workflows") | .sha'
}
default="$(gh api "${repo}" --jq .default_branch)"
if [ "$(workflows "${commit}")" != "$(workflows "${default}")" ]; then
  echo "::warning::The workflow files on ${default} changed since ${commit}, so GitHub may refuse this release with HTTP 403. If it does, push the tag yourself (git push origin ${commit}:refs/tags/${tag}), cancel the build that the tag starts, and rerun this job." >&2
fi
echo "${commit}"
