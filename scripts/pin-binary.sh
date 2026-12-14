#!/usr/bin/env bash
# The commit that a release's tag names: the release commit's (C's) child that changes only binary.json, with the
# version and the SHA-256s of the built archives. Made with the git data API, so nothing is pushed to a branch. No tag
# is made here: the Release workflow's `release` job runs this at C, checks that the commit is C's child, and tags it
# (annotated `release: run <run id>`) right before the GitHub release, so no tag exists without its files.
# Writes `sha=<commit>` to $GITHUB_OUTPUT.
#
#   scripts/pin-binary.sh <version> <release commit> <dist dir>
#
# Env: GITHUB_REPOSITORY, GH_TOKEN (contents: write), GITHUB_OUTPUT. If the tag exists already (an earlier attempt got
# as far as the tag), the commit it is on (an annotated tag's object peeled; releases before 0.3.3 have lightweight
# ones) is reused only if its tree is the release commit's with only binary.json replaced by this one; any other
# commit under that tag is an error.
set -euo pipefail

version=$1
release=$2
dist=$3
api="repos/$GITHUB_REPOSITORY"
here=$(dirname "$0")
work=$(mktemp -d)

gh api "$api/git/matching-refs/tags/v$version" >"$work/refs.json"
ref=$(node "$here/pin.js" tag "$version" "$work/refs.json")
case "$ref" in
  "") tagged="" ;;
  "tag "*)
    gh api "$api/git/tags/${ref#tag }" >"$work/tag.json"
    tagged=$(node "$here/pin.js" peel "$version" "$work/tag.json")
    ;;
  *) tagged=${ref#commit } ;;
esac

gh api "$api/git/commits/$release" --jq .tree.sha >"$work/tree"
gh api "$api/git/trees/$(<"$work/tree")" >"$work/tree.json"
gh api "$api/contents/binary.json?ref=$release" --jq .content | base64 -d >"$work/old.json"

if [[ -n "$tagged" ]]; then
  gh api "$api/git/commits/$tagged" >"$work/commit.json"
  node "$here/pin.js" reuse "$version" "$dist" "$release" "$work/commit.json" "$work/tree.json" "$work/old.json"
  echo "tag v$version is already on $tagged, the pinning commit of $release"
  echo "sha=$tagged" >>"$GITHUB_OUTPUT"
  exit 0
fi

node "$here/pin.js" render "$version" "$dist" "$work/old.json" >"$work/new.json"

tree=$(jq -n --rawfile content "$work/new.json" --arg base "$(<"$work/tree")" \
  '{base_tree: $base, tree: [{path: "binary.json", mode: "100644", type: "blob", content: $content}]}' |
  gh api --method POST "$api/git/trees" --input - --jq .sha)
sha=$(jq -n --arg tree "$tree" --arg parent "$release" --arg message "Pin ci-setup $version in binary.json" \
  '{message: $message, tree: $tree, parents: [$parent]}' |
  gh api --method POST "$api/git/commits" --input - --jq .sha)
echo "pinning commit $sha of $release made for v$version"
echo "sha=$sha" >>"$GITHUB_OUTPUT"
