#!/usr/bin/env bash
# The commit that a release's tag names: the release commit's child that changes only binary.json, with the version
# and the SHA-256s of the built archives. Made with the git data API, so nothing is pushed to a branch, and the tag
# `v<version>` is created on it (created, never moved). Prints `sha=<commit>` to $GITHUB_OUTPUT.
#
#   scripts/pin-binary.sh <version> <release commit> <dist dir>
#
# Env: GITHUB_REPOSITORY, GH_TOKEN (contents: write), GITHUB_OUTPUT. A rerun finds the tag and reuses its commit if it
# is that child with those checksums; any other commit under that tag is an error.
set -euo pipefail

version=$1
release=$2
dist=$3
api="repos/$GITHUB_REPOSITORY"
here=$(dirname "$0")
work=$(mktemp -d)

gh api "$api/git/matching-refs/tags/v$version" >"$work/refs.json"
tagged=$(node "$here/pin.js" tag "$version" "$work/refs.json")

if [[ -n "$tagged" ]]; then
  gh api "$api/git/commits/$tagged" >"$work/commit.json"
  gh api "$api/contents/binary.json?ref=$tagged" --jq .content | base64 -d >"$work/binary.json"
  node "$here/pin.js" reuse "$version" "$dist" "$release" "$work/commit.json" "$work/binary.json"
  echo "tag v$version is already on $tagged, the pinning commit of $release"
  echo "sha=$tagged" >>"$GITHUB_OUTPUT"
  exit 0
fi

gh api "$api/git/commits/$release" --jq .tree.sha >"$work/tree"
gh api "$api/contents/binary.json?ref=$release" --jq .content | base64 -d >"$work/old.json"
node "$here/pin.js" render "$version" "$dist" "$work/old.json" >"$work/new.json"

tree=$(jq -n --rawfile content "$work/new.json" --arg base "$(<"$work/tree")" \
  '{base_tree: $base, tree: [{path: "binary.json", mode: "100644", type: "blob", content: $content}]}' |
  gh api --method POST "$api/git/trees" --input - --jq .sha)
sha=$(jq -n --arg tree "$tree" --arg parent "$release" --arg message "Pin ci-setup $version in binary.json" \
  '{message: $message, tree: $tree, parents: [$parent]}' |
  gh api --method POST "$api/git/commits" --input - --jq .sha)
gh api --method POST "$api/git/refs" -f "ref=refs/tags/v$version" -f "sha=$sha" >/dev/null
echo "tag v$version created on $sha, the pinning commit of $release"
echo "sha=$sha" >>"$GITHUB_OUTPUT"
