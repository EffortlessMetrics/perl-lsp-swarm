# Executable prefix and document identity

The complete accepted document belongs to #7302/#7304 and its logical identity constructors to #7652/#7655. At c0f1524410e458fc11ecfcec447d89f3155cb3bd, DocumentState has independently writable text and text_arc. ContentRevision contains a logical source ID and digest, and SourceIdentityEnvelope carries optional evidence. Neither object owns the accepted bytes. Taking either alongside a string would allow the caller to label a prefix with a full document's identity. The semantic snapshot's digest/length input and the token stream's independently validated revision are downstream subjects with different contracts.

The lower seam takes one immutable string and reports what the native marker lexer observed. Its executable bytes borrow that input. It can identify an executable byte stream under a named policy, but cannot issue an accepted document, logical-source, generation, parser-operation, or work identity. The remaining constructor must take the immutable accepted document by itself. It will retain that exact typed subject, call the lexer on its bytes, and compare the retained full subject, including the accepted generation, when validating. It must never reconstruct the complete-document digest. Data-only changes can produce the same parser input in distinct full subjects.

## Caller inventory at the base

| Repository path under crates/ | Calls or exports |
| --- | --- |
| perl-lexer/src/tokenizer/util.rs, perl-lexer/src/api.rs | Lexer marker recognition, split and slice, deprecated marker wrapper, facade |
| perl-parser-core/src/lib.rs, perl-parser/src/lib.rs, perl-parser/src/compat.rs | Parser re-exports of the lexer utilities |
| perl-parser-core/src/syntax/source_context/collector/mod.rs | Marks the data section in the region index |
| perl-lsp-rs/src/util/mod.rs, perl-lsp-rs/src/util_root.rs | LSP re-exports |
| perl-lsp-rs/src/runtime/text_sync.rs | Open/change full parses, incremental initialization, recording and compatibility paths |
| perl-lsp-rs/src/runtime/parse_worker.rs | Queued full parse |
| perl-lsp-rs/src/execute_command/provider.rs | Two command parsing routes |
| perl-lsp-rs/src/runtime/language/hover/closed_file_hover.rs, runtime/language/symbols.rs | Closed-file parse and data section symbol range |
| perl-lsp-rs/src/features/diagnostics/pull.rs, runtime/diagnostics.rs | Pull parse and regex analysis subject checks |
| perl-lsp-rs-core/src/providers/diagnostics/diagnostics.rs, providers/completion/completion/methods.rs | Diagnostic prefix and marker-aware completion |
| perl-lexer/tests | facade_api_completeness, focused_regression_contracts, tokenizer_bridge_coverage_tests, tokenizer_comprehensive_unit_tests, tokenizer_extended_unit_tests, wave_c_collapse_hardening |
| perl-parser/tests, perl-lsp-rs/src | position_tracking_mutation_hardening, execute_command/tests, runtime/stale_previous_break_diagnostics_tests |

Reproduce the inventory with `rg -n '\b(code_slice|split_code_and_data|find_data_marker_byte(_lexed)?)\b' --glob '*.rs'`. Marker token emission is owned by perl-lexer. The syntax region collector, symbol-table prepass and parser-dependent format mode have their own consumers. Do not copy their language rules into a projection scanner.

## Operation and downstream ownership

ParseSnapshot::from_output hashes its source argument independently of the operation that produced the supplied output. validate_against checks that label. A correct projection beside such a snapshot cannot prove the two share an operation. #7001 owns the parser-produced binding, #7022 the validation subject, and #7072/#9444 the work receipt. #11602 joins those results into a private holder. #11604 owns both live callers, #7409 edit application, #11223 artifact reuse, and #5003/#7104/#2508 source-region adoption.

## Adjacent marker authorities

The lexer emits DataMarker in its identifier scanner; the parser token stream maps that token into its own kind. The parser consumes data tokens in its statement and primary-expression modules. Independent product policies also inspect spellings: binary detection (parser-core syntax/source_file), use-lib resolution (perl-module), and the lexer's local-symbol prepass do so for different purposes. None supplies the v1 input revision. Existing semantic_snapshot::ParserInputRevision in perl-lsp-rs-core is a compatibility digest/length record; it cannot mint the native lexer revision or a validated full subject.

## Limits of the strict native policy

The current lexer can enter data mode on an indented marker token and lose subsequent tokens. On this evidence the strict route returns UnsupportedContext. It also refuses parser-driven format words, qualified CORE words, unfused quote operators, slash or shift outside the explicitly supported term/numeric contexts, and unconsumed column-zero assignment tokens shaped like POD directives. This conservatively withholds some valid inputs. The compatibility slice retains its old recovery and prefilter. tokens_examined counts actual lexer tokens through the marker or EOF; it cannot measure internal lookahead, bytes scanned, parser work or savings.

Review controls include CORE::format and CORE::q containing a marker, generic POD running to EOF, and a call to a declared sub with a multiline regex argument. Perl 5.40.1 executed the code after the format/regex/string and reported no open DATA handle for the POD. The initial strict implementation returned a false marker in all four cases. Block-following regexes and quote operators with spaced alphanumeric delimiters supplied two additional false positives. The strict path refuses all six families and retains ordinary numeric division and explicit regex binding as controls. P01 is a bounded fixture claim for this lexer policy.
