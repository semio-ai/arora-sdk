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

title="Suite · $REQUEST"

# The dispatch itself probes the branch: the endpoint refuses with "No ref
# found" when the fixtures repository lacks it, so the app needs no read access
# to the repository's contents, which hold the robots' data. It is called
# directly because `gh workflow run` can read the workflow file through the
# contents API first. Any other refusal is a real failure and stops the job
# rather than falling back to another branch.
branch=
for candidate in "$HEAD_REF" "$BASE_REF" main; do
  [[ -n $candidate ]] || continue
  if err=$(gh api -X POST "repos/$fixtures/actions/workflows/suite.yml/dispatches" \
    -f ref="$candidate" -f "inputs[arora-ref]=$ARORA_REF" -f "inputs[request]=$REQUEST" 2>&1); then
    branch=$candidate
    break
  fi
  if [[ $err != *"No ref found"* ]]; then
    echo "::error::Dispatching the suite on '$candidate' failed: $err"
    exit 1
  fi
done
if [[ -z $branch ]]; then
  echo "::error::arora-robot-fixtures has none of the branches '$HEAD_REF', '$BASE_REF', main"
  exit 1
fi
echo "Fixtures at $branch, arora-sdk at $ARORA_REF"

# A dispatch returns no run id: the run is found by the name it was given.
run=
for _ in $(seq 30); do
  run=$(gh run list -R "$fixtures" --workflow suite.yml --event workflow_dispatch --limit 100 \
    --json databaseId,displayTitle --jq "map(select(.displayTitle == \"$title\"))[0].databaseId // empty") || run=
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
# when an API call fails. The app's token lasts 60 minutes, after which every
# call fails and an unbounded poll would spin to the job's timeout with no
# verdict: stop at 55 minutes from the script's start and name the run.
deadline=3300
give_up() {
  echo "::error::No verdict from the robot suite run $url within $((deadline / 60)) minutes of the job's start (the app's token expires after 60); see the run for its outcome"
  exit 1
}
while [[ $(gh run view "$run" -R "$fixtures" --json status --jq .status 2>/dev/null) != completed ]]; do
  (( SECONDS < deadline )) || give_up
  sleep 30
done
conclusion=
until [[ -n $conclusion ]]; do
  conclusion=$(gh run view "$run" -R "$fixtures" --json conclusion --jq .conclusion) || conclusion=
  [[ -n $conclusion ]] && break
  (( SECONDS < deadline )) || give_up
  sleep 10
done
echo "Verdict: $conclusion"
if [[ $conclusion != success ]]; then
  echo "::error::The robot suite run $url ended in $conclusion"
  exit 1
fi
