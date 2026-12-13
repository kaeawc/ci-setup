#!/usr/bin/env bash
# Puts a release's checksums in binary.json on the main branch, as a commit of its own, and prints the commit.
# The release's tag goes on that commit, so the commit that Dependabot picks for a release runs that release.
#
#   scripts/pin-binary.sh <version> <dist dir>
#
# Env: GITHUB_REPOSITORY, GH_TOKEN (contents: write, and allowed past main's rules), GITHUB_OUTPUT. A rerun
# finds the commit already there and prints it.
set -euo pipefail

version=$1
dist=$2
api="repos/$GITHUB_REPOSITORY"
here=$(dirname "$0")
work=$(mktemp -d)

gh api "$api/contents/binary.json?ref=main" >"$work/file.json"
blob=$(jq -r .sha "$work/file.json")
jq -r .content "$work/file.json" | base64 -d >"$work/old.json"
node "$here/pin.js" render "$version" "$dist" "$work/old.json" >"$work/new.json"

if cmp -s "$work/old.json" "$work/new.json"; then
  sha=$(gh api "$api/commits?sha=main&path=binary.json&per_page=1" --jq '.[0].sha')
  echo "main already pins $version, at $sha"
else
  if ! sha=$(gh api --method PUT "$api/contents/binary.json" \
    -f "message=Pin ci-setup $version in binary.json" -f "content=$(base64 -w0 "$work/new.json")" \
    -f "sha=$blob" -f branch=main --jq .commit.sha 2>"$work/error"); then
    cat "$work/error"
    echo "::error::could not commit binary.json to main: main's ruleset has to let this workflow's token push (RELEASING.md)"
    exit 1
  fi
  echo "pinned $version at $sha"
fi
echo "sha=$sha" >>"$GITHUB_OUTPUT"
