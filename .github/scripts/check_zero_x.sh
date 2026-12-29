#!/usr/bin/env bash
# Checks that arora and arora-web stay below 1.0.0, as Cargo's 0.x convention in
# AGENTS.md ("Versions and releases") has them.
#
#   check_zero_x.sh    exit 1, naming each crate that fails
#
# A crate fails when its workspace version is 1.0.0 or above and crates.io does
# not have that version: a version crates.io already has passes, since
# publishing skips it (arora 18.0.0). Only a version at 1.0.0 or above is looked
# up; an answer from crates.io other than found or not found fails the crate
# too, so a check that could not ask never passes. The versions come from
# `cargo metadata --no-deps`, which reads the manifests and fetches nothing.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

versions=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | "\(.name) \(.version)"')
failed=0
fail() { echo "::error::$1"; failed=1; }
for crate in arora arora-web; do
  ver=$(awk -v c="$crate" '$1 == c { print $2 }' <<<"$versions")
  if [[ -z $ver ]]; then fail "$crate is not in the workspace"; continue; fi
  if ((${ver%%.*} < 1)); then echo "$crate $ver: below 1.0.0"; continue; fi
  # crates.io requires a User-Agent, as in release.yml. A timeout, a refused
  # connection or an HTTP 408, 429 or 5xx is retried, so one transient error
  # does not fail the check.
  code=$(curl -s --retry 3 --retry-connrefused --max-time 20 -o /dev/null -w '%{http_code}' -H "User-Agent: arora-sdk-ci (github.com/semio-ai/arora-sdk)" \
    "https://crates.io/api/v1/crates/$crate/$ver" || true)
  case $code in
    200) echo "$crate $ver: at 1.0.0 or above, and already on crates.io" ;;
    404) fail "$crate $ver is at 1.0.0 or above and not on crates.io: $crate stays below 1.0.0 (AGENTS.md, Versions and releases)" ;;
    *) fail "$crate $ver is at 1.0.0 or above, and crates.io could not say whether it has it (HTTP ${code:-none})" ;;
  esac
done
exit "$failed"
