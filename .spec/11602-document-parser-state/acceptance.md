# Construction and refusal contract

## Handoff to the full-parse adapter

The #11604 adapter captures one request before parsing: logical source, accepted instance, client version, internal generation, immutable full source and revision, canonical executable projection/input revision, parser implementation/configuration, and operation request. Bind the client version and generation to the event that accepted these bytes. A rejected change may advance the observed version and invalidate the old generation while retaining last-good text. A document awaiting full sync cannot supply a new parse candidate from that combination. The holder constructor consumes that captured subject and the parser-owned result of that operation (snapshot, validation and work). It returns a private immutable candidate or a typed construction failure. Names and argument packing depend on the upstream APIs. Never accept independent AST, errors, tier, synthesized receipt or mutable document state as input.

1. Check supported schema/instrument state and provenance. Bind the full bytes and revision to the requested source/root, lifetime and generation.
2. Bind the projection to that same full subject. Validate both its parser-input revision and its range policy. For native prefix length N, input bytes equal the full document's first N bytes; the lexer owns the boundary. Parser byte offsets transfer only across this prefix, including its end position. Text after N remains available for full-source analysis. A future virtual or mapped input requires its own supported mapping.
3. Bind the snapshot to this input revision and the requested parser, configuration and operation. Check the canonical validation and work subjects against the same operation/output. Preserve strategy, completion, diagnostics and evidence references. A digest and parser generation alone cannot establish this join.
4. Project availability and predecessor disposition from the verified inputs. Expose no operation for installation, acceptance, sink completion or readiness. Once the adapter has a candidate, #7375 owns acceptance, #7379 governs effects and #7246 owns final convergence. #11223 owns reusable artifacts; #7247 owns predecessor use.

## Provider availability

| Evidence | Projection |
| --- | --- |
| Validated clean terminal, supported subject, AST available | `exact_current_candidate` |
| Validated recovery with permitted partial AST | `partial_recovered_candidate`, carrying recovery limitations even when no diagnostic is displayed |
| Verified parser-domain result with no usable AST, where the lower contract permits it | `minimal_or_ast_unavailable`, retaining the original terminal reason |
| Explicit cancellation, budget exhaustion or catastrophe | `cancelled`, `budget_exhausted` or `catastrophic` respectively, even if an AST exists |
| Invalid evidence, unknown required schema, missing validation or instrument failure | Refuse candidate construction; report `invalid_or_not_proven` to the caller |

Each returned view carries the terminal reason, limitations, validation and both subjects. Classify explicit terminal failures first. Guarded, binary, template and oversized documents follow the existing lifecycle route outside the parser. A successfully constructed holder with a pending required effect still cannot make the document ready.

## Eligibility for a later operation

Record `eligible_exact` for a validated supported predecessor. A later subject with identical parser input may be an `eligible_parser_input_unchanged_candidate` only after the canonical relationship between those subjects is established. Keep eligibility bound to the compared subjects. Changed source generation after undo cannot silently reuse old state as current. Distinguish `unavailable_terminal`, `unavailable_projection`, `unavailable_configuration`, `unavailable_validation`, `unavailable_wrong_instance_or_generation`, `unsupported` and `not_proven`. Eligibility grants neither an edit mapping nor a reusable artifact.

## Contract tests to write before production types

Use one coherent operation from the real constructor as the positive control. In each negative control, vary only the indicated relationship. These cases specify future tests.

The current lower API permits the specific H01 mutation `ParseSnapshot::from_output(labelled_source, generation, strategy, output_from_other_source)`. Validate against the labelled source and compare with a genuine parse of that source. Choose distinct equal-length clean programs and inspect an AST payload such as the identifier, so plausible geometry and completion cannot hide the wrong parse. The future holder must consume evidence of the actual operation/input binding.

| ID | Fixture or mutation | Required observation |
| --- | --- | --- |
| H01 | Whole input, lexed `__DATA__` and `__END__`, marker on the first line, marker-looking text in a string. Pair a prefix output with the whole document as parser input. | Correct lexical projections construct; mixed source fails. Full-source offsets into data do not become parser ranges. |
| H02 | Edit only trailing data; separately edit and undo to identical bytes, then swap in the earlier projection. | Each new coherent generation constructs. Both swaps fail even when parser input is identical. Reject an invalid change at N+1 with retained N text; allow a subsequent valid full replacement to supply a new coherent subject. |
| H03 | Recovered parse with suppressed/empty displayed diagnostics. Compare a clean parse with an advisory. | Preserve the two typed completions and their different limitations. |
| H04 | Cancelled, exhausted and catastrophic parser responses carrying plausible output. | Preserve each terminal reason and refuse ordinary predecessor eligibility. |
| H05 | Same bytes in another logical source/root; separately swap parser implementation, configuration, operation, validation and work receipt. | Each mismatched join fails, including two operations on identical source. |
| H06 | Request a compatibility tier from a terminal or partial result. | Original reason, validation and limitations remain available; degraded output cannot authorize full semantics. |
| H07 | Close/reopen identical URI/version/bytes, then complete an operation from the closed instance. | Reject the cross-instance join. For a coherent old holder the separate currentness gate rejects installation. |
| H08 | Replace native prefix policy with unsupported mapping, unavailable projection or an unknown schema. | Refuse the join before transferring any range. |
| H09 | Request a lazy view using newer full text and the prior snapshot, then inspect regions after a marker. | Cross-generation view is impossible or refused. Full-source region classification remains distinct from parsed coverage. |
| H10 | Supply opt-in incremental state or independently assembled AST/errors instead of the canonical parser operation. | The constructor API provides no such path; scan production constructors and their feature gates. |
| H11 | Coherent candidate with a required effect pending; guarded document with no parser invocation. | Constructing a holder cannot establish readiness. The lifecycle may clear stale effects and report a guarded document after the required effects complete without constructing any holder. |
| H12 | Drop the required instrument/validation record or substitute failure for observed completion. | Return typed failure; do not synthesize a clean or minimal parse. |

If the implementation introduces an internal wire representation, require a deterministic round trip and reject unknown required schema versions. Otherwise keep the candidate private and in memory.
