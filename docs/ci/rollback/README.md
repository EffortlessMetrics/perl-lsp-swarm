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
test "$(git rev-parse "$B:scripts/ci/validate_gate_enforcement_contract.py")" = 9d11035bba8df258ff7274403647e48669b259a9
test "$(git rev-parse "$B:xtask/src/tasks/workflow_trigger_lint.rs")" = 673773b38ac1c078f8ac43809b75fa9a381f7c9a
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

Use the source patch shipped beside this procedure on a new clean branch from the installed stage-one B. The patch updates the CI worker selection and its formatter inventory and cache writer authority checks. The tracked cache inventory records the recovered job conditions. It binds the three paid producer files in the source seal, gate enforcement contract and trigger registry. Keeping this file in the repository has no workflow subscription.

Check the following preimage blob IDs at the installed shadow-free stage-one B. They bind the patch to file contents and survive a protected squash. A different blob needs a fresh comparison and review. The rest of main can move independently.

```sh
set -eu
test "$(git rev-parse HEAD)" = "$B"
test -z "$(git status --porcelain)"
test "$(git rev-parse "$B:.ci/ci-cache/cache-inventory.v1.json")" = 3eb16ee1053fc07be77c91556026e53caf652af7
test "$(git rev-parse "$B:.github/workflows/ci.yml")" = 8a24cb8a4699e8f51b2930e7d498754e75fb6a6e
test "$(git rev-parse "$B:.github/workflows/em-ci-routed-rust.yml")" = 15b5d7f288795ec3802fc6b25ef23dbde161e4b5
test "$(git rev-parse "$B:.github/workflows/ripr.yml")" = cdc2847776115c7640322cd0a9979c1ad6c62c4f
test "$(git rev-parse "$B:scripts/ci/hosted_formatter_producers.py")" = ba7f04a608602fc90ea6a211d886c6d2cb8b8cdc
test "$(git rev-parse "$B:scripts/ci/test_cache_writer_authority_13924.py")" = b3bd36a7405bcb98388c3f1d99c73be4d5e5e5c2
test "$(git rev-parse "$B:scripts/ci/test_hosted_formatter_producers.py")" = 6eea93ba7806c99ce5678fca8edd5211aa58781b
test "$(git rev-parse "$B:scripts/ci/validate_gate_enforcement_contract.py")" = 0fddc8aac7f4c8fdb40237be77962f9508cb6b20
test "$(git rev-parse "$B:xtask/src/tasks/workflow_trigger_lint.rs")" = d67b07bbba318e9aed9bd1deab7c0b735b501858
git apply --check --index docs/ci/rollback/legacy-pr-qualification.patch
git apply --index docs/ci/rollback/legacy-pr-qualification.patch
git diff --cached --stat
```

On a paid PR, the subject guard publishes the exact base, head, preview, run and attempt after the applicable verifier has succeeded. The incumbent worker predicates consume that receipt on each authorized PR. On the installed bridge, only the protected-base verifier supplies it. The frozen first-install check remains restricted to its reviewed installer, base, worker definitions and label occurrence.

The full paid lane runs the platform resolver, scoped Windows smoke, repository contract, public API, semver, both PR-fast jobs, eight merge-gate shards, CI Gate reducer, formatting, UX and memory smoke. Their commands, checkouts and budgets remain those of the first-install lane. The existing `First-install Rust formatting` check also runs on these paid PRs. The inventory check still verifies its exact admission condition and every canonical formatter step. The two PR-fast jobs report their own results. Compile, Conflict marker check, Rust Small and RIPR keep their own verdicts. Native merge groups and landed pushes retain their independent producers.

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

Review the generated changes, run the actual compile/required-merge-surface commands under normal admission, and reprice the new PR, singleton G and landing from the final tree. Apply labels only after exact review and funding. The legacy PR route alone selected 28 GitHub-hosted jobs on the tested change and 29 on a Windows seam, with configured deadlines totaling 897 and 942 minutes respectively. Title, passive metadata, group, landing, retries and any future changes are additional. If B/H/P or authorization changes, stop, remove the PR from the queue if necessary, cancel matching in-flight runs and rebind before a different attempt.
