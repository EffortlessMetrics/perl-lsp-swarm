#!/usr/bin/env bash
# Custom Actions shell for command-only fixtures. Each step gets a clean
# single-revision checkout, Git configuration, home and temporary directory.
set -euo pipefail
script="$(realpath -- "$1")"
source_root="$(git rev-parse --show-toplevel)"
objects="$(git rev-parse --path-format=absolute --git-path objects)"
[[ "$GITHUB_SHA" =~ ^[0-9a-f]{40}$ && "$(git rev-parse HEAD)" == "$GITHUB_SHA" ]]

fixture="$(mktemp -d "$RUNNER_TEMP/gate-self-test.XXXXXXXX")"
trap 'rm -rf -- "$fixture"' EXIT
mkdir "$fixture/home" "$fixture/tmp"
git init --quiet "$fixture/checkout"
cd "$fixture/checkout"
# Reuse the checkout's Git objects without sharing its index, refs or hooks.
printf '%s\n' "$objects" > .git/objects/info/alternates
printf '%s\n' "$GITHUB_SHA" > .git/shallow
git -c core.hooksPath=/dev/null checkout --quiet --detach "$GITHUB_SHA"

# Do not hand suite commands Actions output/path/environment files or credentials.
env -i PATH="$PATH" LANG="${LANG:-C.UTF-8}" HOME="$fixture/home" TMPDIR="$fixture/tmp" \
  CI=true GITHUB_ACTIONS=true GITHUB_WORKSPACE="$PWD" \
  bash --noprofile --norc -e -o pipefail "$script"

if [[ "$GITHUB_EVENT_NAME" == merge_group ]]; then
  python3 -IB "$source_root/scripts/ci/self_test_group_receipt.py"
fi
