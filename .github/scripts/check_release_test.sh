#!/usr/bin/env bash
# Tests the release checks: check_release_tag.sh, which release.yml runs on a
# pushed tag, and check_zero_x.sh, which the `versions` job of continuous.yml
# runs on every pull request; release.yml's triggers and steps; and what
# list_modified_targets.sh selects for the checks' files.
#
#   bash .github/scripts/check_release_test.sh [test ...]    every test, or those named
#
# A check runs in a throwaway repository with stand-ins for `cargo metadata`
# (the versions a test gives) and for crates.io (the versions a test says it
# has). The last two tests read this repository: release.yml as it is, and the
# selection over a copy of HEAD; the selection needs jq and cargo, and access to
# the workspace's git dependencies, as in CI.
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

# Runs the script $1 with the arguments after $3 in a repository with the
# workspace versions $2 and the crates.io versions $3 (both "<crate> <version>"
# lines). Prints the script's output, then "exit=<status>".
run() {
  local script=$1 versions=$2 published=$3; shift 3
  local dir; dir=$(mktemp -d -p "$scratch")
  git -C "$dir" init -q
  printf '%s\n' "$versions" >"$dir/versions"
  printf '%s\n' "$published" >"$dir/published"
  local status=0
  (cd "$dir" && PATH="$scratch/bin:$PATH" STUB_VERSIONS="$dir/versions" STUB_PUBLISHED="$dir/published" \
    bash "$here/$script" "$@") || status=$?
  echo "exit=$status"
}

# The tag check on the tag $1 with arora at $2.
check_tag() { run check_release_tag.sh "arora $2" '' "$1"; }

# The 0.x check with the workspace versions $1 and the crates.io versions $2.
check_zero_x() { run check_zero_x.sh "$1" "${2-}"; }

# Fails, naming the output, unless it matches every pattern (grep -E).
expect() {
  local out=$1; shift
  local p; for p; do grep -Eq -- "$p" <<<"$out" || { printf 'expected /%s/ in:\n%s\n' "$p" "$out"; return 1; }; done
}

tag_matches_arora() {
  expect "$(check_tag v0.19.0 0.19.0)" 'exit=0' 'tag v0.19.0 names arora 0.19.0' || return 1
  local t
  for t in v0.19.0-beta.1 0.19.0; do
    expect "$(check_tag "$t" 0.19.0)" 'exit=1' "tag $t does not name arora's version 0.19.0" || return 1
  done
  expect "$(check_tag v0.19.0-beta.1 0.19.0-beta.1)" 'exit=0' 'tag v0.19.0-beta.1 names arora 0.19.0-beta.1' || return 1
  expect "$(check_tag v0.19.0 0.19.0-beta.1)" 'exit=1' "tag v0.19.0 does not name arora's version 0.19.0-beta.1"
}

zero_x_fails_at_one() {
  local c v
  for c in arora arora-web; do
    for v in 1.0.0 19.0.0; do
      local tree=$'arora 0.19.0\narora-web 0.19.0'
      tree=$(sed "s/^$c .*/$c $v/" <<<"$tree")
      expect "$(check_zero_x "$tree")" 'exit=1' "$c $v is at 1.0.0 or above and not on crates.io" || return 1
    done
  done
}

zero_x_passes_below_one() {
  local v
  for v in 0.19.0 0.19.0-beta.1 0.18.2; do
    expect "$(check_zero_x "arora $v"$'\n'"arora-web $v")" 'exit=0' "arora $v: below 1.0.0" "arora-web $v: below 1.0.0" || return 1
  done
  expect "$(check_zero_x $'arora 18.0.0\narora-web 0.19.0' 'arora 18.0.0')" 'exit=0' \
    'arora 18.0.0: at 1.0.0 or above, and already on crates.io'
}

# release.yml's top-level `on:` block holds a push of `v*` tags and
# workflow_dispatch, and nothing else. The tag check runs on a push only, on the
# pushed tag, before the publish step.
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
  local publish line
  publish=$(grep -n 'cargo publish' "$wf" | head -n1 | cut -d: -f1)
  line=$(grep -n 'check_release_tag.sh' "$wf" | head -n1 | cut -d: -f1)
  [[ -n $line && -n $publish ]] && ((line < publish)) ||
    { echo "release.yml runs check_release_tag.sh at line ${line:-none}, cargo publish at ${publish:-none}"; return 1; }
}

# A commit on a copy of HEAD that changes only the release checks and their
# tests selects no member, as checked by this checkout's list_modified_targets.sh.
# The copy's Cargo.lock is refreshed first, in the parent commit: the selection
# runs `cargo metadata`, which rewrites a lock that is out of step with the
# manifests, and that rewrite would otherwise select members.
scripts_select_nothing() {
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
  local f; for f in .github/scripts/check_release_tag.sh .github/scripts/check_zero_x.sh .github/scripts/check_release_test.sh; do
    echo '# a change' >>"$wt/$f" && git -C "$wt" add "$f" || return 1
  done
  local c; c=$(commit 'Change the release checks') && git -C "$wt" switch -q --detach "$c" || return 1
  local out status=0
  out=$(cd "$wt" && bash "$here/list_modified_targets.sh" HEAD~1 2>&1) || status=$?
  git -C "$repo" worktree remove --force "$wt"
  expect "$out" '^any=false$' || return 1
  ((status == 0)) || { echo "list_modified_targets.sh exited $status"; return 1; }
}

tests=(tag_matches_arora zero_x_fails_at_one zero_x_passes_below_one release_workflow scripts_select_nothing)
(($#)) && tests=("$@")
failed=0
for t in "${tests[@]}"; do
  if out=$("$t" 2>&1); then echo "ok   $t"; else echo "FAIL $t"; sed 's/^/     /' <<<"$out"; failed=1; fi
done
exit "$failed"
