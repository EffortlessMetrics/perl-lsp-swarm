#!/usr/bin/env bash
# Run the bootstrap PR's six auxiliary jobs in its required Compile check.
set -euo pipefail

refuse() {
  echo "::error::$*" >&2
  exit 1
}

[[ $# == 3 ]] || refuse "Expected protected base, head and native PR preview SHAs"
base=$1
head=$2
preview=$3
for oid in "$base" "$head" "$preview"; do
  [[ "$oid" =~ ^[0-9a-f]{40}$ && ! "$oid" =~ ^0{40}$ ]] || refuse "Invalid commit identity"
done
[[ "$(git rev-parse HEAD)" == "$preview" ]] || refuse "Checkout differs from the PR preview"
[[ "$(git rev-parse --is-shallow-repository)" == false ]] || refuse "Authority tests require full history"
[[ "$(git rev-parse --verify refs/remotes/origin/main)" == "$base" ]] || refuse "Authority history differs from protected base"
[[ "$(git rev-list --parents --max-count=1 "$preview")" == "$preview $base $head" ]] ||
  refuse "Preview does not join this exact base and head"
git merge-base --is-ancestor "$base" "$head" || refuse "Head is behind the protected base"
preview_tree=$(git rev-parse --verify "$preview^{tree}")
head_tree=$(git rev-parse --verify "$head^{tree}")
[[ "$preview_tree" == "$head_tree" ]] ||
  refuse "Preview tree differs from candidate head"
status=$(git status --porcelain --untracked-files=all)
[[ -z "$status" ]] || refuse "Preview checkout is dirty"

# Keep the independent suites running after a sibling failure. The authority
# and legacy-banner jobs run the same two test modules in reverse order.
result=0
run_suite() {
  if ! "$@"; then
    printf '::error::Bootstrap contract failed: %s\n' "$*" >&2
    result=1
  fi
}

run_suite python3 -m unittest tests/test_active_authority_contract.py tests/test_writer_authority_transfer_contract.py
run_suite python3 -m unittest tests/test_agent_authority_status.py tests/test_legacy_authority_banners.py
run_suite git diff --check
run_suite python3 -m unittest tests/test_reload_lifecycle_authority.py
run_suite python3 .github/actions/rust-checks/test_run_cargo.py
run_suite python3 .github/actions/upload-receipt/test_validate_paths.py
run_suite python3 .github/actions/upload-receipt/test_render_summary.py
exit "$result"
