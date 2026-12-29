#!/usr/bin/env bash
# Checks that a release tag names arora's version, so that a tag publishes only
# the release it names.
#
#   check_release_tag.sh <tag>    exit 1 unless <tag> is `v` followed by arora's version
#
# release.yml runs it on a pushed tag before it publishes anything:
# `v0.19.0-beta.1` then publishes only from a tree whose arora is 0.19.0-beta.1,
# never from one whose arora is 0.19.0. The version is arora's in
# `cargo metadata`.
set -euo pipefail
tag=${1:?usage: check_release_tag.sh <tag>}
cd "$(git rev-parse --show-toplevel)"

ver=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "arora") | .version')
[[ -n $ver ]] || { echo "::error::arora is not in the workspace"; exit 1; }
if [[ $tag != "v$ver" ]]; then
  echo "::error::tag $tag does not name arora's version $ver: only the tag v$ver publishes this tree"
  exit 1
fi
echo "tag $tag names arora $ver"
