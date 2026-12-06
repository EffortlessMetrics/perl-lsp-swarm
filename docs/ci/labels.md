# CI Labels

Label vocabulary for routing and budget acknowledgement. Labels are advisory until the
PR Plan workflow lands (PR 04) and budget guard is active (PR 13). Naming aligns with
existing `ci:*` labels already used in some workflows.

> Companion: [cost-and-verification-policy.md](cost-and-verification-policy.md),
> [lem-budgeting.md](lem-budgeting.md).

---

## Budget labels

| Label | Meaning |
|---|---|
| `full-ci` | Run broad validation beyond the ordinary PR gate. Implies budget acknowledgement. |
| `ci-budget-ack` | Acknowledge an elevated CI spend (35–125 LEM band). |
| `ci-budget-override` | Override the hard 125 LEM ceiling. Use sparingly; always state reason in PR body. |

## Native queue qualification on main

Apply `queue-admission` to a non-draft, same-repository PR to request the
read-only title and current-head check. The other four required checks use
their original GitHub-hosted workers on the current PR merge preview. This
applies to a later change or rollback PR as well. After a separate budget
decision, a maintainer can request these checks
with a single-use `boot-<40-character-preview-SHA>-<4-hex-digit-nonce>`
label. Removing the label withdraws that request. After a failed or cancelled PR
attempt, remove the previous boot label first. Recheck the current protected
base, PR head and merge preview. After a fresh budget decision, apply exactly
one boot label for that preview with an unused nonce. This creates a new
first-attempt workflow run. Reapplying a removed label or rerunning a previous
run cannot authorize the workers.

Each check reads its verifier from the exact protected main commit that forms
the first parent of the preview. Moving main, the source branch, or the
preview invalidates the request. Stock main lacks this verifier. Only #19705
on `ci/19326-native-qualification-source` can install it from stock, using
the immutable verifier at `0a18388ccb567da90bac3004c52aff1153a0d204`.

On a native merge group, use **Re-run all jobs** only if a fresh full attempt
fits the approved budget. The result verifies the group SHA, run and attempt
for every selected proof. Re-running only failed jobs can retain receipts
from the previous attempt and will fail qualification.

## Lane-trigger labels

| Label | Meaning |
|---|---|
| `ripr` | Force `ripr` static exposure analysis. |
| `ripr-waive` | Acknowledge a `ripr` advisory finding (only after PR 18). |
| `ci:mutation` / `mutation` | Run runtime mutation testing. |
| `ci:perl-matrix` | Run Perl version matrix lane. |
| `ci:vscode-matrix` | Run VS Code OS matrix smoke. |
| `ci:memory` | Run memory plateau workload. |
| `ci:bench` / `ci:real-repo-latency` | Run real-repo latency / bench lanes. |
| `ci:parser` | Force parser-related lanes. |
| `ci:ux` | Force UX regression lane. |
| `ci:dap` | Force DAP regression lanes. |
| `ci:public-api` | Run the public API baseline ratchet and fail-closed regression fixture (20-minute timeout). |
| `ci:security` / `security-audit` | Force audit / deny / Trivy lane. |
| `release-check` | Run release/package dry-run lanes. |

Label-triggered lanes use GitHub's repository label-write permission as the
authorization boundary. On PRs targeting `main`, the nightly, tokmd and Perl version matrix
workflows start their optional work when a maintainer applies its matching label to a
non-draft PR. To request the same lane on an updated head, remove and reapply its label.
Adding `queue-admission` does not start these lanes. On `master`, existing labels
continue to select their lanes on ordinary non-draft PR updates. Workflow concurrency
cancels stale-head work on `synchronize`.

Coverage is not PR-label triggered. Use the scheduled/manual coverage workflow
when coverage diagnostics are needed.

## Out-of-scope labels (informational)

| Label | Meaning |
|---|---|
| `ai-review` | Force external AI review on draft / non-credible PRs. |

---

## Label hygiene rules

- One label per intent.
- Adding a `ci:*` lane label without a reason in the PR body is discouraged.
- `ci-budget-override` requires an explicit dollar/LEM reason.
- Suppressions (e.g. `ripr-waive` on a finding) require an entry in the relevant
  suppressions ledger (e.g. [`policy/ripr-suppressions.toml`](../../policy/ripr-suppressions.toml))
  with `owner`, `reason`, `created`, `review_after`, `expires`.
