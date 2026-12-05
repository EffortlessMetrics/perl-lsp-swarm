# Recover native queue qualification

Open each rollback as a new protected PR. Record the current protected main commit B, the reviewed candidate H and the generated preview P. Verify P has the ordered parents B then H. Stop and rebind if either tip, the generated preview, the relevant protected rules or the changed workflow sources move.

## Withdraw the stage-two observation

Use this route while the original five checks independently protect the PR and its native group. If a shadow identity has since become required or replaced any of those five, first confirm independent protection and qualifying evidence on both phases under the intended rules. Removing its only producer while it is required can strand the inverse.

On a fresh branch from B, restore only the stage-two changes. For the original rollout, the PR title workflow, its direct JS fixture and the gate registry validator differ from the published product commit `bd06523aef1618fc900fecca3d52bee740c40dc1` only by the shadow alias. Review the three-file diff against that commit and restore its bytes only where that observation remains true. Remove the four files introduced exclusively for the shadow publisher and its documentation.

| Restore the prior shadow-free sources | Remove the shadow-only sources |
| --- | --- |
| `.github/workflows/pr-title-admission.yml` | `.github/workflows/queue-phase-shadow.yml` |
| `scripts/ci/test_pr_title_admission.js` | `scripts/ci/queue_phase_shadow.py` |
| `scripts/ci/validate_gate_enforcement_contract.py` | `scripts/ci/test_queue_phase_shadow.py` |
| | `docs/ci/queue-phase-shadow.md` |

If any file has accrued other changes, reverse just the shadow hunks on that B. Preserve the recurring protected-base verifier, exact PR workers, native group producers and all other product changes. The inverse itself still needs the title, four real paid PR checks and a genuine native group. Protected default-branch completion publishers may still run for this last group while the stage-two tree is installed.

## Restore full legacy PR CI on deliberate opt-in

Use the source patch shipped beside this procedure on a new clean branch from the installed stage-one B. It is a patch to the CI workflow, its direct native/PR regression tests and the existing workflow-trigger source digest. Keeping this file in the repository has no workflow subscription.

Check the three preimage blob IDs at B. They bind the patch to file contents and survive a protected squash. A different blob needs a fresh comparison and review. The rest of main can move independently.

```sh
set -eu
test "$(git rev-parse HEAD)" = "$B"
test -z "$(git status --porcelain)"
test "$(git rev-parse "$B:.github/workflows/ci.yml")" = 293d72a0ff8052aa36370ed91490e908550cec17
test "$(git rev-parse "$B:scripts/ci/test_native_ci_group.py")" = a3666e1772cc486667b2e57ec40b2c848bde9c6d
test "$(git rev-parse "$B:xtask/src/tasks/workflow_trigger_lint.rs")" = 2a20b7d08b88896f0a68b07693090ad890b5b6ff
git apply --check --index docs/ci/rollback/legacy-pr-qualification.patch
git apply --index docs/ci/rollback/legacy-pr-qualification.patch
git diff --cached --stat
```

The patch restores the incumbent platform resolver, scoped Windows smoke, repository contract, public API and semver checks, PR smoke, independent PR-fast worker, eight merge-gate shards, CI Gate reducer, UX tests, memory smoke and formatter to the paid PR lane. Their original commands and the independent Rust and RIPR producers stay in place. Both facade checks run on every approved legacy preview. The existing compile verdict additionally requires every restored substantive worker to succeed and the Windows verdict to agree with the scope. The CI Gate reducer consumes the compile result. The three Codecov upload steps explicitly exclude pull requests. Native G keeps its original commands and verdicts. Its compile worker may wait for the legacy CI dependencies shared with the PR route.

Ordinary Draft, synchronize and Ready continue to select zero product PR jobs. The read-only `queue-admission` label supplies the current title. A fresh `boot-<40-hex P>-<4-hex nonce>` from an authorized maintainer supplies the paid checks on that preview following exact live B/H/P and branch verification. Missing authorization fails the three initial verifier jobs before product workers start. Keep native coverage for the remaining advisory workflows. Reverting the repository wholesale to historical stock would also restore its ordinary PR triggers.

## Verify before funding

Run the installed baseline scanner against the proposed tree before refreshing the candidate baseline. Preserve the finding fingerprints and control-file hashes. Investigate any new finding. Generate and verify the new baseline and cache inventory with the repository tools. Run Cargo through the project's normal admission procedure. Deferred or refused canonical execution leaves qualification pending.

```sh
python3 scripts/ci/workflow_security_ratchet.py check --root . --baseline .ci/workflow-security-baseline.json
python3 scripts/ci/workflow_security_ratchet.py baseline --root . --output .ci/workflow-security-baseline.json
python3 scripts/ci/workflow_security_ratchet.py validate-baseline --root . --baseline .ci/workflow-security-baseline.json
bash scripts/cargo-admitted --preflight run --locked --package xtask -- ci-cache-inventory
bash scripts/cargo-admitted run --locked --package xtask -- ci-cache-inventory
bash scripts/cargo-admitted --preflight run --locked --package xtask -- ci-cache-inventory --check
bash scripts/cargo-admitted run --locked --package xtask -- ci-cache-inventory --check
python3 scripts/ci/validate_gate_enforcement_contract.py --root .
python3 -m unittest scripts.ci.test_pr_admission_policy_source scripts.ci.test_verify_bootstrap_pr scripts.ci.test_native_ci_group scripts.ci.test_routed_group_proof
node --test scripts/ci/test_pr_title_admission.js scripts/ci/test_merge_group_title_workflow.js
```

Review the generated changes, run the actual compile/required-merge-surface commands under normal admission, and reprice the new PR, singleton G and landing from the final tree. Apply labels only after exact review and funding. The legacy PR route alone selected 28 GitHub-hosted jobs on the tested change and 29 on a Windows seam, with configured deadlines totaling 897 and 942 minutes respectively. Title, passive metadata, group, landing, retries and any future changes are additional. If B/H/P or authorization changes, stop, remove the PR from the queue if necessary, cancel matching in-flight runs and rebind before a different attempt.
