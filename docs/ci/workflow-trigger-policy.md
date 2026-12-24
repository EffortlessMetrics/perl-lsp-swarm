# Required workflow triggers

The [target policy](../../.ci/policies/required-checks.toml) governs one
repository context, `Perl LSP CI Result` from job `result` in
[`native-queue.yml`](../../.github/workflows/native-queue.yml). It binds
GitHub Actions integration 15368 on PRs and actual merge groups. This
configuration is a proposed target until [the activation checklist](merge-queue-activation.md)
records the live classic protection and ruleset union, billing, an accepted
candidate and the protected landing.

`cargo xtask workflow-trigger-lint` reads both policy tables.

- `[[checks]]` binds a static result to its workflow, job, events, role
  and enforcing identity. Advisory rows cannot satisfy a required result.
- `[[check]]` describes the trigger and concurrency contract. Every required
  repository producer must have a required governance row (#16164).
  External producers have separate provenance.

A successful local lint proves source structure. It cannot observe a disabled
workflow, qualify a revision, or install a ruleset. See the
[event inventory](queue-event-perimeter.md) for other roots and callbacks.

### The external-producer exclusion

Not every required context is produced by a workflow in this repository.
`codecov/patch`, for instance, is published by an installed integration and
names no workflow here. It is advisory today and so not in the required set the
counts above cover, but the classification has to exist before such a context
becomes required: demanding a governance row for it would be a rule nobody could
satisfy, and a lint with an unsatisfiable rule gets suppressed rather than fixed.
The inventory says which is which, and the lint reads that field rather than
inferring it:

| `producer` | Meaning | Effect on the count |
| --- | --- | --- |
| `repository-job` | A job in this repository publishes it | Must name a workflow a `[[check]]` row governs, or it is **reported** |
| `external` | An installed integration publishes it | Counted **out of scope**, not governed |
| absent | The row does not say | **Reported** — the lint does not guess |

The middle column is the whole point of the field: a missing `workflow` key is
legitimate only for an external producer. Reading *any* missing workflow as
external is what let a `repository-job` row that lost its `workflow` key during
an edit pass silently (#16172 review), so a stated `repository-job` must name
one and an unstated producer fails closed.

## Required-workflow lint rules

Both `pull_request` on main and `merge_group` on `checks_requested` must
be reachable without workflow path gates or a conditional result job.
Only a merge group can run product qualification. Immutable subjects bind
both phases. The concurrency key uses the PR number or group SHA, with
`cancel-in-progress` set to
`${{ github.event_name == 'pull_request' && github.event.action == 'synchronize' }}`.
Synchronize can cancel stale admission. A later PR cannot cancel an active
group through this workflow.

## Exemptions

The single `no-label-triggers` exemption, tracked by #18255, covers metadata
revalidation when a title exemption is granted or withdrawn on an unchanged
head. Both `labeled` and `unlabeled` refresh compiler-free admission.
Neither requests a product build. Removing those events requires retiring
the corresponding exemption. The lint rejects stale exemptions.

## Commands

- Policy run with receipt:
  - `cargo xtask workflow-trigger-lint --policy .ci/policies/required-checks.toml --receipt target/receipts/workflow-trigger-lint.json`
- Fixture validation:
  - `cargo xtask workflow-trigger-lint --fixture xtask/tests/fixtures/workflows/valid-required.yml`
- JSON output:
  - `cargo xtask workflow-trigger-lint --format json`

## CI workflow

The native selector invokes the lint for workflow and control changes on
the merge group. `workflow-trigger-lint.yml` is a manual diagnostic retained
for its additional validation commands. Its result has no merge authority.
