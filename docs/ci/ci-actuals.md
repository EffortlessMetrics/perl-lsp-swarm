# CI Actuals

> **Context**: This document is part of perl-lsp's [Industrialized AI](why-industrialized.md) CI architecture. The choices here are responses to operating at 1000+ PRs/day, not premature optimization.

`ci-actuals.json` records what each gate actually spent in CI. It is the actuals
counterpart to [`ci-plan.json`](pr-plan.md): the plan forecasts cost; the actuals
record what was spent. Together they let later PRs derive learned LEM estimates.

> Companion: [pr-plan.md](pr-plan.md), [lem-budgeting.md](lem-budgeting.md).

---

## What it does

`scripts/ci/emit_ci_actuals.py` walks `target/receipts/` for gate receipts produced by
`xtask`, extracts `gate_name`, `tier`, `status`, `duration_ms`, and runner, and converts
each receipt into a per-job actuals entry with:

- `lane_id` = the lane this job ran in, from `--lane-id` (see below)
- `actual_minutes` = `duration_ms / 60000`
- `actual_lem` = `actual_minutes × runner_multiplier`
- `estimated_lem` = `policy/ci-lanes.toml`'s `base_lem`, but only when the gate *is*
  itself a whole lane (a 1:1 gate). A gate that is one of many inside a lane has no
  floor of its own and reports `null`.
- `delta_lem` = `actual_lem − estimated_lem`

`totals.estimated_lem` sums each represented lane's `base_lem` **once**. A lane floor is
a property of the lane, not of every gate inside it, so adding it per job would multiply
a shard lane's whole budget by its gate count.

### `--lane-id` is required for a sample to be usable

Gate names and lane ids are different namespaces, and gate names are **N:1** into lanes:
`fmt`, `clippy_full`, and `unit_foundation_full` all run inside `merge_gate_shards`. The
mapping therefore cannot be recovered from the gate name, and must not be guessed —
`compile_all_targets`/`check_all_targets` and `docs_build`/`docs_gate` are near-miss
pairs that a fuzzy match would bind to the wrong lane.

The invoking workflow knows its lane, so it passes `--lane-id`, and the emitter stamps it
on every job. `scripts/ci/aggregate_lane_history.py` attributes samples by `lane_id`,
accepts a bare `gate_name` only when it is *literally* a known lane id, and drops
anything else rather than inventing a lane for it.

Omitting `--lane-id` for a multi-gate lane produces actuals whose samples the aggregator
cannot attribute. An unknown `--lane-id` is refused at emit time.

