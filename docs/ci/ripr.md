# ripr — Static Oracle-Gap Detection

> **Context**: This document is part of perl-lsp's [Industrialized AI](why-industrialized.md) CI architecture. The choices here are responses to operating at 1000+ PRs/day, not premature optimization.

> **Doctrine**: `ripr` is static mutation-exposure analysis. It catches the
> same class of findings mutation testing catches — weak test/oracle
> exposure — but earlier and cheaper because it is static and PR-time.
> Mutation testing remains the slower runtime backstop for findings that
> static analysis cannot predict. `ripr` shifts mutation signal left.

`ripr` adds **mutation-testing-lite oracle-gap detection at static-analysis prices**. It
sits between coverage and runtime mutation testing on the verification ladder: more
oracle-aware than coverage, far cheaper than mutation testing.

> Companion: [verification-ladder.md](verification-ladder.md),
> [labels.md](labels.md), [`policy/ripr-suppressions.toml`](../../policy/ripr-suppressions.toml).
> Workflow: [`.github/workflows/ripr.yml`](../../.github/workflows/ripr.yml).

---

## Current routing posture

During the proof-lane rollout, the `ripr` workflow blocks PRs that introduce
named new diff-scoped gaps in changed production files or fail to produce
current receipts. This is one required deterministic contract: current diff,
review, and Repo-wide receipts must be generated and validated. The
static `ripr` sensor itself remains advisory (`policy/ub-review.toml`); a sensor
availability failure is not treated as a clean result or as a receipt-integrity
pass. Non-production-only static findings remain visible in the receipts but do
not create a merge-blocking repair packet. Repo-wide RIPR+ total zero remains a burn-down target
until the final enforcement slice. The workflow still runs for
every PR when it is ready for review so docs-only, policy-only, workflow-only,
and code PRs all carry current proof receipts.

## PR integration comparison identity

With explicit `--pr-head H`, the existing producer interprets `--base A` as
immutable event provenance and `--head E` as the evaluated integration commit.
E must be the clean current checkout, have exactly two parents, and have H as its
second parent. Its first parent P must descend from A. Diff-scoped evidence and
guidance analyze **P...E**, the effect of integrating the candidate on that base.
This excludes unrelated A-to-P mainline changes while retaining merge-resolution
changes present in E, including changes absent from raw H. A candidate change
neutralized in E is absent from this integration delta; this does not prove H
separately. Missing or contradictory history refuses qualification.

PR and guidance receipts retain their outer A/H/E provenance and a
`comparison_subject` with version `ripr-pr-comparison.v1`, event A, raw H,
comparison P, evaluated E and E's tree. The existing committed-diff receipt names
P/E. The analyzer receives P as explicit metadata alongside that exact diff,
and contradictory raw metadata refuses. PR evidence also binds the raw analysis digest; clean and degraded guidance
can reuse it only after current subject, committed-diff and raw-byte validation.
Legacy PR receipts cannot satisfy the new contract.

RIPR-consuming quality gates receive independent `--ripr-pr-head H`, recompute
that identity from Git and require both receipts to agree. Recovery commands
retain H. PR mode requires the existing repository-wide receipt on E; the
optional baseline override remains available for ordinary non-PR gates. Coverage-only
mode continues to ignore RIPR receipts. A refused new gate generation invalidates
its previous output instead of leaving an old success artifact.

Without explicit PR-head input, existing commit-range semantics remain unchanged,
including two-parent merge commits. This focused comparison repair does not change
thresholds, required contexts, analyzer placement, permissions, reporting authority
or the broader trusted-evaluator rollout under #15294. Installing this source does
not qualify an older workflow attempt or activate #17903's staged cutover.

## What ripr does

For each changed Rust function, ripr asks the mutation-testing-shaped question
**statically**: is the changed behavior exposed to a meaningful test discriminator?

It does **not**:

- Run mutants.
- Emit `killed` / `survived` counts.
- Replace mutation testing.

When reporting `ripr` findings, use ripr's own classifications:

| Classification | Meaning |
|---|---|
| `exposed` | reachable + nearby discriminating test |
| `weakly_exposed` | reachable, weakly-discriminating test only |
| `reachable_unrevealed` | reachable, no discriminating test found |
| `no_static_path` | analysis could not find a reachable path |
| `infection_unknown` | could not classify infection |
| `propagation_unknown` | could not classify propagation |
| `static_unknown` | analysis bottomed out |

