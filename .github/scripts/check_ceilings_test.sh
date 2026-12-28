#!/usr/bin/env bash
# Tests the checks release.yml runs before it publishes (check_ceilings.sh and
# check_release_tag.sh), release.yml's triggers and steps, and what
# list_modified_targets.sh selects for the checks' files.
#
#   bash .github/scripts/check_ceilings_test.sh [test ...]    every test, or those named
#
# A check runs in a throwaway repository with stand-ins for `cargo metadata`
# (the versions a test gives) and for crates.io (the versions a test says it
# has). The last two tests read this repository: release.yml as it is, and the
# selection over a copy of HEAD; the selection needs jq and cargo, as in CI.
# A test runs inside `if`, where `set -e` does not apply: each step that can fail
# returns.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"; git -C "$repo" worktree prune' EXIT

# Stand-ins, first on PATH: `cargo` prints $STUB_VERSIONS ("<crate> <version>"
# lines) as `cargo metadata` would; `curl` answers 200 for a crate and version
# listed in $STUB_PUBLISHED and 404 for any other.
mkdir -p "$scratch/bin"
cat >"$scratch/bin/cargo" <<'EOF'
#!/usr/bin/env bash
printf '{"packages":['; sep=
while read -r n v; do printf '%s{"name":"%s","version":"%s"}' "$sep" "$n" "$v"; sep=,; done <"$STUB_VERSIONS"
printf ']}\n'
EOF
cat >"$scratch/bin/curl" <<'EOF'
#!/usr/bin/env bash
for a; do [[ $a == https://crates.io/api/v1/crates/* ]] && url=$a; done
read -r crate ver <<<"$(tr / ' ' <<<"${url#https://crates.io/api/v1/crates/}")"
if grep -qx "$crate $ver" "$STUB_PUBLISHED"; then printf 200; else printf 404; fi
EOF
chmod +x "$scratch/bin/cargo" "$scratch/bin/curl"

# Runs the check in a repository whose release.yml publishes $1 (crates, space
# separated) under the ceilings $2 ("<crate> <ceiling>" lines), with the workspace
# versions $3 and the crates.io versions $4 (both "<crate> <version>" lines).
# Prints the check's output, then "exit=<status>".
check() {
  local dir; dir=$(mktemp -d -p "$scratch")
  git -C "$dir" init -q
  mkdir -p "$dir/.github/workflows"
  printf '          publishable=(%s)\n' "$1" >"$dir/.github/workflows/release.yml"
  printf '%s\n' "$2" >"$dir/.github/ceilings.txt"
  printf '%s\n' "$3" >"$dir/versions"
  printf '%s\n' "$4" >"$dir/published"
  local status=0
  (cd "$dir" && PATH="$scratch/bin:$PATH" STUB_VERSIONS="$dir/versions" STUB_PUBLISHED="$dir/published" \
    bash "$here/check_ceilings.sh") || status=$?
  echo "exit=$status"
}

# Runs check_release_tag.sh on the tag $1 in a repository with the workspace
# versions $2 ("<crate> <version>" lines), whose release.yml publishes $3 (crates,
# space separated; default, or when empty: every crate in $2) and whose crates.io has the
# versions $4 ("<crate> <version>" lines; default: none). Prints the check's
# output, then "exit=<status>".
check_tag() {
  local dir; dir=$(mktemp -d -p "$scratch")
  git -C "$dir" init -q
  mkdir -p "$dir/.github/workflows"
  printf '          publishable=(%s)\n' "${3:-$(cut -d' ' -f1 <<<"$2" | tr '\n' ' ' | sed 's/ $//')}" >"$dir/.github/workflows/release.yml"
  printf '%s\n' "$2" >"$dir/versions"
  printf '%s\n' "${4-}" >"$dir/published"
  local status=0
  (cd "$dir" && PATH="$scratch/bin:$PATH" STUB_VERSIONS="$dir/versions" STUB_PUBLISHED="$dir/published" \
    bash "$here/check_release_tag.sh" "$1") || status=$?
  echo "exit=$status"
}

# Fails, naming the output, unless it matches every pattern (grep -E).
expect() {
  local out=$1; shift
  local p; for p; do grep -Eq -- "$p" <<<"$out" || { printf 'expected /%s/ in:\n%s\n' "$p" "$out"; return 1; }; done
}

over_ceiling_fails() {
  local v
  for v in 19.0.0 19.0.0-beta.1 0.20.0 0.99.0 1.0.0; do
    expect "$(check arora 'arora 0.19' "arora $v" '')" 'exit=1' "arora $v is above its ceiling of 0.19" || return 1
  done
  expect "$(check arora-types 'arora-types 3' 'arora-types 4.0.0' '')" 'exit=1' 'arora-types 4.0.0 is above its ceiling of 3'
}

within_ceiling_passes() {
  local v
  for v in 0.19.0 0.19.0-beta.1 0.19.7 0.18.2; do
    expect "$(check arora 'arora 0.19' "arora $v" '')" 'exit=0' || return 1
  done
  expect "$(check arora-types 'arora-types 3' 'arora-types 3.2.1' '')" 'exit=0' || return 1
  expect "$(check arora 'arora 0.19' 'arora 18.0.0' 'arora 18.0.0')" 'exit=0' 'arora 18.0.0: above its ceiling of 0.19, and already on crates.io'
}

missing_ceiling_fails() {
  expect "$(check 'arora arora-web' 'arora 0.19' $'arora 0.19.0\narora-web 0.19.0' '')" 'exit=1' 'arora-web 0.19.0 has no ceiling'
}

tag_matches_arora() {
  local v
  for v in 0.19.0 0.19.0-beta.1; do
    expect "$(check_tag "v$v" "arora $v")" 'exit=0' "tag v$v names arora $v" || return 1
  done
  expect "$(check_tag v0.19.0-beta.1 'arora 0.19.0')" 'exit=1' "tag v0.19.0-beta.1 does not name arora's version 0.19.0" || return 1
  expect "$(check_tag v0.19.0 'arora 0.19.0-beta.1')" 'exit=1' || return 1
  expect "$(check_tag 0.19.0 'arora 0.19.0')" 'exit=1'
}

# A tag with a prerelease publishes no final version crates.io lacks: a beta tag
# on a tree that also carries arora-engine 8.0.0 fails, naming it, unless
# crates.io has 8.0.0 already; prerelease versions pass; a final tag is not
# looked up at all (no crates.io answer is needed for it).
prerelease_tag_publishes_no_final_version() {
  local tree=$'arora 0.19.0-beta.1\narora-engine 8.0.0\narora-web 0.19.0-beta.1'
  expect "$(check_tag v0.19.0-beta.1 "$tree")" 'exit=1' 'arora-engine 8.0.0 is a final version crates.io lacks' || return 1
  expect "$(check_tag v0.19.0-beta.1 "$tree" '' $'arora-engine 8.0.0')" 'exit=0' || return 1
  expect "$(check_tag v0.19.0-beta.1 "$tree" 'arora arora-web')" 'exit=0' "tag v0.19.0-beta.1 names arora 0.19.0-beta.1" || return 1
  expect "$(check_tag v0.19.0 $'arora 0.19.0\narora-engine 8.0.0')" 'exit=0' || return 1
  # A hyphen in build metadata is not a prerelease.
  expect "$(check_tag v0.19.0+build-1 $'arora 0.19.0+build-1\narora-engine 8.0.0')" 'exit=0' || return 1
  expect "$(check_tag v0.19.0-beta.1 $'arora 0.19.0-beta.1\narora-engine 8.0.0+build-1')" 'exit=1' 'arora-engine 8.0.0\+build-1 is a final version'
}

# release.yml's top-level `on:` block holds a push of `v*` tags and
# workflow_dispatch, and nothing else. The tag check runs on a push only, on the
# pushed tag; it and the ceiling check come before the publish step.
release_workflow() {
  local wf=$repo/.github/workflows/release.yml triggers
  triggers=$(awk '/^on:/ { on = 1; next } on && /^[^ #]/ { exit } on && NF && $1 !~ /^#/' "$wf" | tr -s ' ' | sed 's/^ //')
  [[ $triggers == $'push:\ntags: [\'v*\']\nworkflow_dispatch:' ]] ||
    { printf 'release.yml triggers on:\n%s\n' "$triggers"; return 1; }
  # The step that runs the tag check, from its `- ` line to the next step's.
  local step
  step=$(awk '/^      - / { if (s ~ /check_release_tag\.sh/) { found = 1; exit } s = "" } { s = s $0 "\n" }
    END { if (found || s ~ /check_release_tag\.sh/) printf "%s", s }' "$wf")
  expect "$step" "^ +if: github\.event_name == 'push'$" '^ +TAG: \$\{\{ github\.ref_name \}\}$' \
    'check_release_tag\.sh "\$TAG"$' || return 1
  local publish script line
  publish=$(grep -n 'cargo publish' "$wf" | head -n1 | cut -d: -f1)
  for script in check_release_tag.sh check_ceilings.sh; do
    line=$(grep -n "$script" "$wf" | head -n1 | cut -d: -f1)
    [[ -n $line && -n $publish ]] && ((line < publish)) ||
      { echo "release.yml runs $script at line ${line:-none}, cargo publish at ${publish:-none}"; return 1; }
  done
}

# A commit on a copy of HEAD that changes only the ceiling files and the tag
# check selects no member, as checked by this checkout's list_modified_targets.sh.
# The copy's Cargo.lock is refreshed first, in the parent commit: the selection
# runs `cargo metadata`, which rewrites a lock that is out of step with the
# manifests, and that rewrite would otherwise select members.
ceiling_files_select_nothing() {
  local wt=$scratch/wt
  git -C "$repo" worktree add -q --detach "$wt" HEAD || return 1
  # A commit object made directly, so no identity or hook of this machine is involved.
  commit() {
    GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid GIT_COMMITTER_NAME=test \
      GIT_COMMITTER_EMAIL=test@example.invalid git -C "$wt" commit-tree "$(git -C "$wt" write-tree)" -p HEAD -m "$1"
  }
  (cd "$wt" && cargo metadata --format-version 1 --all-features >/dev/null) || return 1
  git -C "$wt" add Cargo.lock || return 1
  local base; base=$(commit 'Refresh Cargo.lock') && git -C "$wt" switch -q --detach "$base" || return 1
  local f; for f in .github/ceilings.txt .github/scripts/check_ceilings.sh .github/scripts/check_ceilings_test.sh \
    .github/scripts/check_release_tag.sh; do
    echo '# a change' >>"$wt/$f" && git -C "$wt" add "$f" || return 1
  done
  local c; c=$(commit 'Change the release checks') && git -C "$wt" switch -q --detach "$c" || return 1
  local out status=0
  out=$(cd "$wt" && bash "$here/list_modified_targets.sh" HEAD~1 2>&1) || status=$?
  git -C "$repo" worktree remove --force "$wt"
  expect "$out" '^any=false$' || return 1
  ((status == 0)) || { echo "list_modified_targets.sh exited $status"; return 1; }
}

tests=(over_ceiling_fails within_ceiling_passes missing_ceiling_fails tag_matches_arora prerelease_tag_publishes_no_final_version release_workflow ceiling_files_select_nothing)
(($#)) && tests=("$@")
failed=0
for t in "${tests[@]}"; do
  if out=$("$t" 2>&1); then echo "ok   $t"; else echo "FAIL $t"; sed 's/^/     /' <<<"$out"; failed=1; fi
done
exit "$failed"
