#!/usr/bin/env bash
# Checks that a release tag names arora's version, so that a tag publishes only
# the release it names.
#
#   check_release_tag.sh <tag>    exit 1 unless <tag> is `v` followed by arora's version
#
# release.yml runs it on a tag before it publishes anything: `v0.19.0-beta.1`
# then publishes only from a tree whose arora is 0.19.0-beta.1, never from one
# whose arora is 0.19.0. The version is arora's in `cargo metadata`.
#
# A tag with a prerelease (a `-` before any `+build` metadata) publishes no final version: release.yml publishes
# every crate whose version crates.io lacks, and a version on crates.io is
# permanent, so a beta tag must not release a crate's final version before its
# release exists. Each of release.yml's `publishable` crates then has a
# prerelease version or one crates.io already has; an answer from crates.io other
# than found or not found fails the check, so a check that could not ask never
# passes.
set -euo pipefail
tag=${1:?usage: check_release_tag.sh <tag>}
cd "$(git rev-parse --show-toplevel)"

ver=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "arora") | .version')
[[ -n $ver ]] || { echo "::error::arora is not in the workspace"; exit 1; }
if [[ $tag != "v$ver" ]]; then
  echo "::error::tag $tag does not name arora's version $ver: only the tag v$ver publishes this tree"
  exit 1
fi
if [[ ${ver%%+*} == *-* ]]; then
  read -ra publishable < <(sed -n 's/^ *publishable=(\(.*\))$/\1/p' .github/workflows/release.yml)
  ((${#publishable[@]})) || { echo "::error::no publishable list in .github/workflows/release.yml"; exit 1; }
  versions=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | "\(.name) \(.version)"')
  failed=0
  for crate in "${publishable[@]}"; do
    cver=$(awk -v c="$crate" '$1 == c { print $2 }' <<<"$versions")
    [[ -z $cver || ${cver%%+*} == *-* ]] && continue
    # crates.io requires a User-Agent, as in release.yml; retries as in check_ceilings.sh.
    code=$(curl -s --retry 3 --retry-connrefused --max-time 20 -o /dev/null -w '%{http_code}' -H "User-Agent: arora-sdk-ci (github.com/semio-ai/arora-sdk)" \
      "https://crates.io/api/v1/crates/$crate/$cver" || true)
    case $code in
      200) ;;
      404) echo "::error::$crate $cver is a final version crates.io lacks: tag $tag would publish it before its release"; failed=1 ;;
      *) echo "::error::$crate $cver is a final version, and crates.io could not say whether it has it (HTTP ${code:-none})"; failed=1 ;;
    esac
  done
  ((failed == 0)) || exit 1
fi
echo "tag $tag names arora $ver"
