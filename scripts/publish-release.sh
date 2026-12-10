#!/usr/bin/env bash
set -euo pipefail

version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["package"]["version"])')
[[ $version =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]
tag="v$version"
commit=$(git rev-parse HEAD)
if [[ $commit != "$GITHUB_SHA" ]]; then
  echo 'The checkout does not match the tested commit.' >&2
  exit 1
fi

if git show-ref --verify --quiet "refs/tags/$tag"; then
  if ! git diff --quiet "$tag^{commit}" "$commit" -- Cargo.toml Cargo.lock src examples/host.example.json build.rs; then
    echo "$tag already identifies different engine sources. Bump the package version." >&2
    exit 1
  fi
else
  # The non-forced push reserves the tag for exactly the tested commit.
  git push origin "$commit:refs/tags/$tag"
fi

if state=$(gh release view "$tag" --json isDraft --jq '.isDraft'); then
  if [[ $state == false ]]; then exit 0; fi
  echo "An unpublished draft already exists for $tag." >&2
  exit 1
fi
gh release create "$tag" --verify-tag --title "Inkspect Code Review Engine $tag" --generate-notes
