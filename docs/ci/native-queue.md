# Native CI and protected landing

[Delivery contract #19326](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/19326)
and [coverage transfer #9151](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/9151)
govern this route. The [activation checklist](merge-queue-activation.md)
and actual GitHub rules decide whether this generation is installed. Never
infer enforcement from a YAML file or a matching check name.

## Submit one reviewed change

1. Finish the affected local tests and review. Open a PR targeting main
   with a real issue reference. Follow the [review procedure](../agents/REVIEW_CURRENTNESS.md).
   Publishing or marking ready starts no product proof.
2. Check **Perl LSP CI Result** on the PR. The name belongs to
   [one Linux job](../../.github/workflows/native-queue.yml). Its PR verdict
   covers current identity, configuration, conflict markers and formatting.
   No preview authorizes a different source head.
3. Use the two commands below from a checkout of the reviewed operator.
   Check the live review, check links and policy before using the second.
   The second conditionally authorizes landing. GitHub may merge as soon
   as the group passes. A lost response requires reading the queue before
   a new request. Never substitute a direct merge or an old manual workflow.
4. Track the native entry and its assigned commit. If review, eligibility or
   the subject changes, remove the affected entry in GitHub, reconcile any
   in-flight attempt and qualify the new subject. A cancellation supplies no
   successful result. Failed work stays visible. Confirm the landed tree,
   main event history and any downstream jobs.

```bash
python3 -I scripts/ci/queue_request.py "$PR" --expected-head "$H"
python3 -I scripts/ci/queue_request.py "$PR" --expected-head "$H" --enqueue
```

### What authorizes a queue request

[Review currentness](../agents/REVIEW_CURRENTNESS.md) governs substantive
review. A neutral edit can preserve `REVIEW_CURRENT`. For
[queue entry](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/17900),
review the exact source head. A new request, including
its dry run, requires `reviewed_head == H` and `carried_forward == false`.
This requirement applies only to the request. The semantic verdict and
GitHub approval rules remain unchanged. Review the affected changes
and record the judgment on H. Unrelated main movement alone requires
neither a new review nor a rebase. Reading an existing entry grants no
new authorization.

The operator checks PR admission before and after review. Each group
observation independently checks every member. The selected run's
`workflow_id` must match the active registration for `native-queue.yml`. The
complete `GET /repos/{owner}/{repo}/actions/runs/{run_id}/attempts/{run_attempt}/jobs`
response must identify one successful **Perl LSP CI Result** on the
GitHub-hosted Ubuntu runner and agree with the selected job and check on H.
Missing or conflicting evidence blocks the request or group. The recorded
admission stays `{run, attempt, job}`. It never substitutes for the
[group result](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/9159).

A request needs GitHub's REST quota. The runner identity, group and labels in
the admission job exist only in REST, so GraphQL cannot replace those reads and
the others stay on REST with them. When the quota is exhausted, the command
queues nothing and reports `NOT_PROVEN` with the reset time from GitHub's
response headers. Run it again after that time. It never waits for the reset.

The [subject verifier](queue-subject.md) binds the current PR head H to
the preview P or to its actual squash edge in a group G on base B. GitHub
can build several related groups. A merge limit alone cannot combine their
executions. A newly composed G needs its own result. Compare every member
and the tree of G with the landed sequence ending at M. A matching tree
without the associated PRs and base is insufficient.

## What runs on the group

The [entry point](../../scripts/ci/native_queue.py) reads the full B..G
path set from Git, representing a rename as deletion plus addition. The
[selector](../../scripts/ci/native_policy.py) chooses named checks. It
compares selection changes against the protected selector. The
[Rust worker](queue-product.md) also compares supported targets and
feature contexts against the protected catalog. The first installation
has no predecessor and needs an independently pinned reviewed tree.
PR admission runs offline with preinstalled Cargo and rustfmt, preferring
the repository pin and otherwise using the runner's stable tools. It records
both versions and the full target inventory. It never installs the toolchain
or probes rustc. G installs the pin and independently checks formatted
sources with the pinned tool versions. Its verifier rejects PR-only receipts.

No mutable shared Cargo output or PR-provided executable transfers between
events. All compatible product work shares a private build tree on G.
Tool-only evaluation of the protected base has its own lockfile subset.
The planner records expected surface coverage before compilation. Actual
execution and verification require the matching surface receipt. Either
selection drift or an attempt to spend a forecast as proof fails closed.
For stacked groups, the trusted policy bridge verifies every parent before
evaluating the complete change using the original B as evaluator. It never
uses an intermediate unlanded commit as the evaluator for B..G.

A nonzero child exit stops new work. In-flight editor observations can
finish their cleanup. Qualification requires attempt 1 of a new group
event. A rerun cannot supersede the first failure. Each step records its
actual verdict and duration. The always-running finalizer compares the
live subject, attempt, ordered obligations and outcomes, then checks the
worker evidence. A missing, skipped, duplicate, stale, partial or failed
selected result blocks success. An empty product plan requires an explicit
inapplicability result. Unselected diagnostics make no coverage claim.

Before each producer returns success, retain the bytes of its selected
reports and commit their digests to that step's native output. The final
step must compare the retained reports, the checkout and workflow identity,
and both the outcome and conclusion of each required step. Bind the
protected semantic-close evaluator's live title and body snapshot to
every source head at selection and final observation. Exercise missing,
rewritten and stale reports through the same final command used by Actions.
These controls target incomplete evidence in one job. They provide no
cross-run reuse, retry authority or isolation from arbitrary code in that job.

Download the Actions artifact `native-<run>-<attempt>-<sha>` within seven
days. Keep these files together when investigating a result.

| File | Evidence |
| --- | --- |
| `subject.json`, `current.json` | Event commit, tree, base and membership before and after execution |
| `plan.json` | Event and attempt, workflow blob, changed paths and selected obligations |
| `admission.json`, `qualification.json` | Selection digest and ordered execution, including failure and unstarted rows |
| `product-plan.json`, `product-run.json` | Package, profile, feature and target identities, compiler work, prepared byte and runtime case digests |
| `merge-surface.json`, `merge-suites.json` | Original command ledger, prepared binary digests, observed invocations, arguments and libtest case counts |
| `vim-host.json`, `vim-*.json`, `extension-tests.json` | Selected Linux host journeys, extension toolchain and executed test counts, including explicit Node exclusions |
| `result.json` | Successful final validation with the native step digests for the subject, plan and phase reports. Recheck those bytes and the listed report digests when reading an artifact. The artifact alone cannot authorize the group. |

## Coverage transfer

The [original catalog](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/4e96df410e251a89e995d9bb31ce02be5cc42c82/.ci/gate-policy.yaml)
contains 99 names. Its required flags describe catalog policy. At this base
GitHub required four Actions contexts, including the all-targets guard and
RIPR. The following dispositions and the [workflow-only inventory](queue-event-perimeter.md)
cover different populations. [Transfer tests](../../scripts/ci/test_native_policy.py)
require a disjoint accounting of every catalog name and every composite
member. Commands stay with their existing owners.

| Previous property | Required route or explicit change |
| --- | --- |
| Commit tier | All ten local authoring checks stay local. The same staged ExitStatus evaluator also checks the exact changed Rust files on G. |
| `fmt`, `check_conflict_markers`, title checks | Compiler-free formatter producer and verifier, Git tree scan, current title, author and exemption on PR and G. No old check-name alias. |
| Direct gates in `RULES`, ignored issue references and nested locks | Each matching path selects its named catalog command on G. The receipt records `gate:<name>`. This includes documentation, release, package graph, trust, unsafe, API, corpus and control-plane contracts. The union includes mixed changes and the relevant command owners. `version_sync` also keeps its release role. |
| `release_history_check` | The same history script runs in `release_history`. The extra validator and rerender tests stay selected for affected history. |
| `policy_checks` | The [13-member inventory](policy-checks-inventory.md) supplies identities and commands. Version sync, history and code-action generation share their named gates. The remaining ten have separate scope and outcomes. ExitStatus uses the existing `from_raw_staged` parser on an isolated index with HEAD at B and tree G. Track existing full-tree advisory findings in #19774. |
| Catalog targets in `GATE_TESTS`, `parser_integration`, `lsp_smoke`, `doctest_contract_proof` | The [planner](../../scripts/ci/queue_product_plan.py) consumes the locked parser targets, catalog suites, required features, compile-fail documentation owners and named runtime edges. The group executes the actual selected harnesses, including the named DAP helper tests. |
| `unit_scoped`, `unit_core`, `unit_foundation_full`, `unit_analysis_full`, `unit_lsp_core_full`, `unit_lsp_full`, `inline_completion_core` | Owner units, affected packages and explicit behavioral widening replace fixed shards. Build-only proof cannot discharge selected runtime rows. |
| `unit_routed_full_build`, `unit_routed_full`, `check_tests_scoped` and Rust Small | One preparation and direct runtime, with consumer checks and selected examples. Includes xtask library and binary coverage for owner changes, integration roots and the core test-runner. No second proof mirror or main replay. |
| `clippy_scoped`, `clippy_core`, `clippy_full`, `clippy_tests_kernel` | Affected lib, binary and kernel contexts on the group with explicit lint options. No universal Clippy or product compilation on admission. |
| `compile_all_targets` | #17483 replaces universal all-features with supported profiles, required features and conservative widening. This changes detection coverage. See [worker scope](queue-product.md) for cases outside the default platform. |
| `security_audit`, `workflow_audit`, `v2_parity` | Daily RustSec work on the scheduled default-branch security campaign. Historical advisory workflow cost and v2 diagnostics remain explicit operator checks with no standing freshness claim. Workflow trigger and security contracts still gate relevant G changes. |
| Nightly and release tiers | Eight deep and four release rows keep their separate purpose. Refer to the [event inventory](queue-event-perimeter.md) for actual schedules, subjects, time limits, manual paths and missing automatic coverage. |
| Full RIPR | #16126 moves repository analysis to the bounded weekly campaign. The integration and failure contracts run on affected G changes. Product changes lose universal pre-merge gap detection. Do not infer a clean gap report from the native result. |

### Additional workflow and runtime obligations

* The existing [merge-surface producer](../../scripts/ci/required-merge-surface.sh)
  checks its historical command prefix before execution. The group runs
  its guard tests and all 39 commands on affected control surfaces.
  The [runner](../../scripts/ci/native_surface.py) prepares each package's
  compatible test targets together, then lets the original command lines
  run. It compares Cargo's executable digests to the bytes run with each
  filter and checks libtest's case log against its nonempty list. This
  includes both activation targets in one command. Only their independent
  override fixtures reuse a process-local read-only class index.
  Cached, altered and filtered results cannot satisfy the command ledger.
  Test-only changes covered by an exact existing command keep its runtime
  proof. Changelog CLI qualification additionally verifies the pinned
  renderer, including the normally optional test on Linux.
* `unit_control_plane_bins` runs through the product worker. A full xtask
  binary selection requires cases under every named control-plane module.
  The worker also owns the required-context, history and generated-status
  test harnesses. The policy phase owns the trigger lint and generated
  output check, so it does not run those tests a second time.
* [Editor checks](../../scripts/ci/native_editors.py) use the exact prepared
  server. Vim host inputs and workspace production code select the six
  journeys and their failure controls. The extension selects the pinned Node
  and npm checks, including bundle, Jest, Node helpers and grammar.
  The Linux run names the unexecuted Windows and opt-in cases explicitly.
  Installation on Windows and specialized client environments retain their
  manual paths. See [input scope](../../scripts/ci/queue_product_inputs.py).
* Changed Python tests under `scripts/tests` select exact file stems.
  Unittest execution checks the individual passed case names. The three
  script-specific entry points verify their own runtime evidence. Matching
  script owners, justfile, pre-push, badges and DAP select additional suites.
  This gives no general claim about unedited, unrelated scripts.
* The group checks affected DAP protocol, nullability, editor transport
  inventory and scorecard instruments. Real-host scorecards, package
  installation and non-Linux behavior retain separate evidence.
* The generated-status registry, input, schema, verifier and projection
  changes select all three registered contracts. Removed identities or
  changed kinds need disposition. A projection check alone supplies no
  production observation.
* The public facade comparison checks both old and new owners, re-exports
  and baselines. The scheduled nightly job owns external renderer freshness.
  The source-commit ledger and tag-release semver comparison are distinct.
* The protected-base security evaluator compares G against B's baseline
  and verifies the candidate baseline separately. The protected file-policy
  and semantic-close tools evaluate the actual tree and current members.
  Preserve the disabled legacy workflow boundary in the event inventory.

## Proof and recovery

Use a disposable Linux checkout for tests which deliberately invalidate
an existing receipt. Run the following commands on the reviewed source.

```bash
actionlint .github/workflows/native-queue.yml
python3 -m unittest discover -s scripts/ci -p 'test_native_*.py'
python3 -m unittest discover -s scripts/ci -p 'test_queue_*.py'
python3 -m unittest scripts.ci.test_required_merge_surface
python3 scripts/ci/validate_gate_enforcement_contract.py --root . --receipt /tmp/queue-contract.json
```

For a real failure start with the first unsuccessful row. Preserve all
attempts, including cancelled groups, old queue entries and later recompositions.
Keep elapsed time and assigned runner occupation separate. Count admission,
callbacks, actual main effects and scheduled work separately for [#17075](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/17075).
The target is under 20 occupied minutes and at most 20 elapsed minutes
per complete qualification. A timeout is a limit, never evidence of cost.

Use [#17080](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/17080)
for a held rollback. Keep the native queue, conversation resolution and
independent rules active. Restore a compatible producer through a reviewed
PR before requiring its name. Never turn the legacy automatic compilers
back on to manufacture a green pre-queue check.
