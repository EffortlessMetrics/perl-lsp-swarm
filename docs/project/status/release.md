# Release Readiness

> Human-owned release status projection. The live controllers below decide RC scope and freeze.
> Workspace version and crate count are checked by `cargo xtask sync-release-docs`.

## Current Release Call

**Release objective** (2026-12-01): work toward the first publicly verified v0.18 public-beta RC under [#13768](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/13768). Stable publication requires separate authorization.

On December 1, 2026, swarm [`main@da02a99b`](https://github.com/EffortlessMetrics/perl-lsp-swarm/commit/da02a99ba8eb3c5eedebadc9ab14bf49e6be0070) was the development subject. The [public GitHub release record](https://github.com/EffortlessMetrics/perl-lsp/releases) on the `EffortlessMetrics/perl-lsp/master` publication lineage still ended at [v0.17.0](https://github.com/EffortlessMetrics/perl-lsp/releases/tag/v0.17.0).

### Workspace and distribution

**Current release train**: `v0.17.0` — shipped 2026-06-28 as public beta
**Workspace version line**: `v0.17.0`
**Published crate surface**: 34 crates

### RC execution and freeze

- [#4343](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/4343) records standing authorization through `rc_published_verified`. The November 29 execution plan in [#13768](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/13768) selects the public RC version at Gate 4 after occupancy checks. [#16464](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/16464) tracks the current work and its owners.
- On the December 1 check, [#5888](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/5888) still recorded open feature intake (`feature_intake_closed: false`) and no frozen product SHA (`frozen_product_sha: null`). [#16399](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/16399) reconciles work landed on swarm main. [#16465](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/16465) supplies the final live-PR observation and [#16466](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/16466) the CI receipt for the exact source under consideration.
- [#12876](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/12876) tracks the installed native-only Critic proof required for the retained RC claim.
- The `0.18.0-rc.1` preparation at [`f4e32500`](https://github.com/EffortlessMetrics/perl-lsp-swarm/commit/f4e32500b639f858470499ae6104c04e92a3cd3d) from [PR #12426](https://github.com/EffortlessMetrics/perl-lsp-swarm/pull/12426) is historical. [#13768](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/13768) records it as invalidated and non-promotable. The July [scope snapshot](../../releases/v0.18.0-scope.json) records the July 18 admission decision at `16711130210e` with `frozen_swarm_sha: null`. The final freeze decision belongs to [#5888](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/5888).

## Shipped v0.17.0 Closeout

This closeout applies only to the already-shipped `v0.17.0` train; it is not the `v0.18` readiness call.

**Historical release receipt**: GitHub Release `v0.17.0` was published on 2026-06-28 and observed on 2026-07-17 at `ffee2824938f415e54923112c7b79e3f22040699` with seven platform archives, VSIX, `SHA256SUMS`, and SPDX SBOM. Other channels remain independent facts and are not proven by that receipt.

## 0.15.2 Hotfix Receipts (2026-05-26)

- Release notes file: `docs/releases/v0.15.2.md`
- Changelog entry: `CHANGELOG.md` `[0.15.2]`
- Fix: `build_catalog.rs` included in published `perl-lsp-rs-core` package; `cargo install perllsp` restored
- Package-content gate added to CI
- Tag commit: `746edcb78`

## 0.15.1 Receipts (2026-05-26)

- Release notes file: `docs/releases/v0.15.1.md`
- Changelog entry: `CHANGELOG.md` `[0.15.1]`
- Highlights: LSP4IJ inline completion hardening, lean editor mode watcher fix, generation-aware stale-read cancellation (`--runtime-mode e2e`), `perl.explainProviderDecision` execute-command
- Tag commit: `15cbe7e6`

## 0.15.0 Receipts (2026-05-22)

- Release notes file: `docs/releases/v0.15.0.md`
- Changelog entry: `CHANGELOG.md` `[0.15.0]`
- Highlights: JSON-RPC type safety (`JsonRpcId`, `ServerRequestId`), LSP4IJ file-watcher crash fix

## 0.14.0 Prep and Live Receipts (2026-05-12 to 2026-05-19)

- Release notes file: `docs/releases/v0.14.0.md`
- Changelog entry: `CHANGELOG.md` `[0.14.0]`
- Version surfaces: workspace crates, feature catalog metadata, and VS Code extension package staged at `0.14.0`
- Live verification on 2026-05-19 found GitHub Release `v0.14.0` published 2026-05-12 with the VSIX asset attached
- Live crates.io search on 2026-05-19 showed `perl-lsp-rs` and `perllsp` at `0.14.0`; full 31-crate receipt reconciliation remains part of closeout
- Remaining channel checks: release-history gating, release surface verification, release artifact checks, and install/receipts coverage (see [0.14.0 readiness queue](../../releases/0.14.0-readiness.md))

## 0.13.2 Prep Receipts (2026-05-02)

- Release notes file: `docs/releases/v0.13.2.md`
- Changelog entry: `CHANGELOG.md` `[0.13.2]`
- Version surfaces: workspace crates, feature catalog metadata, and VS Code extension package staged at `0.13.2`
- Required pre-dispatch checks: install-surface check, release-history check, installer target-selection self-test, release-note chooser extraction, and version sync

## 0.13.1 Release Receipts (2026-05-01)

- Release-channel hardening landed in `#7676`: Marketplace-safe version handling, independent Open VSX publishing, explicit token/channel status, and CI timeout classification
- Homebrew tap targeting landed in `#7781`: owned `EffortlessMetrics/homebrew-tap`, `Formula/perllsp.rb`, `class Perllsp`, strict release asset validation, and `brew install effortlessmetrics/tap/perllsp`
- Release naming/docs landed in `#7782`: `docs/releases/v0.13.1.md`, concise changelog entry, and public-alpha wording
- Version bump landed in `#7791`: workspace and package surfaces moved to `0.13.1`; release checks reported 32 published crates
- Release orchestration run `25209777861` created tag `v0.13.1` at `6ef20484` and dispatched GitHub Release, crates.io, extension, and Docker workflows
- crates.io publish run `25209810591` completed and verified all 32 crates at `0.13.1`
- GitHub Release run `25209810124` published `v0.13.1` binaries, `SHA256SUMS`, and SBOM; the VSIX was attached after the release object existed
- VS Code Marketplace and Open VSX publish jobs completed independently; the failed attach job exposed a missing `GH_REPO` environment setting and is patched in the follow-up release-hygiene PR
- Homebrew manual bump run `25210359468` reached the owned-tap path but exposed the same missing `GH_REPO` setting for release asset downloads outside the source checkout; the follow-up release-hygiene PR patches that before rerunning the tap bump
- The first patched Homebrew run validated the `v0.13.1` release asset layout
  and checksums, then stopped because `HOMEBREW_TAP_TOKEN` was not configured;
  subsequent tap hardening configured the token, routed formula generation
  through `cargo xtask update-homebrew`, and added public tap smoke coverage for
  the owned `effortlessmetrics/tap/perllsp` path

## Historical 0.12.3 Ship Receipts (2026-04-09)

- GitHub release `v0.12.3` published 2026-04-09 against `cc801735`
- `Release` workflow completed successfully and attached the cross-platform `perllsp` archives plus `SHA256SUMS`
- `Publish VSCode Extension` completed successfully; `perl-lsp-rs` `0.12.3` is live on both VS Code Marketplace and Open VSX
- workspace version line is `v0.12.3`; `check-version-sync` still expects all 140 version sites to agree with it
- crates.io intentionally remains on `v0.12.2` as of 2026-04-09, so docs and install guidance must keep that split explicit

## Component Summary

| Component | Status | Notes |
| --- | --- | --- |
| `perl-parser` | Public beta | Native parser path; shipped component of the public-beta product |
| `perl-lsp` | Public beta | Coverage tracked via `features.toml` |
| `perl-dap` | Preview (Native + Bridge) | Native adapter is present; compatibility path retained |
| `perl-lexer` | Public beta | Context-aware tokenizer; shipped component of the public-beta product |
| `perl-corpus` | Public beta | Corpus counts tracked in computed metrics |

## DAP Stance

Native + Bridge remain preview within the overall public-beta distribution. Hardening preview flows is active work.

## Corpus Tracking Receipts

- **Compatibility baseline (`just corpus-sweep-check`)**: Ubuntu system Perl in [`.ci/parser-corpus-baseline.json`](../../../.ci/parser-corpus-baseline.json) is the "does this still parse what ships on a stock Linux box?" receipt. Current counts live in [`parser.md`](parser.md), not this narrative release note.
- **Ecosystem-breadth baseline (`just cpan-corpus-check`)**: [`.ci/cpan-corpus-baseline.json`](../../../.ci/cpan-corpus-baseline.json) tracks the cached CPAN top-1000 install as the broad ecosystem receipt. The install lane reuses `target/cpan-corpus/.cpanm` so reruns ratchet instead of redownloading from scratch. Current counts live in [`parser.md`](parser.md).
- **Deterministic regression baseline (`just parser-audit`)**: the repo-owned corpus spans [`test_corpus/`](../../../test_corpus/) plus [`crates/perl-corpus/src/gen`](../../../crates/perl-corpus/src/gen). Current clean counts, NodeKind coverage, and GA feature coverage live in [`parser.md`](parser.md).
- **Strict-clean subsets**: `just common-corpus-check` enforces the pinned common manifest, and [`.ci/cpan-corpus-manifest.txt`](../../../.ci/cpan-corpus-manifest.txt) carries the CPAN known-clean set checked inside `just cpan-corpus-check`. Current strict-clean counts live in [`parser.md`](parser.md).
- **Automation discipline**: the post-merge CPAN workflow now refreshes both the full baseline receipt and the ratcheted manifest, then reruns the CPAN gate before attempting to commit either artifact.
- **Cadence discipline**: the three baselines do not need identical refresh dates; use [`parser.md`](parser.md) and the [`.ci/`](../../../.ci/) receipts for current baseline dates.

## Coverage Baseline Receipts (2026-03-17)

- Path-aware `cargo llvm-cov` workspace summary established a production-code baseline of:
  - `44.7%` lines (`44,200/98,811`)
  - `46.9%` functions (`3,921/8,353`)
  - `42.6%` regions (`68,424/160,806`)
- Tests, benches, examples, `archive/`, and embedded tree-sitter crates excluded

## Index State Machine Receipts (2026-02-16)

`just ci-gate` plus targeted state-machine tests and workspace benchmarks validated transitions, instrumentation, and caps.

---

*Earlier receipts retain their own observation dates. The RC projection was checked December 1, 2026.*
