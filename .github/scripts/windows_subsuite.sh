#!/usr/bin/env bash
# The Windows subsuite: the tests, Clippy and the formatting check of the
# default members that build on Windows. Production runs on Unix and CI on
# Linux; this keeps development on Windows checked.
#
#   windows_subsuite.sh [cargo args…]   `cargo test --no-fail-fast`, `cargo clippy --all-targets
#                                       -- -D warnings` and `cargo fmt --check` over the subsuite;
#                                       the args (`--release`, say) go to test and Clippy.
#                                       Every step runs; exit 1 if any failed
#   windows_subsuite.sh --list          the subsuite's packages, one per line
#
# A test of the subsuite that needs Unix stays in it, ignored on Windows by a
# `cfg_attr` gate that names why. Runs anywhere Bash, cargo and Python 3 run.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

# The default members the subsuite leaves out, each with why. A member that
# depends on one of them fails to build on Windows: add it here too.
UNIX_ONLY=(
  arora-registry-remote     # links semio-client, whose login prompt hides input with termios
  arora-module-cli          # depends on arora-registry-remote
  arora-cli                 # depends on arora-registry-remote
  arora-integration-tests   # its build runs the arora-cli binary
)

python=
for candidate in python3 python; do
  if "$candidate" -c '' 2>/dev/null; then python=$candidate; break; fi
done
[[ -n $python ]] || { echo "windows_subsuite.sh needs Python 3" >&2; exit 1; }

# The default members, less UNIX_ONLY; an entry naming no default member
# fails, so the list cannot outlive what it describes. The program comes on
# stdin: a Windows launcher shim can split a multi-line `-c` argument.
packages=$("$python" - "${UNIX_ONLY[@]}" <<'EOF'
import json, subprocess, sys
metadata = subprocess.run(
    ["cargo", "metadata", "--no-deps", "--format-version", "1"],
    check=True, capture_output=True, text=True, encoding="utf-8",
).stdout
meta = json.loads(metadata)
names = {package["id"]: package["name"] for package in meta["packages"]}
default = [names[id] for id in meta["workspace_default_members"]]
unix_only = sys.argv[1:]
unknown = [name for name in unix_only if name not in default]
if unknown:
    sys.exit("UNIX_ONLY names no default member: " + " ".join(unknown))
print("\n".join(name for name in default if name not in unix_only))
EOF
)
packages=${packages//$'\r'/}   # Python on Windows ends its lines with CRLF

if [[ ${1:-} == --list ]]; then
  echo "$packages"
  exit 0
fi

selection=()
while read -r package; do selection+=(-p "$package"); done <<<"$packages"

failed=()
step() {
  echo "== $1" >&2
  shift
  "$@" || failed+=("$1 $2")
}
step "tests" cargo test --no-fail-fast "$@" "${selection[@]}"
# Clippy also runs the build scripts that write the generated sources
# `cargo fmt --check` resolves.
step "Clippy" cargo clippy "$@" "${selection[@]}" --all-targets -- -D warnings
step "formatting" cargo fmt --check "${selection[@]}"

if ((${#failed[@]})); then
  echo "windows_subsuite.sh: failed: ${failed[*]}" >&2
  exit 1
fi
