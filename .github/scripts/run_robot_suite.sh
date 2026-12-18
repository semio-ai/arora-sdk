#!/usr/bin/env bash
# Runs the robot suite on the staging robots for one arora-sdk commit, in the
# private arora-robot-fixtures repository, and exits with its verdict.
#
#   run_robot_suite.sh     reads ARORA_REF (the commit to test), HEAD_REF and
#                          BASE_REF (the change's branch and the branch it
#                          targets; BASE_REF is empty on a push), REQUEST (a
#                          name unique to this attempt) and GH_TOKEN (allowed
#                          to run and read arora-robot-fixtures' workflows)
#
# The fixtures are those of the first branch that exists among HEAD_REF,
# BASE_REF and main: a change that makes pending cases pass removes them from
# pending.json on a fixtures branch of its own name. It prints only the run's
# link and verdict, because a failing case's log shows a robot's data.
set -euo pipefail

fixtures=semio-ai/arora-robot-fixtures

branch=
for candidate in "$HEAD_REF" "$BASE_REF" main; do
  [[ -n $candidate ]] || continue
  if gh api "repos/$fixtures/branches/$candidate" --silent 2>/dev/null; then
    branch=$candidate
    break
  fi
done
if [[ -z $branch ]]; then
  echo "::error::arora-robot-fixtures has none of the branches '$HEAD_REF', '$BASE_REF', main"
  exit 1
fi

title="Suite · $REQUEST"
echo "Fixtures at $branch, arora-sdk at $ARORA_REF"
gh workflow run suite.yml -R "$fixtures" --ref "$branch" -f arora-ref="$ARORA_REF" -f request="$REQUEST"

# A dispatch returns no run id: the run is found by the name it was given.
run=
for _ in $(seq 30); do
  run=$(gh run list -R "$fixtures" --workflow suite.yml --event workflow_dispatch --limit 100 \
    --json databaseId,displayTitle --jq "map(select(.displayTitle == \"$title\"))[0].databaseId // empty")
  [[ -n $run ]] && break
  sleep 10
done
if [[ -z $run ]]; then
  echo "::error::No run named '$title' appeared in arora-robot-fixtures within 5 minutes"
  exit 1
fi

url="https://github.com/$fixtures/actions/runs/$run"
echo "Suite run: $url"
echo "[Robot suite run]($url) (open to members of semio-ai)" >>"$GITHUB_STEP_SUMMARY"

# Polled rather than `gh run watch`, which can return before the run ends
# when an API call fails.
while [[ $(gh run view "$run" -R "$fixtures" --json status --jq .status) != completed ]]; do
  sleep 30
done
conclusion=$(gh run view "$run" -R "$fixtures" --json conclusion --jq .conclusion)
echo "Verdict: $conclusion"
if [[ $conclusion != success ]]; then
  echo "::error::The robot suite run $url ended in $conclusion"
  exit 1
fi
