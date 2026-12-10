#!/usr/bin/env bash
# Custom Actions shell for command-only fixtures. Each step gets a clean
# single-revision checkout, Git configuration, home and temporary directory.
set -euo pipefail
script="$(realpath -- "$1")"

fixture="$(mktemp -d "$RUNNER_TEMP/gate-self-test.XXXXXXXX")"
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/home" "$fixture/tmp"
clean=(env -i PATH="$PATH" LANG="${LANG:-C.UTF-8}" HOME="$fixture/home" TMPDIR="$fixture/tmp"
       GIT_CONFIG_NOSYSTEM=1 GIT_ATTR_NOSYSTEM=1)
source_root="$("${clean[@]}" git rev-parse --show-toplevel)"
objects="$("${clean[@]}" git rev-parse --path-format=absolute --git-path objects)"
[[ "$GITHUB_SHA" =~ ^[0-9a-f]{40}$ && "$("${clean[@]}" git rev-parse HEAD)" == "$GITHUB_SHA" ]]

"${clean[@]}" git init --quiet --template= "$fixture/checkout"
cd "$fixture/checkout"
# Reuse the checkout's Git objects without sharing its index, refs or hooks.
printf '%s\n' "$objects" > .git/objects/info/alternates
printf '%s\n' "$GITHUB_SHA" > .git/shallow
"${clean[@]}" git -c core.hooksPath=/dev/null checkout --quiet --detach "$GITHUB_SHA"

# Do not hand suite commands Actions output/path/environment files or credentials.
"${clean[@]}" \
  CI=true GITHUB_ACTIONS=true GITHUB_WORKSPACE="$PWD" \
  bash --noprofile --norc -e -o pipefail "$script"

if [[ "$GITHUB_EVENT_NAME" == merge_group ]]; then
  "${clean[@]}" GITHUB_EVENT_NAME="$GITHUB_EVENT_NAME" GITHUB_EVENT_PATH="$GITHUB_EVENT_PATH" \
    GITHUB_SHA="$GITHUB_SHA" GITHUB_REF="$GITHUB_REF" GITHUB_RUN_ID="$GITHUB_RUN_ID" \
    GITHUB_RUN_ATTEMPT="$GITHUB_RUN_ATTEMPT" GITHUB_OUTPUT="$GITHUB_OUTPUT" \
    python3 -IB "$source_root/scripts/ci/self_test_group_receipt.py"
fi