The aggregator distinguishes two reasons for attributing nothing, because they have
opposite correct responses (#6217):

| Condition | Response |
| --- | --- |
| samples arrived, none attributed, and **no** artifact in the window carries `lane_id` | **warn**, exit 0 — every artifact predates the wiring, which is mechanical and self-resolving. Expires on `LANE_ID_ROLLOUT_DEADLINE`, and the warning names that date. |
| samples arrived, none attributed, and artifacts **do** carry `lane_id` | **error**, exit 1, from day one — the wiring exists and is still producing nothing usable |
| nothing arrived, or samples attributed to real lanes | quiet, exit 0 |

Collapsing those into one hard failure would red the daily aggregation for the whole
14-day window while pre-wiring artifacts age out, and a chronically red scheduled
workflow is an ignored one. The warn expires so that a workflow which never got its
`--lane-id` cannot sit warning indefinitely, which would recreate the original silence
by a slower route.

The schema is otherwise tolerant: missing `duration_ms` results in `actual_lem: null`.
This avoids the actuals collector becoming a brittle gate.

---

## Wiring

The script is meant to run after `xtask gates` in CI workflows:

```yaml
- name: Run gates
  run: cargo xtask gates --receipt target/receipts/receipt.json

- name: Emit CI actuals
  if: always()
  run: |
    python3 scripts/ci/emit_ci_actuals.py \
      --receipts-dir target/receipts \
      --workflow "${GITHUB_WORKFLOW}" \
      --sha "${GITHUB_SHA}" \
      --pr "${{ github.event.pull_request.number || 0 }}" \
      --json-out target/ci/ci-actuals.json

- name: Upload ci-actuals
  if: always()
  uses: actions/upload-artifact@v4
  with:
    name: ci-actuals
    path: target/ci/ci-actuals.json
    retention-days: 30
    if-no-files-found: warn
```

The actual workflow wiring lands in a follow-up — this PR delivers the script and docs
without touching `.github/workflows/ci.yml` so the rollout stays low-risk.

---

## Output schema

```json
{
  "schema_version": 1,
  "repo": "perl-lsp",
  "sha": "abc",
  "pr": 8137,
  "workflow": "CI",
  "totals": {
    "actual_lem": 25.0,
    "estimated_lem": 36.0,
    "delta_lem": -11.0
  },
  "jobs": [
    {
      "lane_id": "pr_smoke",
      "gate_name": "pr_smoke",
      "tier": "pr_fast",
      "status": "pass",
      "runner": "ubuntu_24_04",
      "duration_ms": 120000,
      "actual_minutes": 2.0,
      "actual_lem": 2.0,
      "estimated_lem": 4.0,
      "source_path": "target/receipts/receipt.json"
    }
  ]
}
```

---

## Why receipts, not workflow timestamps

The repo already produces structured gate receipts via `xtask`. Reading those is more
durable than scraping GitHub Actions timestamps from inside a job (which require either
log parsing or extra calls to the Actions API). Receipts also distinguish "the gate
ran" from "the job took N seconds" — the gate's own duration is a cleaner signal than
job overhead like cache restore and toolchain setup.

---

## Native queue job occupancy

[Issue #17075](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/17075)
requires the full cost of a qualification and its surrounding work. Gate
durations omit setup, transfer and finalization. The existing
`ci-cost-monitor.v1` rounds elapsed workflow minutes and projects a price.
The companion [queue reader](../../scripts/ci/queue_actuals.py) preserves
both interfaces and measures job occupancy separately.

Use Python 3.11+ and an authenticated `gh` with read access to Actions.
The reader runs once. It never dispatches work or changes GitHub settings.

```bash
python3 scripts/ci/queue_actuals.py \
  --repo EffortlessMetrics/perl-lsp-swarm \
  --from 2026-12-24T11:00:00Z --through 2026-12-24T11:59:59Z \
  --as-of 2026-12-24T12:24:00Z --max-requests 250 \
  --json-out target/ci/queue-actuals.json
```

### What a period covers

* Select every visible workflow **created** between the two inclusive UTC
  seconds. Include all events and conclusions. Include all attempts of each
  run through the observation cutoff, even if a job runs past the final
  creation second. Attempts of runs created before the start fall outside
  this cohort. Reruns or updates later than the cutoff can make historical
  coverage partial. GitHub cannot reconstruct deleted records or an atomic
  historical snapshot from this interface.
* Use [the workflow runs endpoint](https://docs.github.com/en/rest/actions/workflow-runs)
  with 100 rows per page. At 1,000 results, subdivide the interval.
  Reconcile the parent and child IDs and count overlapping observations once.
  A saturated single second is unresolved. Missing pages, conflicting IDs,
  changing counts, malformed intervals and incomplete attempts prevent a
  complete sample. Conflicts include the admission title and check suite
  identity. Retain observed work for a disputed ID but withhold credit from
  every qualification or admission that uses it. Fetch every [attempt's jobs](https://docs.github.com/en/rest/actions/workflow-jobs#list-jobs-for-a-workflow-run-attempt)
  separately. The request cap includes retries and attribution reads.
  A transient 500/502/503/504 gets one retry. A permission or rate-limit
  refusal stops further requests.
* The sample uses [ci_metrics](../../xtask/src/tasks/ci_metrics.rs)'s
  `sample_completeness` values `complete` and `partial_sample`. A partial
  sample still includes observations, explicit gaps and unread attempts.
  `observed_runner_seconds` sums identified occupied intervals.
  `runner_seconds` is null for an incomplete sample. A completed empty
  response can establish a count of zero. A failed read cannot.
* The exclusive buckets are PR events, merge groups, pushes on main and
  indirect work. The last bucket includes schedules, callbacks, explicit
  dispatches, release events and other branches. Failed and retry totals
  overlap these buckets and each other. Do not add those breakdowns.

### Interpreting the evidence

A job contributes the interval from assignment start through completion
once. A skipped job contributes zero only with explicit null identifiers
and names for the runner and group and an empty step list. Missing fields
or conflicting assignment data make the sample partial. A settled skipped,
startup-failed or approval-blocked attempt with a complete zero-count jobs
response has zero assigned seconds. A cancelled job with an assigned runner
contributes its full interval. The reader recognizes two kinds of cancellation
before assignment. Both keep the cancelled conclusion and original times,
contribute zero occupied seconds and stay outside the active span.

* Both runner and group IDs are zero, both names are empty strings,
  the steps list is empty and the interval is valid.
* All four fields are explicitly null and the steps list is empty. In a
  settled, cancelled run with exactly one attempt, GitHub may use the job
  creation time as its start and report completion in that second or the
  second before. Both times must be inside the attempt. The reader checks
  the individual job and its GitHub Actions check run against the attempt
  page, including the job, run, suite and head identities, names, times and
  conclusions. It records `cancellation_check_run_id` only on agreement.
  Both reads and any retries count toward the request limit. Missing or
  conflicting evidence leaves the sample partial. See [#19975](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/19975).

A cancelled run with no jobs also needs a single attempt and an independently
empty, cancelled Actions check suite on the same repository and head,
including all check runs. Keep its original conclusion and suite ID. Missing
pages or unexplained empty job sets leave the sample incomplete. Concurrent
jobs add independently. `active_span_seconds` measures first start to last end.
`elapsed_seconds` uses the workflow attempt's start through its recorded
update, which can include waiting. `first_failed_step_seconds` is the
first observed failing step completion relative to that start, when
available. These timestamps have second precision. The reader preserves
runner group and labels. Core count, memory, cache state, CPU time, billing,
currency, transfer volume and campaign allocation need independent evidence.

`merge_group_costs` totals every observed merge-group attempt on a SHA,
including independent guards and failures. It sums assigned seconds and
separately measures earliest dispatch to last job completion, plus wait from
the latest member enqueue when a unique receipt supplies that evidence.
The inclusive 1,200-second comparisons describe the observed window.
A partial sample withholds both comparisons. A quick failure earns no
landing credit. Keep these measurements separate from per-workflow times
and the stricter under-20 policy below.

For native groups, optionally supply `--evidence DIR` containing trusted
extractions of the actual `native-<run>-<attempt>-<group-sha>` artifacts,
one subdirectory per attempt. The [attribution reader](../../scripts/ci/queue_actuals_attribution.py)
joins these files with read-only repository, PR and commit lookups.
Keep the originals. The reader expects the native queue v1 plan, subject,
current observation, phases, result and product receipts. It cross-checks
the policy blob, receipt digests, sorted change paths, selected checks,
compiler counts, product digests and feature identities, runtime cases,
member admissions and candidate chain. For #19776 and later receipts, bind
the raw subject, plan and both phase files to the step hashes in the Result.

Use a trusted checkout with the verifier and toolchain pin for the measured
policy generation. A later reader may need evidence an older producer never
recorded, such as the path to each prepared executable. Retain the original
verified report alongside the raw archive in that case. A replay missing
those inputs must withhold qualification credit, even when job timestamps
are complete. Never reconstruct omitted fields or load code from an archive.

When the plan splits the xtask binary suite, use the checkout with the
combined verifier. It reconciles the original filtered invocations, compiler
records and remaining names against one full listing. The product suite's
`cases` count covers only its own execution. The `partition` field records
the full and filtered counts and digests. Do not add the filtered cases to
both phases. Missing or misordered surface evidence denies credit. A legacy
verifier can still check its own unsplit receipts.

The reader compares the recorded paths to GitHub's base-to-group diff,
including both sides of renames. A saturated 300-file response leaves the
set unverified. The same local validators that govern the queue check
conditional reports, member eligibility, title and body bindings, editor
results, merge-surface execution, product paths, companion identities,
resolved features and the exact roster. A Rust change cannot claim an
empty runtime plan. Missing reports, obsolete shapes or changed bytes
preserve cost and withhold credit. The reader cannot authenticate arbitrary
files, inspect binaries from an expired runner, reproduce the full historical
selector or establish historical ruleset enforcement.

A selected Rust runtime needs nonzero cases. An extension-only selection
may prepare just `build:perllsp` with no Cargo cases when the plan has no
Rust runtime packages. The selected `extension-tests.json` must match that
attempt, tree and server digest, with positive Node, Jest and grammar
evidence. Those results stay separate from Cargo case counts.

A retry cannot replace the first verdict. A landing additionally requires
PR head, order, base, every squash tree and main ancestry to agree. Merge
times must follow the chain, with equal timestamps allowed. If
groups `[8]` and `[8, 9]` qualify on the same base, both runs contribute
their full duration. Shared members count once if the smaller group is an
exact prefix, including the same admission, queue entry and landed commits.
A member landing before the larger job finishes needs its own earlier
verified prefix. A conflicting chain or duplicate tip leaves the per-change
ratio unknown.

`queue-actuals.v1` separates sample completeness from attribution.
`PARTIAL` (exit 2) retains unmatched rows and suppresses the per-change
ratio. An indirect attempt marked skipped with a complete, nonempty list
of skipped jobs, explicitly null runner and group identifiers and names,
and empty step arrays remains visible as `unassigned_skips`. It carries
zero work to allocate. The placeholder timestamps on those jobs do not
measure runner time. This treatment never supplies admission, qualification
or landing proof. Failed and cancelled attempts remain in the ledger.
Inspect the JSON report for gaps. An invalid invocation can also
exit 2 without creating a report. `COMPLETE` (exit 0) describes only the
observed window. A ratio requires at least one linked landing. It divides
the window total by unique landed PRs, charging a batch once. The all-in
cost per landing remains unknown without allocation evidence.

### Earlier work on a landed PR

The reader first verifies the successful admissions, group receipts and
main history. Only an unambiguous singleton landing can anchor an earlier
charge. The separate cost check needs a complete sample, one assigned
native job, the same workflow registration and source repository, and
a first attempt with no retries. If the API supplies a PR association
it must agree with the source number, branch, repository and head.
Conflicting registration metadata prevents the cost link and leaves the
existing qualification verdict intact.

- A `superseded_admission` ran earlier on that PR and source branch and
  finished by enqueue. Its source must be identical to the accepted head
  or a verified ancestor. This includes paid cancelled or failed checks.
- A `rejected_singleton` also needs the earlier group's evidence directory.
  Its actual parent, tree, queue entry, prior admission, workflow policy
  and complete obligation sequence must reconcile. The initial and final
  subjects must match, and the later landing must have the same planned
  obligations. Admission must pass. Qualification records every selected
  check in order, with successes up to one failure and only
  `unattempted` rows after it. Attempted checks need timings. The reader
  verifies each successful check's selected reports against retained
  bytes. A completed product preview must identify the rejected tree and
  attempt. For a Rust or CI input that requires runtime tests, a build
  or lint check alone cannot satisfy the preview. A completed product
  run must pass verification against that preview even if a later
  check failed. The failed row has no report map.
  Each unattempted row contains only its ID and status. A truncated list
  or a passing final result prevents allocation. The group remains
  `REJECTED` and adds no qualifying sample or accepted change.

Both annotations set `charged_to_pr` on the original row. The seconds were
already included in the window total. Do not sum them a second time.
Ambiguous, unrelated or insufficiently supported attempts remain unmatched
and the ratio stays unknown. For example, removing the earlier failed
group's evidence restores `PARTIAL` even if its replacement landed.

For each measured native attempt the reader reports independent
20-minute runner and elapsed comparisons. #17075 additionally uses a
strict **under** 20 occupied minutes, so exactly 1,200 seconds misses that
issue's budget even though it satisfies an inclusive ceiling.
`qualification_budget_misses` lists occupied times of 1,200 seconds or
more. `qualification_elapsed_budget_misses` independently lists elapsed
times above 1,200 seconds. Either yields `REPAIR_REQUIRED` for a verified
qualification. Otherwise the economic decision remains
`NOT_PROVEN` pending the representative cohort, resource and coverage
comparison. No single sample establishes savings. Remove this companion
reader and its tests for rollback without changing gate receipt emission.

Run `python -m unittest scripts.ci.test_queue_actuals` offline. Fixtures cover
the saturated boundary, over 1,000 runs, attempt and job pagination, failure
then retry, overlapping jobs, incomplete pages, zero-case proof and a
two-PR group with independent landed commits.

## Roadmap

| PR | Change |
|---:|---|
| 08 | This file. Python script + docs; not wired into workflows yet. |
| 13 | Soft LEM warnings using actuals. |
| 16 | Use percentile actuals (`p50`, `p90`, `p95`) to derive learned estimates. |

The first phase is purely observational. Enforcement based on actuals comes only after
a calibration window has accumulated.
