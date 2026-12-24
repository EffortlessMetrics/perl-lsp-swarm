# Native Queue Replacement Checklist

Use #19326 for the replacement design, #17080 for the source/settings transaction,
and #10065 for installed acceptance. #19394 owns this checklist repair; #17073
owns alignment of the instructions agents actually load.

An already active queue does not prove that the replacement is installed. The
dated observation below records what was read. The desired mapping and unchecked
replacement work describe what remains to be delivered. This file is not a
settings payload or a source of live authorization.

## Observed baseline

<!-- queue-observation -->
```json
{
  "observed_at": "2026-12-12T17:39:30Z",
  "source_sha": "725f865198ec968408106ca7ac74046f7d6f6165",
  "main_ruleset_id": 16664791,
  "queue_ruleset_id": 17372329,
  "main_enforcement": "active",
  "queue_enforcement": "active",
  "required_context_count": 4,
  "required_status_checks": [
    {"context": "Compile All Targets (bit-rot guard)", "integration_id": 15368},
    {"context": "Conflict marker check", "integration_id": 15368},
    {"context": "Perl LSP Rust Small Result", "integration_id": 15368},
    {"context": "ripr+ New Gap Gate", "integration_id": 15368}
  ],
  "check_response_timeout_minutes": 180,
  "complete_effective_protection": false,
  "unavailable_reads": ["Classic main branch protection returned HTTP 403 through the available connection."]
}
```

The observation is dated, not automatically current. Re-read the complete effective
protection union, including inherited rules and classic protection, before apply.
An unavailable read is unknown, not evidence that a rule is absent. The observed
queue uses SQUASH/ALLGREEN, build/min/max entries 1/1/1 and a three-minute stored
wait. Those values are an observation, not a permanent policy in this guard.