Ledger suppressions may also list `weakly_gripped` in `classification`. That is a
ripr 0.9.x `grip_class` label, not a separate bucket in `ripr.toml`
`[severity.findings]`; `cargo xtask ripr-pr` / `ripr-plus` canonicalize it to
`reachable_unrevealed` when matching suppressions to findings.

Do **not** translate these into `killed` / `survived`. They mean something different.

---

## Perl fact-packet surface

The sections above describe the Rust-lane gate. The Perl facts the lane can
consume are produced separately by the `perl-ripr-facts` crate as a
`ripr-perl-facts-v1` packet:

- `perllsp --ripr-facts [--ripr-schema <ver> --ripr-root <path> --ripr-base
  <ref> --ripr-head <ref> --ripr-fact-classes <list> --ripr-out <path>
  --ripr-diff <file>]` — batch export flag; records base/head opaquely and
  exits without starting the LSP server. Base/head never derive a diff, but
  `--ripr-diff` accepts caller-supplied diff text for diff-owned `changes[]`
  (#17152); without it `changes[]` is empty with a `no-diff-supplied`
  limitation.
- `perl-ripr-facts ripr-facts --schema <ver> --root <path> [--base <ref>]
  [--head <ref>] [--fact-classes <list>] [--diff <cwd-relative-diff>] --out
  <out>` — standalone binary; accepts caller-supplied diff text for
  diff-owned `changes[]`, like `perllsp --ripr-diff`.
- `build_ripr_facts_packet(&RiprFactsRequest)` — structured batch API; reads
  workspace files but performs no output writes and spawns no processes.
  Library and managed-producer callers can also supply diff text directly via
  `RiprFactsRequest.diff` (or `run_ripr_facts_with_diff`) without staging a
  file or spawning the binary.

Contract: [`crates/perl-ripr-facts/README.md`](../../crates/perl-ripr-facts/README.md),
schema [`schemas/ripr-perl-facts-v1.schema.json`](../../schemas/ripr-perl-facts-v1.schema.json).
Exit `0` means "a packet was written" (a zero-fact packet reads
`unavailable`); consumers must read `packet_status` and `limitations[]` —
never infer success from emptiness.

---

## When it runs

- Every PR targeting `master` or `main`.
- No path filter is applied: docs-only, policy-only, workflow-only, and code
  PRs all run the RIPR proof workflow so every merge has current proof receipts.
- Draft PRs are skipped while draft, then the explicit `ready_for_review`
  trigger runs the workflow before the PR can merge.
- Manual via `workflow_dispatch`.
- Labels can still route deeper or more expensive evidence lanes elsewhere, but
  this proof workflow is no longer label-gated.

---

## Behavior

- When a ripr evidence lane is killed by platform runner teardown instead of
  failing on findings (#6807, #12563, #12771, #16431), the gate classifies the
  lane log through `scripts/ci/classify-ripr-lane-termination` and emits a
  machine-checkable `RIPR_GATE_VERDICT` into its run log. The boundary: a
  genuine gap receipt ("quality gate failed") always classifies ripr-failure,
  so real reds are never auto-retried; only positive teardown evidence yields
  `classification=infra-no-proof`, handed to `ripr-infra-retry.yml` strictly as
  data for exactly one automatic same-head retry while run attempt is 1. A
  second eviction surfaces `RIPR_GATE_VERDICT=not-proven-infra-retry-exhausted`
  loudly and falls back to the documented manual rerun. The gate never greens
  on absent evidence.
  When the bounded lane-log fetch fails or comes back with neither a receipt
  nor teardown markers (#16431), the gate falls back to API-side evidence for
  the same lane job — its check-run annotations (including the hosted-runner
  "lost communication" notice, which evictions leave on no in-log marker) and
  its steps state (a failed job with a started-but-never-concluded step). The
  classifier's `--api-evidence` mode applies the same positive-marker boundary;
  unreadable or marker-free evidence still fails closed. Every classified lane
  failure leaves a `ripr-gate-classification` artifact carrying its class and
  reason. When the gate retrieved a lane log before classifying a configured
  hosted timeout (`configured-timeout-no-proof`, #16980), it also uploads a
  `ripr-lane-log-tail` artifact with the last four mebibytes of that log so
  timeout events stay diagnosable when the hosted UI truncates to an early
  build prefix (#17450); that tail artifact is best-effort and its absence does
  not replace the classification verdict. When `ripr-gate-classification` is
  absent, the gate's classification step did not produce a file — which points
  at a gate-side failure, though it is not by itself proof of any single cause:
  paths that exit before classification and upload-step skip conditions also
  leave no classification artifact (the upload step ignores missing files). The authoritative signal is the classification content when
  the artifact exists; consumers such as ripr-infra-retry treat absence as
  no-arm and surface NOT_PROVEN rather than guessing a class.
- Produces diff-scoped PR evidence under `target/ripr/pr/`.
- Produces the repo-wide RIPR+ baseline receipt at
  `target/receipts/quality/ripr-plus.json`.
  The repo-wide receipt applies `policy/ripr-suppressions.toml` path
  suppressions before computing the unresolved total so non-production retained
  surfaces such as `archive/**` do not count against the final zero target.
- Produces review guidance under `target/ripr/review/`.
- Runs `cargo xtask quality-gate --mode enforce-new-ripr`, which blocks new
  named severe RIPR gaps in changed production files and stale or missing
  repo-wide, diff-scoped, or review-guidance receipts. Identity attribution
  lives on the upstream receipts: `ripr_pr.receipt_head_sha` is the PR head,
  `head` is the evaluated merge-test SHA, and `review_guidance.changed_production_files`
  records the production scope used for the required-vs-advisory decision.
- Attributes diff-scoped findings through the real workspace dependency graph
  rather than the analyzer's caller expansion (#11690). Counted and named seams
  must sit in a changed workspace package or one of its transitive dependents,
  derived from `cargo metadata` resolve edges; archived sources under
  `archive/**` and non-dependent crates drop out of the per-PR count. The
  packet records this as `attribution.basis =
  changed_plus_workspace_dependents` with `graph_source = cargo_metadata` plus
  a per-run status. Fail-open rules keep the gate honest: shared workspace
  inputs (root `Cargo.toml`, `Cargo.lock`, `.cargo/**`) and unreadable metadata
  exclude nothing, and paths that cannot be tied to the repository stay
  counted, so the gate never under-attributes a genuinely reachable gap.
- Applies the documented suppression policy to diff-scoped PR evidence as well
  as repo-wide RIPR+ receipts. Suppressed paths remain visible in receipts, but
  they do not count as new blocking gaps.
- Production-scopes the new-gap basis structurally, independent of the mutable
  suppression policy (#11690): seams on archived sources (the repository's
  `archive/**`, anchored at the workspace root so an ancestor checkout directory
  named `archive` never classifies active sources) and on files under a Cargo
  integration-test directory (a `tests/` path component, e.g.
  `crates/*/tests/**`, the recurring `test_receipt_surface` class behind #6842)
  are dropped from the blocking buckets before counting and reported as
  `summary.non_production_excluded` in the PR evidence receipt and the quality
  gate receipt. Classification is by compiled-into-production status, not
  pathname shape (#12267): a `tests/`-located file that a workspace artifact
  compiles — an explicit production target path, or a `#[path]`/`mod` include
  from one (the `xtask::emacs_host_run` runner substrate and the
  `validate-zed-*` validator substrates under `xtask/tests/support/`) — keeps
  counting. The packet stamps the basis (`non_production.basis =
  compiled_into_workspace_artifacts`, `source =
  cargo_metadata_target_membership`); when cargo metadata cannot be read,
  nothing is classified non-production (fail closed). Production seams keep
  counting, and suppression policy keeps precedence when both mechanisms match
  one finding: a suppressed finding does not count, and a non-production file
  does not inflate the basis. The non-production filter also takes precedence
  over dependency-graph attribution — an archived seam reports as
  `non_production_excluded`, never silently as `out_of_dependency_graph` — and
  the degraded fallback guidance receipt applies the same filter before
  sorting and truncation, so excluded seams cannot crowd out a production seam
  from the named-evidence list. Findings with no resolvable path are never
  classified non-production (fail closed).
- In CI, the completed diff-scoped raw check owns the required new-gap verdict;
  review guidance is advisory. Timeout, absence, or an oversized guidance pass
  leaves an `incomplete` advisory receipt but adds no independent blocker.
  Actionable raw gaps still block on named file/line/seam evidence when fallback
  guidance can supply it. Missing, stale, malformed, or required-scope partial
  analysis remains `NOT_PROVEN` and blocks, including every limitation that names
  a Rust path. A bounded `language_scope_unsupported` limitation confined to a
  non-Rust file, or RIPR 0.11.0's `language_adapter_unavailable` limitation for
  the named Python-preview absence, does not add a blocker when the required raw
  gap count is zero; its reason remains visible rather than being relabelled as
  clean. Other adapter-unavailable limitations still block. Fallback
  suggested-proof text is generic, not analyzer-derived, and the advisory receipt
  warning says so.
- The raw count remains authoritative in both `enforce-new-ripr` and `enforce`.
  Guidance declaring no changed production files cannot override a positive raw
  count: production exclusions belong to the counted producer basis. Current,
  auditable `static_limitation` cards remain advisory and appear as unspent
  identities in JSON and Markdown. Matching head/base, file/line, or the number
  of guidance cards does not prove that they identify the counted raw findings.
  Until a producer-backed per-finding join exists, the gate grants no
  static-limitation clearing credit (#18412). The full hosted-16619 regression
  retains all three raw blockers and reports zero cleared findings.
- Emits non-blocking warning annotations from `comments[]` only.
- Produces mutation-routing evidence under
  `target/xtask/impacted-evidence/`.
- Uploads the `ripr-pr-evidence` artifact with required-artifact semantics.
- Appends `target/ripr/pr/summary.md` and
  `target/receipts/quality/quality-gate-ripr.md` to the GitHub step summary.
- Queues newer PR heads behind an active RIPR run. RIPR is evidence production,
  so normal synchronization must not terminate the current analysis and turn
  the resulting no-verdict into a false required-check failure. A lane that is
  still externally or manually cancelled remains blocking because it produced
  no proof.

The evaluated `HEAD` in CI is a merge-test ref. It is not silently presented as
the contributor's PR head: PR runs pass both identities to `xtask`, while
`merge_group` runs record a null PR head because one queue ref can contain more
than one PR.

---

## Suppressions

Suppressions live in [`policy/ripr-suppressions.toml`](../../policy/ripr-suppressions.toml).
Each suppression entry should carry:

- `id` — stable identifier
- `kind` — e.g. `generated_or_non_production_surface`
- `paths` and/or `classification` — what to suppress
- `owner` — accountable person/team
- `reason` — why this is suppressed
- `created`, `review_after`, `expires` — lifecycle dates committed with the entry

Lifecycle dates are **advisory**. No quality gate reads them, and a suppression
does not stop applying when `expires` passes; retiring one remains the owner's
call. `cargo xtask ripr-suppression-audit` writes
`target/ripr/suppressions/lifecycle-audit.json` (and `.md`) for owner review
only; that artifact is not an input to any gate verdict.

The suppression file is read by `ripr.toml`'s `[suppressions] path` setting.
The `cargo xtask ripr-pr` and `cargo xtask ripr-plus` wrappers also apply the
same path suppressions when they compute diff-scoped and repo-wide receipts.
Suppressed files are reported separately from active unresolved gaps.

Current suppressed non-production proof surfaces include:

- archived source under `archive/**`;
- generated status docs under `docs/project/status/**`;
- executable editor UX receipt tests under
  `crates/perl-lsp-ux-tests/tests/**`.

---

## Promotion path

| PR | What happens |
|---:|---|
| 1 | Unfiltered ready-for-review workflow routing plus current RIPR receipts; no CI enforcement. |
| 8 | Blocking new-gap gate for diff-scoped RIPR PR evidence and receipt freshness. |
| Later | Total RIPR+ unresolved count reaches zero, then full `quality-gate --mode enforce` becomes blocking. |

This slice blocks new RIPR gaps and stale or missing RIPR proof receipts. It does
not require repo-wide RIPR+ total zero; that remains exception-backed until the
burn-down closes.

---

## Toolchain

`rust-toolchain.toml` pins `1.100.0`. The workflow installs `ripr` `0.11.0` as
the current advisory version for this lane, built from
`https://github.com/EffortlessMetrics/ripr-swarm.git` at revision
`9b9143798615bbf1a14c2dbd23a2359a29942078`.

---

## Same-run verification in CI

Ordinary `ripr-plus --check` still recomputes both repo-wide sensors and compares
the complete receipt. Linux CI uses an explicit same-run path to avoid running
those two sensors again after a successful generation (#19326):

```bash
cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json --checkpoint "$RIPR_FRESHNESS_HANDOFF/ripr-plus-checkpoint.json"
cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json --check-generated "$RIPR_FRESHNESS_HANDOFF/ripr-plus-checkpoint.json"
```

The producer verifies its written bytes against the packet it just computed and
requires unchanged inputs before and after analysis. The later check compares the
receipt digest and bindings for the run token, HEAD/tree/index, all checkout inputs
outside root `.git` and `target`, suppression policy, and RIPR/xtask executables.
Checkpoint production and verification must run from the repository root with an
analysis root that resolves to that same directory. The canonical working
directory is bound because RIPR inherits it when resolving `--root .`. Ordinary
generation and `--check` retain their existing root behavior. The root and policy
argument spellings written into the receipt are also bound, so equivalent paths
with different receipt provenance still require their own matching verification.
It also binds Cargo/Rust/Git environment selectors, ancestor and Cargo-home
configuration, and the selected Git, Cargo and rustc helpers (including the actual
toolchain binary behind a rustup proxy). The CI path requires an absolute,
discoverable Cargo home. Primary hosted steps pin `CARGO_LOG` consistently even
when the build observer is unavailable.
Ignored and untracked inputs are included; source links escaping the checkout are
refused. The bounded walk accepts at most 100,000 entries and 2 GiB of source bytes.
The checkpoint must be a regular file outside the checkout and is never cached or
uploaded. These are same-run checks, not cross-run analysis reuse.

Dependency-cache integrity is an instrument premise inherited from pinned RIPR.
The qualified producer-to-consumer window contains no dependency installation or
cache restore, including commands after checkpoint creation in the producer
step; workflow contracts enforce that order. The checkpoint does not
claim hermeticity if another process changes the registry cache during that window.

A restored receipt must first pass `--check --checkpoint` to recompute the current
answer and compare every byte. Failure invalidates any earlier checkpoint and
does not regenerate or retry. The normal new-gap and quality gates still run.

## Running locally

```bash
cargo install ripr --git https://github.com/EffortlessMetrics/ripr-swarm.git --rev 9b9143798615bbf1a14c2dbd23a2359a29942078 --locked
ripr doctor
cargo xtask ripr-pr --base origin/HEAD --head HEAD --pr-head "$PR_HEAD_SHA"
cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json
cargo xtask ripr-review-comments --base origin/HEAD --head HEAD --pr-head "$PR_HEAD_SHA"
cargo xtask impacted-evidence
cargo xtask ripr-pr-summary
cargo xtask ripr-annotations
cargo xtask quality-gate --mode enforce-new-ripr --ripr-receipt target/receipts/quality/ripr-plus.json --ripr-pr-receipt target/ripr/pr/repo-exposure.json --review-receipt target/ripr/review/comments.json --ripr-base origin/HEAD --ripr-head HEAD --receipt target/receipts/quality/quality-gate-ripr.json --summary target/receipts/quality/quality-gate-ripr.md
cargo xtask ripr-pr --base origin/HEAD --head HEAD --check --pr-head "$PR_HEAD_SHA"
cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json --check
cargo xtask ripr-review-comments --base origin/HEAD --head HEAD --check --pr-head "$PR_HEAD_SHA"
cargo xtask impacted-evidence --check
cargo xtask ripr-pr-summary --check
cargo xtask ripr-annotations --check
cargo xtask quality-gate --mode enforce-new-ripr --ripr-receipt target/receipts/quality/ripr-plus.json --ripr-pr-receipt target/ripr/pr/repo-exposure.json --review-receipt target/ripr/review/comments.json --ripr-base origin/HEAD --ripr-head HEAD --receipt target/receipts/quality/quality-gate-ripr.json --summary target/receipts/quality/quality-gate-ripr.md --check
```
