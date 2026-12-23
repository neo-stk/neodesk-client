#!/usr/bin/env bash
# Publishes a Companion release bundle as the GitHub Release <tag>.
#
#   publish_companion_release.sh <bundle dir> <tag> <commit> <build run url>
#
# The bundle is what the package job of neodesk-companion-release.yml
# uploads (installers, manifest.json, manifest.sig, SHA256SUMS). Its files
# are checked against SHA256SUMS first. The release job of that workflow
# runs this, and so does neodesk-companion-publish.yml for a build whose own
# release job could not publish. Needs GH_TOKEN and GITHUB_REPOSITORY, and
# runs in a checkout of <commit> (the notes and the download table).
set -euo pipefail

if [ "$#" -ne 4 ]; then
  sed -n '4p' "$0" >&2
  exit 2
fi
bundle="$1" tag="$2" commit="$3" run_url="$4"
version="${tag#companion-v}"
title="NeoDesk Companion ${version}"

(cd "${bundle}" && sha256sum -c SHA256SUMS)
manifest_version="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["version"])' "${bundle}/manifest.json")"
if [ "${manifest_version}" != "${version}" ]; then
  echo "::error::the bundle's manifest.json is version ${manifest_version}, not ${version}" >&2
  exit 1
fi

notes_dir="$(mktemp -d)"
{
  echo "### Notes"
  echo
  echo "- Nothing is baked into these packages: the server is entered on first start, or given to the MSI as the properties SERVER, KEY, API, TOKEN and GROUP, which install the Companion silently."
  echo "- In the console: **Add computers › Companion › Import latest release**. After that, **Add computers › Silent install** downloads the MSI with this server's values."
  echo "- Workflow run: ${run_url}"
} > "${notes_dir}/companion-extra.md"

# release-notes/<tag>.md, when the tag has one, comes first.
python3 scripts/generate_release_download_table.py \
  --product companion \
  --asset-dir "${bundle}" \
  --repo "${GITHUB_REPOSITORY}" \
  --tag "${tag}" \
  --release-name "${title}" \
  --commit "${commit}" \
  --extra-md-file "${notes_dir}/companion-extra.md" \
  --intro-md-file "release-notes/${tag}.md" \
  -o "${notes_dir}/release-notes.md"

# Never the latest release: the latest one is NeoDesk Desktop, which the
# server's client release cache serves. Not a pre-release either, since the
# server's import skips pre-releases. Without the tag, the release tags the
# commit that was built.
target="$(bash scripts/release_target.sh "${tag}" "${commit}")"
gh release create "${tag}" "${bundle}"/* \
  --repo "${GITHUB_REPOSITORY}" \
  ${target:+--target "${target}"} \
  --title "${title}" \
  --notes-file "${notes_dir}/release-notes.md" \
  --latest=false
