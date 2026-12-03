# Proof and integration checklist

- [x] Trace the current constructors, lower types, lazy readers, dormant state and adapter ownership on the main revision recorded in [context.md](context.md).
- [x] Specify the private candidate boundary, validation joins, availability and predecessor dispositions, and H01–H12 controls in [acceptance.md](acceptance.md).
- [ ] Obtain the source owner's full snapshot/revision pair, #11595 projection, #7001 operation binding, #7022 validation and #7072 work receipt. Inspect their actual exports and constructors. Reconcile the exact input and failure types with #11604 before wiring any caller.
- [ ] Write H01–H12 against the proposed private constructor. Demonstrate that a credible wrong-subject implementation fails the controls. Keep live routes unchanged throughout #11602.
- [ ] Implement the immutable join; review all constructors and feature combinations for independent AST/error, validation and work inputs. Record public compatibility impact before moving or re-exporting any existing type.
- [x] Check normal full-document edits and stale completion on the existing entry points. In `runtime/text_sync/tests.rs`, `test_did_change_replaces_document_symbols_in_index` checks replacement and `stale_side_effects_never_commit_through_the_real_worker_after_a_newer_edit` checks late effects. In `state/document.rs`, contrast `publish_parsed_if_current_accepts_matching_generation` with the stale expected-generation and mismatched-snapshot-generation cases. These establish baseline behavior only; the new holder needs its own construction tests.
- [ ] Review the H05 swap independently: keep the correct AST and diagnostics and change only the receipt subject. Confirm H07 also refuses an old instance at equal generation. Check architecture/API/docs and the issue's package verification using admitted commands; record any remaining gaps.
- [ ] Hand the verified constructor and exact candidate to #11604. Preserve synchronous didChange fallback and closed-file hover as explicit compatibility consumers when planning adoption. #11602 can close only after holder implementation, discriminating proof and review.

**Scope and stop conditions.** The holder writer owns this contract and its constructor. Projection, validation, parser work, artifact storage, scheduling, atomic acceptance, effects, and provider policy remain with their respective owners. Missing cross-owner evidence blocks implementation that would require locally recreating it. Activation of a cache, adapter cutover, incremental execution, publication or support promotion requires its own issue.


## Predecessor evidence

On the main revision in [context.md](context.md), a local Rust 1.100.0 probe called the production lexer, parser, snapshot constructor and validator. Its full source was `"sub apple { 1 }\n__DATA__\ntrailer\n"`. The probe parsed `code_slice(full)` with `Parser::parse_with_recovery` and used `ParseGeneration::INITIAL` and `ParseSnapshotStrategy::Fresh` in each call to `ParseSnapshot::from_output`.

| Parser input | Constructor source | Argument to `validate_against` | Observed |
| --- | --- | --- | --- |
| Prefix | Prefix | Prefix | Accepted |
| Prefix | Prefix | Full document | Rejected |
| Prefix | Full document | Full document | Accepted, with the same AST as the genuine prefix parse |
| `"sub berry { 2 }\n"` | Prefix | Prefix | Accepted, although its AST differed from the genuine prefix AST |

The latter two cases demonstrate the source/output binding the future holder needs from its parser operation. They do not exercise a holder implementation.

Two local runs of `scripts/cargo-admitted test -p perl-lsp-rs --profile agent --locked --lib --` used the following Rust test filters on the same base. Each command passed its corresponding preflight with Rust 1.100.0.

| Filters following `--` | Result |
| --- | --- |
| `test_did_change_replaces_document_symbols_in_index stale_generation_is_rejected_latest_generation_publishes` | 2 passed, 0 failed |
| `stale_side_effects_never_commit_through_the_real_worker_after_a_newer_edit publish_parsed_if_current stale_job_cannot_publish_into_a_reopened_document_instance test_did_save_identical_text_recovers_after_ranged_violation` | 6 passed, 0 failed |

The second run exercised a valid installation, two generation mismatches, completion after close/reopen, worker effects after a newer edit, and recovery of retained text after a rejected ranged change.
