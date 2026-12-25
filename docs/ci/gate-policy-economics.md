# Gate Policy ↔ Lane Economics Cross-Reference

> **Context**: This document is part of perl-lsp's [Industrialized AI](why-industrialized.md) CI architecture. The choices here are responses to operating at 1000+ PRs/day, not premature optimization.

`.ci/gate-policy.yaml` defines **what executes**; `policy/ci-lanes.toml` defines **what
it costs and why**. This doc is the cross-reference between the two. The mapping
itself lives in `.ci/gate-policy.yaml`: each gate block carries a `lanes: [...]`
field, which is the single owner of that gate's lane assignment.
`scripts/ci/validate_gate_lane_mapping.py` derives the mapping from it and
checks it, and this doc's lane table, by running:

```bash
python3 scripts/ci/validate_gate_lane_mapping.py
```

> Companion: [policy-ledgers.md](policy-ledgers.md), [pr-plan.md](pr-plan.md),
> [ci-actuals.md](ci-actuals.md).

---

## Why this exists

The two files have orthogonal concerns:

| `.ci/gate-policy.yaml` | `policy/ci-lanes.toml` |
|---|---|
| Per-gate definitions | Per-lane economics |
| Tiers (`pr_fast`, `merge_gate`, …) | Bands (`default`, `elevated`, …) |
| `command`, `timeout_seconds`, `budgets.max_duration_ms` | `base_lem`, `runner`, `default_pr` |
| Source-of-truth for execution | Source-of-truth for cost forecast |

Without a cross-reference, the planner's lane forecast can drift from the gate runner's
actual behavior. The validator script ensures every gate has a known lane home; if a new
gate is added without a mapping, the validator flags it and forces an update to either
the lane policy or the validator's mapping table.

---

## Mapping rule

