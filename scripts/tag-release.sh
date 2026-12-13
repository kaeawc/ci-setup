#!/usr/bin/env bash
# Creates the tag `v<version>` on the pinning commit, in the release job right before `gh release create --verify-tag`,
# so no tag exists without the files of its release. A tag that exists already (a rerun) has to be on that commit.
#
#   scripts/tag-release.sh <version> <pinning commit>
#
# Env: GITHUB_REPOSITORY, GH_TOKEN (contents: write).
set -euo pipefail

version=$1
sha=$2
api="repos/$GITHUB_REPOSITORY"
here=$(dirname "$0")
work=$(mktemp -d)

gh api "$api/git/matching-refs/tags/v$version" >"$work/refs.json"
if [[ -n $(node "$here/pin.js" tag "$version" "$work/refs.json") ]]; then
  node "$here/pin.js" same "$version" "$work/refs.json" "$sha"
  echo "tag v$version is already on $sha"
else
  gh api --method POST "$api/git/refs" -f "ref=refs/tags/v$version" -f "sha=$sha" >/dev/null
  echo "tag v$version created on $sha"
fi
