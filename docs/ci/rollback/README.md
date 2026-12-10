# Recover native queue qualification

Open each rollback as a new protected PR. Record the current protected main commit B, the reviewed candidate H and the generated preview P. Verify P has the ordered parents B then H. Stop and rebind if either tip, the generated preview, the relevant protected rules or the changed workflow sources move.

## Withdraw the stage-two observation

The December 10 readback lists four required GitHub Actions checks on main: `Compile All Targets (bit-rot guard)`, `Conflict marker check`, `Perl LSP Rust Small Result` and `ripr+ New Gap Gate`. Recheck the effective rule, issuer and independent PR and native-group producers before the rollback. If either the title or shadow has become required, stop until a separately authorized protected transition has qualifying evidence on both phases. [Effective main rules](https://api.github.com/repos/EffortlessMetrics/perl-lsp-swarm/rules/branches/main)

The shared-source patch removes the phase label, alternate job name, phase-only authority and occurrence checks. It preserves the ordinary `queue-admission` comparison of the protected base and PR preview workflow blobs, the final live PR read, the protected title verdict and branch-name advisory. Both registries pin the resulting title workflow. The withdrawal PR itself changes that workflow: the ordinary title comparison correctly refuses the different B/P blobs. The four required checks retain their independent producers. The protected completion publisher may observe this last group before withdrawal lands.

Apply the shared patch and retire the four shadow-only files on a clean branch from the installed B. Check every affected preimage before staging anything. If one has changed, review its changes and regenerate the affected patch or removal against current protected main.

```sh
set -eu
test "$(git rev-parse HEAD)" = "$B"
test -z "$(git status --porcelain)"
test "$(git rev-parse "$B:.github/workflows/pr-title-admission.yml")" = 34ba7480f1e0a7062e8139682c148a99092a9e0e
test "$(git rev-parse "$B:scripts/ci/test_pr_title_admission.js")" = 3d2977ce0616b917a53ef84b63367b8f0dc177e5
test "$(git rev-parse "$B:scripts/ci/validate_gate_enforcement_contract.py")" = 8776a789719e8fcc35ea8eb371a477fcf429ce2d
test "$(git rev-parse "$B:xtask/src/tasks/workflow_trigger_lint.rs")" = 4d375939d66acd2ffa6fe32109bbc71668f2bc4f
test "$(git rev-parse "$B:.github/workflows/queue-phase-shadow.yml")" = e7c71a9dcf726a7092d10aa0fc77fd78c7731810
test "$(git rev-parse "$B:scripts/ci/queue_phase_shadow.py")" = 4aff77c51ecffb6cc5e1b3afef4b9c470fef6597
test "$(git rev-parse "$B:scripts/ci/test_queue_phase_shadow.py")" = fa359923d218636d8ce587c34e0bdd364d55ae63
test "$(git rev-parse "$B:docs/ci/queue-phase-shadow.md")" = 3a109f1a95503f753a79f6f5a02f636f517b3ac6
git apply --check --index docs/ci/rollback/withdraw-queue-shadow.patch
git apply --index docs/ci/rollback/withdraw-queue-shadow.patch
git rm -- .github/workflows/queue-phase-shadow.yml scripts/ci/queue_phase_shadow.py \
  scripts/ci/test_queue_phase_shadow.py docs/ci/queue-phase-shadow.md
git diff --cached --stat
```

Run the title entry tests, gate enforcement contract and Rust workflow-trigger lint under normal admission. Verify the paid CI, Rust and RIPR source digests in the Rust registry against the three workflow files. The withdrawn tree retains the fresh protected-main preflight check, ordinary-title refusal when the preview consumer differs, and native group producers.

## Restore full legacy PR CI on deliberate opt-in

Use the source patch shipped beside this procedure on a new clean branch from the installed stage-one B. It is a patch to the CI workflow, its native, Codecov and merge-surface regression tests and the existing workflow-trigger source digest. Keeping this file in the repository has no workflow subscription.

Check the five preimage blob IDs at the installed shadow-free stage-one B. They bind the patch to file contents and survive a protected squash. A different blob needs a fresh comparison and review. The rest of main can move independently.

```sh
set -eu
test "$(git rev-parse HEAD)" = "$B"
test -z "$(git status --porcelain)"
test "$(git rev-parse "$B:.github/workflows/ci.yml")" = 515dd1eb50e2a6de889ebae3cea8773a05536f34
test "$(git rev-parse "$B:scripts/ci/test_native_ci_group.py")" = 3152676323edcc6922466c3c2a1bb5a5bf2312ed
test "$(git rev-parse "$B:xtask/src/tasks/workflow_trigger_lint.rs")" = bd7a1b1ca7a31964dfb40a748c6594ca2ffca9c1
test "$(git rev-parse "$B:scripts/ci/test_codecov_test_results_workflows.py")" = 7950dfa46c9da4c89639a01a3279afdcc98b84ed
test "$(git rev-parse "$B:scripts/ci/test_required_merge_surface.py")" = f1600d31307f1e57e30b6ed5800be04c198d9baa
git apply --check --index docs/ci/rollback/legacy-pr-qualification.patch
git apply --index docs/ci/rollback/legacy-pr-qualification.patch
git diff --cached --stat
```

The patch restores the incumbent platform resolver, scoped Windows smoke, repository contract, public API and semver checks, PR smoke, independent PR-fast worker, eight merge-gate shards, CI Gate reducer, UX tests, and memory smoke to the paid PR lane. Their original commands and the independent Rust and RIPR producers stay in place. A separate Legacy public API qualification worker runs the full facade command on each approved preview. The registered public API producer stays on native groups and main/master pushes. Semver also runs in full on the approved preview. The separately required Rust Small worker enforces formatting on the paid preview. The canonical formatter receipt remains on its protected native and landed routes. The incumbent platform, Windows, repository contract, PR-fast, UX and memory workers check out H. The facade, semver, shards and Compile use P. Compile requires an exact H output after the substantive step succeeds in each of the three advisory jobs (repository contract and both PR-fast workers). A missing or stale output fails the join. The existing compile verdict additionally requires every restored substantive worker to succeed and the Windows verdict to agree with the scope. The CI Gate reducer consumes the compile result. The three Codecov upload steps explicitly exclude pull requests. Native G keeps its original commands and verdicts. Its compile worker may wait for the legacy CI dependencies shared with the PR route.

Ordinary Draft, synchronize and Ready continue to select zero product PR jobs. After withdrawal lands, the optional read-only `queue-admission` label supplies the title when the protected B and preview P carry the same ordinary title workflow. A fresh `boot-<40-hex P>-<4-hex nonce>` from an authorized maintainer supplies the paid checks on that preview following exact live B/H/P and branch verification. Missing authorization fails the three initial verifier jobs before product workers start. Keep native coverage for the remaining advisory workflows. Reverting the repository wholesale to historical stock would also restore its ordinary PR triggers.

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
python3 -m unittest scripts.ci.test_pr_admission_policy_source scripts.ci.test_verify_bootstrap_pr scripts.ci.test_native_ci_group scripts.ci.test_routed_group_proof scripts.ci.test_codecov_test_results_workflows scripts.ci.test_required_merge_surface scripts.ci.test_rustfmt_required_workflow scripts.ci.test_hosted_formatter_producers
node --test scripts/ci/test_pr_title_admission.js scripts/ci/test_merge_group_title_workflow.js
```

Review the generated changes, run the actual compile/required-merge-surface commands under normal admission, and reprice the new PR, singleton G and landing from the final tree. Apply labels only after exact review and funding. The legacy PR route alone selected 27 GitHub-hosted jobs on the tested change and 28 on a Windows seam, with configured deadlines totaling 887 and 932 minutes respectively. Title, passive metadata, group, landing, retries and any future changes are additional. If B/H/P or authorization changes, stop, remove the PR from the queue if necessary, cancel matching in-flight runs and rebind before a different attempt.
