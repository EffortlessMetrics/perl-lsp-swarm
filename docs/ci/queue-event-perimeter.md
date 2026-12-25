# Native queue event inventory

Scope covers #19326, #17903, #17485 and #16126. The
[activation checklist](merge-queue-activation.md) owns the live transaction.
The source tree describes the target. A workflow file, local test, advisory
result or green rehearsal cannot establish that GitHub accepted or landed a
protected group.

## Event budget

Counts are workflow definitions with that trigger, including filtered
definitions. These counts do not measure invocations, elapsed time or billing.

| Event | [Original definitions](https://github.com/EffortlessMetrics/perl-lsp-swarm/tree/4e96df410e251a89e995d9bb31ce02be5cc42c82/.github/workflows) | Candidate source | Effective target after the verified hold |
| --- | ---: | ---: | ---: |
| pull_request | 72 | 4 | 4 |
| pull_request_target | 6 | 1 | 0 |
| merge_group | 11 | 2 | 1 |
| push | 41 | 3 | 2 |
| workflow_run | 4 | 3 | 3 |
| schedule | 14 | 11 | 11 |
| workflow_call | 0 | 8 | 0 repository callers |
| workflow_dispatch | 83 | 97 | explicitly requested only |
| release | 4 | 4 | package managers only |
| issue_comment, pull_request_review, pull_request_review_comment | 1 each | 1 each | explicit authorized mention |
| repository_dispatch | 0 | 0 | 0 |

### Ordinary delivery

| Effective source and trigger | Operation and owner | Limit and evidence |
| --- | --- | --- |
| `native-queue.yml` on PR open, reopen, synchronize, draft transitions, edits and label changes | CI checks current member metadata, configuration, conflicts and exact-subject formatting. Group work cannot execute on a PR. | Five-minute job ceiling. Retain the event attempt and subject. |
| Same workflow on `merge_group.checks_requested` | CI plans selected control and product proof on the actual G, then rechecks eligibility. GitHub's merge queue controls landing. | Target at most 20 minutes elapsed and 20 occupied runner-minutes, recorded separately. Record the actual tree, selected work, failures and artifact identities. A timeout is a failure. |
| `authority-transfer-review.yml` on review surfaces | The exact base and head are data. The advisory evaluator comes from the protected base branch. The path list is checked against `policy/review-surfaces.toml`. | Read-only, five minutes. Current review or a typed missing/failed evidence result. |
| `workflow-security-ratchet.yml` on five control paths | The protected base SHA supplies the evaluator and baseline. Import the proposed workflow tree as data. | Read-only, five minutes. Ratchet and baseline evidence. |
| `dependency-review.yml` on manifests or review configuration | Review dependency changes against the protected base configuration. | Read-only, five minutes. Dependency delta. |
| `main-history-event.yml` on each main push | The exact pushed source supplies the history observer. Project its unchanged xtask modules outside the workspace, with only locked tooling dependencies. Classify delivered before, after and flags. | Twenty minutes. Preserve a per-event receipt or fail. No product, qualification replay or dropped observations. |
| `docs-deploy.yml` on published documentation inputs | Documentation owner validates and renders the book with mdBook, then publishes the Pages artifact. | Ten minutes per build or deployment job. No language-server build. |

PR advisory envelopes are candidate-controlled. Their read-only results do
not independently enforce admission. GitHub settings and the actual group
determine qualification. Only `native-queue.yml:result` owns
`Perl LSP CI Result` for integration 15368. A successful PR verdict cannot
be copied onto G or main. Reconcile the landed subject against the verified
candidate and its exact tree.

### First delivery and recovery

1. Read the complete classic and ruleset union, queue, billing, workflow IDs
   and active attempts. Before **any** carrier publication or synchronization,
   contain the old base-owned `non-rust-policy.yml` and
   `semantic-close-containment.yml` compilers. Record prior state and verify
   the hold through GitHub. Settle the old automatic retry, publishers and
   pending runs. A draft does not provide this isolation.
2. The preapproved non-Rust evaluator byte contract forbids changing its
   workflow during the first installation. Keep workflow 346889402
   `disabled_manually` with the exact file digest checked in the perimeter
   test. Re-read it at every cutover boundary. Any enabled state fails the
   no-compile prerequisite. The old semantic-close workflow becomes a manual
   fixture. The group uses the actual non-Rust and containment predicates
   from the protected base via `native_trusted.py` and `queue_tool_build.py`.
3. `aggregate-ci-lane-history.yml` and `post-merge-status.yml` are manual
   only. Unchanged payloads skip publication. Missing decisions, PR numbers
   or heads fail an attempted publication. Only a regeneration at the live
   tip with no status changes can close an older marked status proposal.
   The sweep rechecks ancestry and identity and leaves drafts, forks,
   unmarked or moved proposals untouched. The history snapshot keeps its
   original observations. New lanes start at policy floors with zero samples.
   Writers verify a single open same-repository proposal with the
   expected base, branch, PR number and head. They carry no Actions write
   privilege. A generated PR requires normal review and native admission.
   If an event is suppressed or awaits approval, hold the proposal. Do not
   dispatch CI, Rust Small, RIPR or the native result to replace it.
4. Verify a protected single landing, cold multi-PR group, failed required
   checks, failed-batch repair, stale-head invalidation and post-merge identity
   separately. On drift, pause admission. Restore the reviewed prior workflow
   and ruleset pair together only under the approved rollback procedure.
   Do not reactivate a blocked producer or use the old staged patches as a
   live rollback script.

### Retired automatic roots

The [original source](https://github.com/EffortlessMetrics/perl-lsp-swarm/tree/4e96df410e251a89e995d9bb31ce02be5cc42c82/.github/workflows)
records the exact old predicates, commands, action pins and effects. File
stems below resolve there and in [this tree](../../.github/workflows).
For an old PR the envelope was the proposed revision, for PR-target events
the base, for a push the pushed revision and for G its temporary commit.
Schedules and callback envelopes use the default branch. Manual callers must
select the intended revision and supply the retained inputs. Removing an
automatic trigger preserves the old implementation for diagnosis or rollback.
A historical event-specific guard may still exclude a step from manual runs.

| Retired roots | Retained owner and effect |
| --- | --- |
| ci, em-ci-routed-rust, merge-gate-target, pr-plan, pr-plan-head-name-guard | Native CI replaces PR Fast, PR Smoke, eight shards, Rust Small result mirroring and main replay. See `native_policy.py`, `queue_product.py` and #9151 for actual selection. Explicitly require missing proof to fail. Old projections and plans have no landing authority. |
| pr-title-check, merge-group-title-check, semantic-close-containment, gate-enforcement-contract | Metadata and policy owners move title, identity, containment and registration predicates into native selection. Current metadata can invalidate the same head. Old comment and label writes are outside admission. |
| ripr, ripr-infra-retry, ripr-liveness, policy-validators-nano-reaper | CI retains RIPR integration tests and weekly evidence. No scheduled stale-PR polling, automatic retries or unrelated cancellation. A missed analysis remains visible. |
| aggregate-ci-lane-history, post-merge-status, generated-status-contract, validate-ci-lane-history | CI and docs owners can explicitly regenerate reports and propose changes without starting another build. |
| workflow-policy, workflow-trigger-lint, workflow-security-ratchet-selftest, workflow-contracts-advisory, policy-validators, ci-gate-self-tests, composite-action-contracts, standalone-contract-tests, authority-transfer-graph | CI owns selected policy tests on G. Explicit diagnostics preserve broader lint, pins, schema, runner failover and negative-control batteries. |
| docs-pr-build, active-authority-contract, agent-authority-status, agent-capability-gate, agent-flow-control-plane, critic-rule-proof, emacs-train-context-contract, emacs-train-packet-contract, issue-controller-train-contract, issue-mutation-readback-contract, legacy-authority-banners, methodology-gate, worked-lane-corpus | Docs and agent owners retain the independent registry check on G. Request applicable content, doctrine and contributor proof explicitly when outside the selected set. |
| dap-editor-transport, dap-protocol-authority, dap-scorecard, lsp-318-claim-guard, reload-lifecycle-authority, ux-regression-gate | Product owners retain affected DAP and language-server contracts, extension lint, formatting, types, bundle, Node, Jest and grammar on G. Run specialist scorecards and full UX work explicitly when unselected. |
| corpus-windows-reparse-proof, sublime-dap-real-host, sublime-package-contract, sublime-real-host, vim-hermetic-host, vscode-current-source-linux-smoke, vscode-installed-first-hour-windows, vscode-prebuilt-payload-adapter, zed-integration-candidate | The native worker runs affected Linux Vim journeys and negative controls using its prepared server. Editor owners request the remaining specialized host, package, compatibility and installation proof on the matching runner. Linux qualification alone cannot certify those platforms. |
| installer-bootstrap-contract, installer-checksum-contract, installer-powershell-checksum-contract, installer-termux-contract, portable-contract-tools | Distribution owners request the platform-specific installer and portable-tool proofs. Never infer installation success from native CI. |
| changelog-advisory, content-anchored-baselines, dist-shadow, publish-dry-run, release-history, release-settings-closeout, rolling-installed-public-beta-observation, security-reconciliation | Release and security owners retain selected trust and history predicates. Dry-run, external observation and release evidence stay separate from merge qualification. |
| discover-11983-current-main, droid-review, droid-security-boundary, minimax-agent-compile-check, review-disposition-replay, review-receipt-retirement, tokmd, ub-review | Owners request applicable model, review, analysis and disposition checks explicitly. The only automatic review/comment route is the authorized human @droid mention. |

No repository job invokes another workflow through `jobs.<id>.uses`.
The eight dormant `workflow_call` bodies have no caller. Release orchestration
retains its explicit dispatches to release, publishing and package managers.
None can supply a queue result. The rehearsal adapter remains metadata-only.
Local hooks and provider commands require separate inspection under #17484
and #17073. The source inventory cannot verify installed hook configuration.

### Campaigns and callbacks

All schedules operate on the default-branch event SHA. The per-job ceilings
below apply to each matrix entry. They are not aggregate runner budgets.
CI owns failed runs and routes findings to the owners shown. If a campaign
finds a gap expected at landing, add the missing selector or regression and
verify a fresh candidate. No cadence alone justifies a replay of the ordinary
qualification.

| Workflow | UTC cadence | Distinct property or effect | Maximum minutes per selected job |
| --- | --- | --- | ---: |
| ci-nightly | Daily 03:00 | Broader mutation, coverage, stress, compatibility and performance evidence | 75 |
| ci-security | Daily 02:00 | Changed security advisories and dependency trust | 20 |
| flake-detection | Daily 04:00 | Repeated execution for intermittency | 60 |
| post-merge-corpus-ratchet | Daily 08:00 | Full corpus progress and regressions | 120 |
| perl-core-harness | Monday 05:17 | Perl core compatibility | 60 |
| perl-version-matrix | Monday 04:30 | Version-specific compatibility | 25 |
| pr-candidate-set | Monday 07:17 | Live candidate cross-reference reconciliation | 10 |
| ripr | Monday 11:23 | [Full RIPR campaign](ripr.md), reduced pre-merge detection and separate freshness report | 90 |
| vscode-managed-binary-smoke | Monday 13:00 | Managed binary installation | 15 |
| vscode-published-extension-smoke | Monday 14:00 | Published editor installation | 25 |
| triage-issues | Every 12 hours | Stale issue maintenance | 5 |

`perf-nightly-alert` consumes scheduled CI (Nightly) benchmark results in
five minutes. `badge-endpoints` consumes a successful scheduled RIPR result
for the exact SHA and attempt, with 20 minutes for payload generation and
10 for the guarded proposal. `post-publish-smoke` resolves the published
version from Publish to crates.io evidence in five minutes and runs its
separate smoke tests within 30 minutes per job. These are the only three
`workflow_run` listeners.

### Verification

Run from a clean joined candidate.

```sh
python3 -m unittest scripts.ci.test_staged_qualification_workflow_cutover scripts.ci.test_generated_pr_metadata_dispatch
python3 -m unittest scripts.ci.test_queue_tool_build scripts.ci.test_ripr_campaign
python3 scripts/ci/validate_gate_enforcement_contract.py
python3 scripts/ci/required_checks_doc_contract.py
python3 scripts/ci/ripr_campaign_status.py
```

The last command reads hosted evidence and returns 2 for unavailable or
stale results, 1 for findings and 0 for a current clean analyzed subject.
The other commands prove source structure and fixtures. They cannot prove
billing, worker availability, queue enforcement or elapsed time.
