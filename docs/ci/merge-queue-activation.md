# Merge Queue Activation Checklist

Queue ruleset `17372329` is a steward settings action; no repository job enables or disables it. This checklist separates what must be true **before** the queue is enabled from what can only be observed **after** a real native merge group exists. Requiring a native group before activation is circular, so post-activation obligations gate *widening* the queue (batching, retiring duplicate CI), not turning it on at singleton size.

Each precondition bullet carries a stable marker (`<!--precondition:...-->`). `scripts/ci/test_merge_queue_activation_checklist.py` fails if a bullet is removed, gutted, or moved to the wrong phase, so the guard is structural, not a string search over the prose.

## Pre-activation

- [x] <!--precondition:superseded-producer--> The `merge_group` title producer does **not** rely on commit-to-PR association. #19257's algorithm is superseded: a real native RIPR singleton G had zero commit-to-PR associations while its H identified the PR. #19332 replaced it (#19261's intent): `merge-group-title-check.yml` resolves the PR from `gh-readonly-queue/<base>/pr-<N>-<base_sha>` in `head_ref` and fails closed. That name identifies only the tip PR, so batching above one entry needs non-tip membership first.

- [x] <!--precondition:ruleset-contexts--> Required contexts come from main ruleset `16664791` (active), which requires exactly five contexts bound to the GitHub Actions App (15368): `Compile All Targets (bit-rot guard)`, `Conflict marker check`, `validate-title`, `Perl LSP Rust Small Result`, `ripr+ New Gap Gate`. Queue ruleset `17372329` carries no `required_status_checks` rule — only `merge_queue` — so the queue waits on the five main contexts, each of which has a direct `merge_group` producer. Folding them into one App-owned aggregate is follow-up work (#19326), not an activation precondition. `Gate Enforcement Contract` is repository policy (#19258) but is **not** installed on `16664791`.

- [x] <!--precondition:shared-producer--> The local gate and CI invoke the same required-merge-surface commands (`scripts/ci/required-merge-surface.sh`), and a missing command or filtered step is `NOT_PROVEN`, not green.

- [x] <!--precondition:merge-group-head-sha--> Every required context that checks out source on `merge_group` resolves to the group head, and none resolves the ephemeral queue branch through `github.ref_name`. `Conflict marker check` pins `github.event.merge_group.head_sha` explicitly (#19388), after its first native run failed on the queue ref. `Compile All Targets (bit-rot guard)`, `Perl LSP Rust Small Result` and `ripr+ New Gap Gate` use the default checkout of `GITHUB_SHA`, which is the group head on `merge_group`; RIPR additionally asserts its subject through `scripts/ci/require-ripr-subject.sh`. `validate-title` does not check out source.

- [x] <!--precondition:queue-timeout--> `check_response_timeout_minutes` exceeds the slowest required root's observed wall time with margin. `ripr+ New Gap Gate` alone measured 48–72 minutes, so the stored 60 fails most groups; set at least 150 before enabling. Set to 180 on 2026-12-05 (read back 21:05:41Z), against 29–69 minute `CI` and 38–52 minute `ripr` wall times on the five preceding main pushes.

## Post-activation canary

- [ ] <!--precondition:singleton-canary--> The canary is a **singleton G**: exactly one pull request is queued, and the resulting `merge_group` G is read back and confirmed to contain that one PR. `max_entries_to_build=1` limits concurrent builds, not group size, so it does not by itself guarantee a singleton. Raise concurrency only after B/G trust and group composition handle speculation.

- [ ] <!--precondition:exact-h-receipt--> A complete exact-H admission receipt exists for a real native G: every required context concluded on G's `head_sha` from the Actions App, and the landed squash matches G's tree.

## Activation record

Queue state: **enabled**. Live read-back on 2026-12-05T21:05:51Z: `enforcement: active`, `check_response_timeout_minutes: 180`, SQUASH, ALLGREEN, build/min/max entries 1/1/1, 3-minute minimum wait; `GET /rules/branches/main` lists `merge_queue`. Prior state was `disabled` with a 60-minute timeout; rollback re-applies it. The post-activation canary is this record's own landing PR (#19702).

Update this line in the same change that records an activation or rollback, with the read-back time and the stored queue parameters. The guard checks that exactly one state is recorded; it cannot read the live setting.

## Guard

`scripts/ci/test_merge_queue_activation_checklist.py` asserts this file exists, that each precondition bullet sits under its phase heading with exactly one stable marker and its load-bearing phrases, and that exactly one queue state is recorded. It does not enable or disable the queue. Deleting a bullet, moving one to the other phase, or gutting its prose fails the guard; a file that merely contains the key phrases does not pass.

Scope boundary: the guard reads this file only. It does not query the live rulesets, does not verify that the prose is true, and cannot detect a settings change. Those are steward actions with their own read-back.

## Reverting #19257

Reverting #19257 is a **steward decision**, not an activation step. Steward direction at 2026-11-11T05:16Z: supersede the algorithm, keep `1ec099411` on main, no revert, because live exposure is nil and the defect fails closed. #19332 has since replaced the algorithm, so no revert is needed for activation.