Source receipts: [main ruleset](https://github.com/EffortlessMetrics/perl-lsp-swarm/rules/16664791),
[queue ruleset](https://github.com/EffortlessMetrics/perl-lsp-swarm/rules/17372329),
and [inspected source](https://github.com/EffortlessMetrics/perl-lsp-swarm/commit/725f865198ec968408106ca7ac74046f7d6f6165).

## Desired replacement

The target required context is `Perl LSP CI Result` from Actions App `15368`,
plus native queue enforcement and retained independent protections. Its PR phase
means compiler-free admission; its actual-G phase means all selected mandatory
proof passed. Admission is not product qualification. The observed old contexts
are removed only in #17080's guarded transition, without fake success aliases.

Installed acceptance requires that correctly bound Result within the complete
observed set; independently retained required contexts may remain. The four
replaced context names are `Compile All Targets (bit-rot guard)`, `Conflict marker
check`, `Perl LSP Rust Small Result` and `ripr+ New Gap Gate`. Their unique retained
properties move into the Result's selected proof, including conflict detection;
their old names must be absent after the guarded transition. This is an explicit
replacement-policy requirement, not a fixed total context count.

Record an observed unbound context with `integration_id: null` rather than
inventing an App identity or omitting the field. An unbound or wrong-App
`Perl LSP CI Result` cannot establish installed acceptance.

Actions App identity does not attest immutable workflow source. Review the
actual producer, its policy and the complete selected-obligation wiring. A
separate required-status rule in the queue ruleset is not necessary merely to
repeat a requirement in another applicable ruleset.

## Before first replacement PR

- [ ] <!--precondition:reviewed-source--> The reviewed complete candidate contains cheap native PR admission, actual-G execution and the strict Result, together with retirement of candidate-owned broad PR/main roots. An admission-only seed is insufficient.

- [ ] <!--precondition:ruleset-contexts--> Obtain fresh complete effective protection readback and the prior/desired/rollback mapping of required_status_checks. Keep native queue enforcement and independent protection throughout; an unresolved 403 blocks settings apply, not independent source work.

- [ ] <!--precondition:first-event-control--> Before opening that PR, contain and read back trusted-base compilers non-rust-policy.yml (346889402) and semantic-close-containment.yml (340186408). Candidate source cannot suppress their pull_request_target event. Restore only adapted compiler-free controls.

- [ ] <!--precondition:traffic-hold--> Identify the supported non-canary traffic hold and read it back. Reconcile existing queue entries, pending auto-merge, in-flight groups, retry callbacks and generated dispatches before settings changes. Disable versus cancel are separate operations; build concurrency zero is not an admission freeze or a drain.

- [ ] <!--precondition:shared-producer--> The new worker and Result agree on every selected obligation. Missing commands, omitted suites, unexpected skips, zero-case execution and compile-only runtime claims are NOT_PROVEN. #9151 accounts for retained, scoped, deferred and retired properties.

- [ ] <!--precondition:merge-group-head-sha--> Every selected source checkout resolves the exact github.event.merge_group.head_sha on merge_group. An explicit SHA or the verified event GITHUB_SHA may supply that identity; resolving an ephemeral branch by github.ref_name is insufficient.

- [ ] <!--precondition:queue-timeout--> Bind check_response_timeout_minutes and worker timeouts to the selected execution envelope, including cancellation and teardown. The historical 150-minute proposal and observed 180-minute value are not permanent floors. Under 20 total runner-minutes remains the separate economic target.

## Protected replacement canary

These observations follow the guarded mapping switch. They are not prerequisites
to publishing source or registering the genuine cheap admission result.

- [ ] <!--precondition:singleton-canary--> Read back a singleton G with exactly one permitted pull request, its reviewed head and complete merge_group membership. max_entries_to_build limits concurrent builds, not membership; the stored queue shape alone does not prove a singleton.

- [ ] <!--precondition:negative-g--> The reviewed inert negative canary fails the new required Result on actual G and cannot land. Unexpected landing is failed enforcement: hold further admissions, retain evidence and repair through the protected route.

- [ ] <!--precondition:positive-g--> After repair and review, fresh cheap admission leads to complete selected proof on the new actual G and protected landing. Record H, B, G, run/attempt, source/policy and M/composition; no broad main or callback replay follows.

## Acceptance record

Replacement status: **planned**.
Native acceptance: NOT_PROVEN.
Accepted source: NOT_PROVEN.

The observation of an active incumbent queue does not mark replacement items
complete. Record `installed` only with fresh complete protection and all current
preflight and native canary evidence. Link the #10065 evidence for the installed
source/settings generation in a dated issue-comment receipt and record its full
accepted source SHA. The accepted source must match the observation; a local
guard pass is not native proof.

## Rollback

Hold admissions and preserve the original failure. Restore a reachable matched
producer before restoring its required name, with native queue enforcement and
independent protections retained. Separate source/settings writes are not atomic.
If a rollback would restart prohibited ordinary product builds, keep traffic held.

Update the dated observation and current replacement status after readback. Keep
prior canary and failure receipts as historical evidence; they do not establish
acceptance for a different restored generation. Clearing current completion marks
does not erase those receipts. Do not blindly restore the old disabled/60 settings
from #19702's December 5 activation record.

## Historical title-producer decision

On November 11, the steward decision was to supersede #19257, keep `1ec099411`
on main and perform no revert solely to activate the queue. #19332 replaced the
commit-to-PR association algorithm; a tip PR parsed from head_ref still does not
establish arbitrary complete group membership. Preserve useful title predicates
through #18255. This history is not an instruction to disable today's queue.

## Guard

`scripts/ci/test_merge_queue_activation_checklist.py` checks phase placement,
marked obligations, a dated internally consistent observation, and the distinction
between observed queue state and replacement acceptance. Its negative controls
reject missing evidence fields, duplicate records, misplaced canaries and an
installed claim with incomplete protection or unchecked proof.

Scope boundary: the guard reads this file only. It does not query GitHub, verify
that the recorded observation is true or current, prove the native canary, or
change settings. It must permit a later truthful observation without hardcoding
today's context count, timeout or queue state as permanent policy.
