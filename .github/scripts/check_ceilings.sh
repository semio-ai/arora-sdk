#!/usr/bin/env bash
# Checks each crate release.yml publishes against its ceiling, the highest version
# line .github/ceilings.txt allows it: a major ("3"), or for a crate below 1.0.0 a
# major and minor ("0.19").
#
#   check_ceilings.sh    exit 1, naming each crate that fails (report on stdout)
#
# A crate fails when its workspace version is above its ceiling (by major, and by
# minor for a ceiling that names one) and crates.io does not have that version
# yet, or when it has no ceiling. A version crates.io already has passes, since
# publishing skips it: arora 18.0.0 under a ceiling of 0.19. Only a crate above
# its ceiling is looked up on crates.io; an answer other than found or not found
# fails it too, so a check that could not ask never passes. The crates are
# release.yml's `publishable` list, and their versions come from `cargo metadata`.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

ceilings=.github/ceilings.txt
read -ra publishable < <(sed -n 's/^ *publishable=(\(.*\))$/\1/p' .github/workflows/release.yml)
((${#publishable[@]})) || { echo "::error::no publishable list in .github/workflows/release.yml"; exit 1; }
versions=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | "\(.name) \(.version)"')

failed=0
fail() { echo "::error::$1"; failed=1; }
for crate in "${publishable[@]}"; do
  ver=$(awk -v c="$crate" '$1 == c { print $2 }' <<<"$versions")
  ceiling=$(awk -v c="$crate" '$1 == c { print $2 }' "$ceilings")
  if [[ -z $ver ]]; then fail "$crate is not in the workspace"; continue; fi
  if [[ -z $ceiling ]]; then fail "$crate $ver has no ceiling in $ceilings"; continue; fi
  major=${ver%%.*}
  minor=${ver#*.}; minor=${minor%%.*}
  # A ceiling "<major>.<minor>" caps the minor too; "<major>" caps the major only.
  if [[ $ceiling == *.* ]]; then
    ((major < ${ceiling%%.*} || (major == ${ceiling%%.*} && minor <= ${ceiling#*.}))) && within=1 || within=0
  else
    ((major <= ceiling)) && within=1 || within=0
  fi
  if ((within)); then echo "$crate $ver: within its ceiling of $ceiling"; continue; fi
  # crates.io requires a User-Agent, as in release.yml. A timeout, a refused
  # connection or an HTTP 408, 429 or 5xx is retried, so one transient error does
  # not fail the check; the answer after the last attempt still decides it.
  code=$(curl -s --retry 3 --retry-connrefused --max-time 20 -o /dev/null -w '%{http_code}' -H "User-Agent: arora-sdk-ci (github.com/semio-ai/arora-sdk)" \
    "https://crates.io/api/v1/crates/$crate/$ver" || true)
  case $code in
    200) echo "$crate $ver: above its ceiling of $ceiling, and already on crates.io" ;;
    404) fail "$crate $ver is above its ceiling of $ceiling and not on crates.io: raise the ceiling, or choose a version within it" ;;
    *) fail "$crate $ver is above its ceiling of $ceiling, and crates.io could not say whether it has it (HTTP ${code:-none})" ;;
  esac
done
exit "$failed"
