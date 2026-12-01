# Native PR title admission (#18255)

The source uses one unconditional `validate-title` job on genuine
`pull_request` events. It reads metadata only, with `pull-requests: read` and
`issues: read`, and has a five-minute timeout. It does not check out repository
contents, run repository scripts, build the product, write feedback, or publish
custom check runs. The check is produced by the native Actions job.

## Predicate and freshness

The installed title predicate is preserved:

- Either the exact event actor or exact PR author `dependabot[bot]` is exempt.
  The separate G producer currently uses the author exemption only. This
  difference is retained rather than silently broadening the G policy.
- The exact `skip-title-check` label and a trimmed `v?N.N.N` release stamp are
  exemptions.
- The existing issue-reference expression chooses the first nonzero reference.
  A reference need not occur at the end of the title. An absent or inaccessible
  referenced issue remains a warning, including API failure for that advisory
  lookup. It is not proof of issue existence or relevance.
- Zero-only references such as `#0` and `#0000` pass the title-format check.
  No `needs-issue-link` label or comment is written or reconciled. The real-issue
  merge backstop in #15351 remains unresolved; the G title producer also permits
  placeholders. Neither result can be described as enforcing that backstop.

The exact event PR number, numeric/node identities, head SHA and destination
repository/base ref are required. The job fetches that PR directly, validates
its current open/unmerged state, title, author, labels, draft state, base and
head, then rereads it before success. Identity/head mismatches, missing critical
metadata, failed PR reads, or changes during the observation fail. The receipt
outputs identify PR/H, title digest and disposition; they do not create check
suite authority or integration proof.

`opened`, `edited`, `reopened`, `synchronize`, `labeled`, `unlabeled`,
`ready_for_review` and `converted_to_draft` refresh this small job. Per-PR
concurrency cancels older observations. Unrelated label changes do not alter
the predicate; changes to its exemption label do. A closing read and cancellation
are not an atomic lock through check publication or protected merge. #19326 and
#17900 retain complete actual-G membership and terminal metadata revalidation.

## Generated PRs and retired dispatch

`workflow_dispatch` is no longer an entry to the title workflow. The two
retained generated-PR callers omit only its obsolete dispatch; their other
workload dispatches and subject handling are unchanged. A PR created with
`GITHUB_TOKEN` does not automatically create the needed PR event. Its owning
publication flow must establish a genuine eligible event under accepted native
authentication and observe the required check. This change adds no credential,
reopen automation, synthetic publisher, or claim that manual green jobs satisfy
PR protection. Generated-PR and broad event routing remain with #19326/#17903.

## Source trust and installation boundary

This is a source contribution to the native cutover, not independent rollout
clearance. `pull_request` loads the PR merge workflow revision, unlike the prior
protected-base `pull_request_target` source. Read-only permissions prevent
feedback writes; they do not force a changed caller to execute this predicate
or prevent another PR-sourced job from emitting the same name. No repository
checkout is performed, but the workflow's inline JavaScript is still PR-sourced.

The December 1 readback of main ruleset `16664791` requires the five existing
contexts bound to Actions App `15368`; it has zero required approvals, no code
owner review requirement and no stale-approval dismissal. Those observed rules
do not close this source-review/provenance gap. Complete classic protection is
unavailable through the current connector. #19326/#17080 must resolve or bound
this concrete installation blocker and preserve the prior enforced path during
the transition. App identity alone is not workflow-source attestation.

Native fork/generated-auth registration, same-H title repair in the protected
merge box, queued edits after earlier green metadata, complete G membership,
protected landing and hosted elapsed/runner cost remain unproven by local
fixtures. The five-minute timeout is a bound, not a measured admission result.

## Local proof and rollback

```bash
node --test scripts/ci/test_merge_group_title_workflow.js
python3 -B -m unittest scripts.ci.test_pr_title_admission scripts.ci.test_generated_pr_metadata_dispatch scripts.ci.test_staged_qualification_workflow_cutover scripts.ci.test_request_qualification
```

The Node suite executes the actual inline PR/G scripts with synthetic API
responses and write tripwires. The Python suites parse the real event,
permission and producer records; the existing generated-dispatch owner executes
both retained caller shells with a recording `gh`, including exact subject
arguments and continuation after failures. CI self-tests register both source
proof modules and execute the Node suite directly.

The affected #17903 fixture still applies and reverses its explicit patch against
current source, preserves native PR title behavior, and refuses a mismatched
preimage. That manual-only design is a historical rehearsal, not current native
cutover proof. The existing request adapter's missing-installation refusals stay
covered. Run the request module from a clean committed tree because its exact
source diagnostic deliberately refuses tracked modifications. Native Rust source
contracts remain in `xtask/tests/merge_group_title_producer.rs` and
`xtask/tests/post_merge_status_regen_tests.rs`; no full product build is needed for
this local JavaScript/Python proof.

Rollback must restore the matched prior producer, governance and caller source
through the protected installation owner. Reintroducing the old event without
accounting for the December 2 event policy would not establish a working rollback.
No Actions execution policy or branch/ruleset setting is changed by this source.
