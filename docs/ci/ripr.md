# ripr — Static Oracle-Gap Detection

RIPR is static mutation-exposure analysis. It identifies weak test oracles.
Runtime mutation tests remain the empirical backstop. See
[the workflow](../../.github/workflows/ripr.yml),
[the verification ladder](verification-ladder.md) and
[the suppression policy](../../policy/ripr-suppressions.toml).

## Current routing posture

The replacement in #16126 deliberately reduces pre-merge detection. Ordinary
PRs, merge groups and main pushes do not run full RIPR analysis. Merge
qualification still selects the actual integration, evidence and suppression
contract tests on affected changes. A green merge does not imply an analyzed
or clean repository. RIPR+ total zero remains a burn-down target.

The former required context remains authoritative until the protected
#17080 cutover. The workflow change alone cannot activate the replacement.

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

- Monday at 11:23 UTC on the default branch, or explicit
  `workflow_dispatch` with `seed_cache=true` on canonical main/master.
  Select a campaign after analyzer, suppression or policy changes. Both paths
  use the immutable event SHA and a single Ubuntu worker for at most
  90 minutes. One campaign may run and one replacement may wait. GitHub
  coalesces older pending requests. An active campaign is never cancelled by
  a newer request. The scheduled success callback alone can propose badge
  changes. It consumes the same run attempt, head and versioned receipt.
- Retain `ripr-campaign-<attempt>-<sha>-<clean|findings>` for 30 days.
  Run `python3 scripts/ci/ripr_campaign_status.py` to see the newest requested,
  newest completed and newest clean analyzed subjects. Missing, expired,
  cancelled, malformed and failed evidence cannot establish clean status.
  A completed subject older than eight days is stale. Inspect the linked run
  and re-request a campaign if no recent result exists.
- The CI maintainer owns overdue and failed runs. Inspect the receipt's
  `top_active_files` and `top_active_gap_kinds`, open or update a defect
  linked to #16126 with SHA, run URL, evidence and explicit severity, and
  assign a product owner. Escalate release-impacting findings to that owner
  before release. Add a regression test or repair the selector when the
  missing property belongs in qualification. The issue stays open until
  verified on a later analyzed subject.
- A manual diagnostic with `seed_cache=false` needs both `base_sha` and
  `head_sha`. It runs the retained differential diagnostic and does not
  establish a weekly campaign result.

## Behavior

The weekly campaign uses `cargo xtask ripr-plus` once, validates the fresh
packet's schema, source and raw counts, then uploads the baseline and badge
producer. Actionable findings remain distinct from instrument failures.
The following applies to the retained manual differential diagnostic.

- The historical gate classifies platform teardown with
  `scripts/ci/classify-ripr-lane-termination`. A genuine gap receipt remains
  a failure. A positive teardown marker yields `classification=infra-no-proof`.
  Automatic retry is retired. A manual rerun must retain the requested input.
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
- In an explicit diagnostic, the completed diff-scoped raw check owns its new-gap verdict.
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
- Keeps active diagnostics isolated from campaign coalescing. Cancelled
  or interrupted diagnostics establish no proof. Historical PR and group
  operand forms remain covered by integration tests for rollback.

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

## Policy changes

Any restoration of mandatory repository scans needs a fresh coverage and
cost decision, a reachable protected producer, and a coordinated ruleset
transition. Advisory campaign findings have no retroactive merge effect.

## Toolchain

`rust-toolchain.toml` pins `1.100.0`. The workflow installs `ripr` `0.11.0` as
the current advisory version for this lane, built from
`https://github.com/EffortlessMetrics/ripr-swarm.git` at revision
`9b9143798615bbf1a14c2dbd23a2359a29942078`.

---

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
