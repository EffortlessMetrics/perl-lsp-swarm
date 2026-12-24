# Merge-ready receipt protocol

> **Queue cutover (#19326).** The [target policy](../../.ci/policies/required-checks.toml)
> names `Perl LSP CI Result` for compiler-free admission and native merge
> group qualification. Older context lists below describe the previous
> configuration. Read the live rules before relying on the replacement.
> Full RIPR is a weekly campaign under #16126. A green merge does not
> certify a clean analysis.


`merge-ready` is bound to a receipt for an exact PR head, exact base lineage, and exact gate graph version.

## October 21 queue transition

The selected future integration route is documented in
[native queue cutover](native-queue-cutover.md). Queue ruleset 17372329 was
observed disabled on October 21; this document and its existing commands do
not activate it. The sections below describe current receipt semantics and
installed behavior, not proof that queue-only qualification is deployed.

All five required contexts need a valid G producer before activation. In
particular, #18255 owns the title-metadata gap. Preserve the current protected
route until #10065 qualifies and reads back the coordinated replacement;
never change protected PR success to cheap admission while direct landing
can consume it. The existing subject classes below remain authoritative.

## Receipt

Receipt JSON uses `.ci/receipts/schemas/merge-readiness.schema.json` and includes:

- `check`: `merge-readiness`
- `schema_version`
- `event`
- `pr`
- `head_sha`
- `base_sha`
- `gate_graph_version`
- `required_checks`
- `review_evidence`
- `blocker_labels_absent`
- `verdict`
- `expires_when`

## Required checks source

This repository's `main` branch is gated by GitHub enforcement mechanisms,
and a merge is blocked by their union. Conventional required checks are
read from `.ci/policies/required-checks.toml` first.

The target ledger marks only `Perl LSP CI Result` as required. Check
`GET /repos/{owner}/{repo}/rules/branches/main` and
`GET /repos/{owner}/{repo}/branches/main/protection` for the effective rules.
Confirm the GitHub Actions app binding, a current PR admission and an
accepted group result for the actual queue members. Treat any discrepancy
between the live union and the ledger as `NOT_PROVEN`. See the
[activation checklist](merge-queue-activation.md) for recovery.

`Codecov / Patch 95` is the repo-owned advisory coverage job. `codecov/patch`
is the external Codecov status context posted after Codecov processes an
explicit coverage upload. Both are advisory and must not block normal PR or
merge-queue flow.

### Historical main-red refusal (#16196)

The previous Rust Small result consulted legacy CI shard state on main.
Those producers now require explicit diagnostic requests. The protected
native result never depends on a replacement build of the landed main tree.
Do not copy a main check to a PR or group to recover a missing verdict.

## Required-check registration recovery (#16469)

GitHub can refuse merge with `checks are expected` after every required
context already shows green on the current head. That is a registration
evaluation problem, not a missing red check, and it is distinct from
[#14612](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/14612)
(a required producer never reported on the head).

Historical PRs #16106 and #16095 were recovered with empty commits after the
2026-09-24 sweep. GitHub no longer retains the exact pre-registration
check-suite payload for those heads; this detector classifies current
observations instead of reconstructing that lost state.

Compare required `(name, app_id)` identities from
`.ci/policies/required-checks.toml` (or the live ruleset) against check-runs
on the classified subject SHA (`evaluated_sha`, defaulting to the PR head).
A same-name run from another app does not satisfy the bound GitHub Actions
integration. GitHub evaluates the test merge commit when that commit has
checks; `COMPLETE_GREEN` is a subject-observation verdict unless
`merge_commit_sha` matches the classified SHA.

GitHub-accepted required-check conclusions are `success`, `skipped`, and
`neutral`. A job skipped by a conditional reports a check-run and does not
block merge. A **workflow** skipped by path/branch/message filters emits no
check-run and leaves the name Pending (#14612).

```bash
python3 scripts/ci/detect_required_check_registration.py --fixture <observation.json>
python3 scripts/ci/detect_required_check_registration.py --policy .ci/policies/required-checks.toml
```

| Verdict | Meaning | Recovery |
| --- | --- | --- |
| `COMPLETE_GREEN` | Bound-app required names have a GitHub-accepted conclusion (`success`, `skipped`, or `neutral`) on the classified SHA; merge evaluation is not expecting checks. `product_not_run` names skipped jobs. This is not a protected merge verdict unless `merge_commit_sha` matches that SHA | None |
| `REQUIRED_ABSENT` | A required `(name, app_id)` has no check-run on any SHA (workflow-level silence, #14612) | Never treat absence as success. Manual dispatch does not satisfy a PR ruleset. Ordinary PR/push CI and empty commits are not authorized while #17900/#17903 G-only is inactive; recovery is `NOT_PROVEN` until that producer is live |
| `REQUIRED_OTHER_SHA` | The name exists only on another SHA | Same authorization boundary as absence; do not dispatch against the PR head |
| `EXPECTED_STALE` | All required names are GitHub-accepted on the classified SHA, and GitHub still expects checks (#16469) | Rerequest an existing suite produced by an admissible event (`POST /repos/{owner}/{repo}/check-suites/{id}/rerequest`). If no such suite exists, recovery is `NOT_PROVEN` until #17900/#17903. Do not dispatch, empty-commit, or start ordinary PR/push CI |
| `NOT_PROVEN` | Missing evidence, incomplete app identity, a conflicted tree, empty merge evaluation, a merge-commit SHA that differs from the classified subject, or a blocked merge without an expected-checks signal | Do not infer a GitHub defect from the merge error alone |

Two required jobs remain `applicability = "conditional"` on purpose
(`check-all-targets` and `conflict-markers`): they skip drafts and superseded
push SHAs. Converting them to always-or-scoped-noop is a separate `ci.yml`
change and is not mixed into this diagnostic.

## Draft pull requests

Drafts receive compiler-free configuration, conflict and formatting feedback
on the exact event subject. Marking a PR ready for review refreshes native
admission. Full product proof belongs to a real merge group. Do not emit a
merge-ready receipt for a draft or treat a skipped result as verification.

## Gate graph versioning

`gate_graph_version` is a deterministic hash over:

- `.ci/policies/required-checks.toml`
- `.ci/policies/**`
- `.ci/gates.d/**` (when present)
- required-style workflow files under `.github/workflows/**`

Inputs are normalized for line endings and sorted to exclude nondeterministic ordering.

## xtask commands

```bash
cargo xtask merge-ready emit --pr <N> --receipt target/receipts/merge-readiness.json
cargo xtask merge-ready verify --pr <N>
cargo xtask merge-ready verify --fixture xtask/tests/fixtures/merge-ready/valid.json
```

There is no `merge-ready reconcile` command. Readiness is a receipt and live
GitHub fact, not a lifecycle-label projection.

Verification statuses:

- `valid`
- `stale_head`
- `stale_base`
- `stale_gate_graph`
- `blocked`
- `missing`
- `not_proven` (the receipt itself records an instrument-incomplete verdict;
  this is non-ready, not an unknown success)

## Fan-in subject binding (#15343)

The fan-in snapshot (schema version 2) requires every `RequiredCheckEvidence`
row to declare its subject class:

- `candidate_head` — evaluated against the raw PR head only. This is
  candidate evidence. It is acceptable only while the snapshot declares no
  merge group; a raw-head result can never satisfy a declared
  merge-group integration subject.
- `pull_request_integration` — evaluated against the exact base + head
  integration tree. The row records its `base_sha` and is stale the moment
  the snapshot's current base differs, so advancing `main` (B → B2)
  invalidates the old B+H proof even when the head and results are unchanged.
- `merge_group` — evaluated against a queue-generated integration subject.
  The row records its `merge_group_sha` and is stale unless it binds the
  snapshot's current merge group.

A row whose declared subject does not match the snapshot's current subject is
a blocking `STALE` finding, never merge authorization. Snapshot rows without
a subject (schema version 1) fail deserialization: old head-only snapshots
cannot re-enter admission.

## Current operation

Use `merge-ready emit`/`verify` for receipt validation and the protected
GitHub preflight for the live candidate, review, required-check, and
mergeability snapshot. There is no apply-mode reconciler: operators do not
repair readiness through lifecycle labels.

See also: [Merge-train protocol](./merge-train-protocol.md).
