#!/usr/bin/env bash
# Tags GITHUB_SHA as `action/v<version>` once every archive that binary.json pins is there and has the pinned
# SHA-256. A tag never moves: it does nothing when that version has one.
#
#   scripts/action-tag.sh binary.json
#
# Env: GITHUB_REPOSITORY, GITHUB_SHA, GH_TOKEN (contents: write). With DRY_RUN=1 it only checks and says what
# it would do.
set -euo pipefail

pin=$1
version=$(jq -er .version "$pin")
tag=action/v$version

# The version this commit is: pinning an older release is no release.
source=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$(dirname "$pin")/Cargo.toml" | head -n 1)
if [[ "$version" != "$source" ]]; then
  echo "::error::binary.json pins $version, but Cargo.toml says $source"
  exit 1
fi

archives=$(jq -er '.releases as $at | .version as $v | .sha256 | to_entries[]
  | "\(.value) \($at)/v\($v)/ci-setup-\(.key)-v\($v).tar.gz"' "$pin")
while read -r pinned url; do
  got=$(curl -fsSL --retry 3 "$url" | sha256sum | cut -d' ' -f1)
  if [[ "$got" != "$pinned" ]]; then
    echo "::error::$url has SHA-256 $got, not the pinned $pinned"
    exit 1
  fi
done <<<"$archives"

# Fails on an API error, rather than reading it as "no such tag".
tagged=$(gh api "repos/$GITHUB_REPOSITORY/git/matching-refs/tags/$tag" --jq "any(.[]; .ref == \"refs/tags/$tag\")")
if [[ "$tagged" == true ]]; then
  echo "$tag is there already"
elif [[ -n "${DRY_RUN:-}" ]]; then
  echo "would tag $GITHUB_SHA as $tag"
else
  gh api "repos/$GITHUB_REPOSITORY/git/refs" -f "ref=refs/tags/$tag" -f "sha=$GITHUB_SHA" --silent
  echo "tagged $GITHUB_SHA as $tag"
fi
