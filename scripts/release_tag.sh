#!/usr/bin/env bash
# Makes sure a release's tag is on the commit that was built.
#
#   release_tag.sh <tag> <commit>
#
# The release then names the tag only. GitHub may refuse a job's token a
# release that names a commit whose workflow files differ from the default
# branch's ("Resource not accessible by integration", HTTP 403; see "Create a
# release" in GitHub's REST documentation), and main can get such a change
# while a build runs. A tag made with a job's token starts no other run.
# Needs GH_TOKEN with contents: write, and GITHUB_REPOSITORY.
set -euo pipefail

if [ "$#" -ne 2 ]; then
  sed -n '4p' "$0" >&2
  exit 2
fi
tag="$1" commit="$2"
repo="repos/${GITHUB_REPOSITORY}"

# The commit the tag is on, nothing without the tag. The refs that start with
# the name: an exact lookup answers 404 for a missing tag, which looks like
# any other failure
tagged() {
  local found
  found="$(gh api "${repo}/git/matching-refs/tags/${tag}" \
    --jq ".[] | select(.ref == \"refs/tags/${tag}\") | .object.type + \" \" + .object.sha")" || return 1
  if [ "${found%% *}" = "tag" ]; then
    gh api "${repo}/git/tags/${found#* }" --jq .object.sha
  else
    echo "${found#* }"
  fi
}

for wait in ${RELEASE_TAG_WAITS:-5 20 60 0}; do
  on="$(tagged)"
  if [ "${on}" = "${commit}" ]; then
    exit 0
  fi
  if [ -n "${on}" ]; then
    echo "::error::${tag} is on ${on}, but this run built ${commit}" >&2
    exit 1
  fi
  gh api -X POST "${repo}/git/refs" -f "ref=refs/tags/${tag}" -f "sha=${commit}" --silent || sleep "${wait}"
done
if [ "$(tagged)" = "${commit}" ]; then
  exit 0
fi
echo "::error::GitHub does not let this job make the tag ${tag}. Push it yourself (git push origin ${commit}:refs/tags/${tag}), cancel the build that the tag starts, and rerun this job." >&2
exit 1