Many gates roll up under a single lane (e.g. all `pr_fast` gates contribute to the
`pr_smoke` lane's LEM). The mapping is therefore many-to-one for most lanes, but a small
number of gates (e.g. `lsp_tier_a`) span two lanes.

Current state — regenerate with `python3 scripts/ci/validate_gate_lane_mapping.py --strict`,
which is the authority for these counts. Last refreshed 2026-11-04
(baseline-canonicality gate in the merge-gate meta shard; #18736):

- 99 gates in `.ci/gate-policy.yaml`
- 26 lanes in `policy/ci-lanes.toml`
- 99 / 99 gates have at least one lane mapping
- 0 gates point at a non-existent lane

---

## Lane → gates

| Lane | Gates |
|---|---|
| `pr_smoke` | `fmt`, `release_history`, `readme_heading_check`, `publish_closure`, `publish_manifest_check`, `layer_check`, `published_crate_count_pr_fast`, `release_history_check`, `source_commit_api_check`, `serial_test_ratchet`, `regex_static_ratchet`, `clippy_scoped`, `unit_scoped`, `check_tests_scoped`, `policy_checks`, `workflow_audit`, `nested_lock_check`, `unit_routed_full`, `unit_routed_full_build`, `clippy_tests_kernel`, `ci_subject_digest_oracle`, `unit_control_plane_bins`, `inline_completion_registration`, `lsp_registration_contract`, `lsp_capability_snapshots`, `inline_completion_core`, `inline_completion_quality_receipt`, `ignored_tests_check_refs` |
| `merge_gate_shards` | `clippy_core`, `unit_core`, `perl_token_leaf_contract`, `public_api_baseline_canonical`, `release_history_domain6_rerender`, `clippy_full`, `unit_foundation_full`, `unit_parser_stack_full`, `parser_integration`, `parser_behavior_proof`, `unit_analysis_full`, `unit_lsp_core_full`, `unit_lsp_full`, `unit_dap_support_full`, `pending_parse_freshness`, `pull_diagnostics_freshness`, `must_context_check`, `docs_agents_contract_workflows`, `doctest_contract_proof`, `doctest_enforcement`, `common_corpus_clean`, `parser_corpus_ratchet`, `cpan_corpus_ratchet`, `parser_audit_closeout`, `v2_parity`, `v2_bundle_sync`, `agent_context_coverage`, `non_rust_inventory_check`, `completion_candidate_ledger`, `lint_policy`, `msrv_authority_sync`, `compiler_concept_ledger`, `compiler_proof_policy`, `compiler_concept_proof`, `compiler_performance_receipt_contract`, `kubernetes_dap_profiles`, `postfix_capability_closure`, `release_trust_invariants`, `agent_ledgers_validate`, `unsafe_prod_check`, `code_action_generation_ledger`, `source_commit_api_check`, `serial_test_ratchet`, `regex_static_ratchet` |
| `check_all_targets` | `compile_all_targets` |
| `conflict_markers` | `check_conflict_markers` |
| `ux_tests` | `lsp_smoke`, `lsp_tier_a` |
| `docs_gate` | `adr_link_check`, `docs_build` |
| `release_check` | `release_build`, `version_sync`, `sbom_verify`, `determinism_check`, `inline_completion_binary_smoke` |
| `security_audit` | `security_audit` |
| `mutation` | `mutation`, `corpus_validation`, `corpus_sweep` |
| `fuzz` | `fuzz` |
| `coverage` | `coverage` |
| `real_repo_latency` | `benchmarks`, `lsp_tier_a`, `lsp_tier_b` |
| `perl_version_matrix` | `full_matrix` |
| `commit_checks` | `staged_tree_identity`, `whitespace_check`, `conflict_markers_staged`, `staged_exec_mode_policy`, `staged_config_syntax`, `forbidden_machine_paths`, `staged_oversized_or_binary`, `changie_fragment_staged`, `rustfmt_staged`, `from_raw_staged` |

Lanes without any gate mapping today: `pr_plan`, `draft_guard`, `preflight_latest`,
`merge_gate_aggregate`, `lsp_memory_smoke`, `windows_guardrails`, `ripr_advisory`,
`memory_plateau`, `vscode_smoke_matrix`, `vscode_installed_first_hour_windows`,
`droid_auto_review`, `critic_rule_proof`.
These either have no `.ci/gate-policy.yaml` entry (workflow-level controls, not
gates) or run under standalone workflows.

Advisory applies to registration, not to readers. The required
`Perl LSP Rust Small Result` context consumes `CI Gate shard` results from
`main` through the main-red refusal (`scripts/ci/main_red_refusal.py`, probe
step in `.github/workflows/em-ci-routed-rust.yml`), so a shard red on `main`
blocks the required lane even though no `CI Gate shard` context is itself a
required check. See
[Merge-ready protocol → the main-red refusal](./merge-ready-protocol.md#the-main-red-refusal-makes-advisory-gate-shards-de-facto-required-16196).

The two lists above partition the lane set: 14 mapped + 12 unmapped = 26 lanes,
matching the count block. Both are checkable against
the `lanes:` fields in `.ci/gate-policy.yaml` (via `scripts/ci/validate_gate_lane_mapping.py`) and `policy/ci-lanes.toml`; if the
arithmetic stops reconciling, this page has drifted from its stated authority.

---

## What this PR does not do

- Does **not** keep a second copy of the mapping in the validator script. The
  `lanes:` field in `.ci/gate-policy.yaml` is the only place a gate's lane is
  declared (#19553); the gate runner's serde structs ignore the extra key.
- Does **not** create a separate workflow or branch-protection context for
  `clippy_tests_kernel`. The gate runs inside the existing advisory `pr-smoke`
  invocation; its `required: true` setting is enforced by the pr-fast runner,
  not by GitHub branch protection.
- Does **not** require running the validator in CI yet. Run it locally if you change
  gate-policy or lanes; it will catch drift in seconds.

---

## How to extend

When you add a new gate to `.ci/gate-policy.yaml`:

1. Add a `lanes:` field to the gate's block in `.ci/gate-policy.yaml`, naming
   lane keys from `policy/ci-lanes.toml` (a flow list; use two entries when the
   gate runs in two lanes):
   ```yaml
   - name: your_new_gate
     tier: pr_fast
     lanes: [lane_id_from_ci_lanes_toml]
   ```
2. Add the gate to its lane's row in the lane table above.
3. If the gate depends on another gate, record that in
   `.ci/gate-shard-execution.json` (`requires`); dependencies are not lane data,
   and the validator rejects execution rows that name a gate absent from the policy.
4. Run `python3 scripts/ci/validate_gate_lane_mapping.py` to confirm.

When a gate runs inside an existing workflow lane, map it to that lane rather than
creating a duplicate economics row. When you add a new lane to `policy/ci-lanes.toml`
and want one or more gates to roll up under it, set those gates' `lanes:` field in
`.ci/gate-policy.yaml`. The lane key in `ci-lanes.toml` is the `lanes:` value.
