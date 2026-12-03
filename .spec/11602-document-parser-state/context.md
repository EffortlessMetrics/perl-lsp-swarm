# Document parser state for one accepted source generation

[#11602](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/11602) owns the private LSP holder. [#11604](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/11604) will construct it on the synchronous open and full-parse worker paths. This packet specifies that handoff against main at `c0f1524410e458fc11ecfcec447d89f3155cb3bd`. The holder and its contract tests remain to be implemented.

## Where the subjects diverge

In [text_sync.rs](../../crates/perl-lsp-rs/src/runtime/text_sync.rs), didOpen parses the executable prefix under a retained regex session. It passes the full text, AST and side-channel errors to `ParsedSnapshot::from_parse_result`, then attaches regex analysis. Synchronous didChange has another copy. The [worker](../../crates/perl-lsp-rs/src/runtime/parse_worker.rs) takes immutable job text, a generation number and a generation handle. It parses the prefix off-lock, constructs the same legacy result from full text and checks handle identity and generation on installation. [Closed-file hover](../../crates/perl-lsp-rs/src/runtime/language/hover/closed_file_hover.rs) independently builds a generation-zero result. That path has no open-document instance.

For example, editing only the last line of `"1;\n__END__\nalpha\n"` changes the full revision without changing the executable bytes. Both ASTs may correctly describe `"1;\n"`. The old constructor takes no projection or operation identity with which to distinguish their origins.

## Inventory and disposition

[DocumentState and ParsedSnapshot](../../crates/perl-lsp-rs/src/state/document.rs) own the following compatibility surfaces. The public state module re-exports these types. Preserve its existing API during the private holder introduction.

| Fields or accessors | Current writer and readers | Disposition |
| --- | --- | --- |
| `rope`, `text`, `text_arc`, `line_starts`, `version`, `full_sync_required` | Open/change and resync maintain text, position mapping and client ordering. On a rejected change, the version can reflect a message newer than the retained text. Guarded opens use `runtime/text_sync/document_state.rs`. | The source owner supplies one immutable accepted full-document snapshot. A guard can clear old effects without constructing a parser result. |
| Document `generation`, `incarnation`, `parsed`; snapshot `generation` | `current_parsed` gates freshness, `latest_parsed` can return superseded work, `publish_parsed_if_current` checks expected and snapshot generations. The worker also compares instance handles. | Capture the source lifetime and generation before parsing. Equality with an expected immutable subject is a constructor check. Installation and later sink checks stay with their current owners. |
| `source`, `content_hash` | Constructor retains full text and hashes it locally. Source-region and semantic readers use it. | Project full text from its owner. Give parser ranges a separate input revision and range relationship. A process-local hash cannot join the subjects. |
| `ast`, `parse_errors`, `parse_errors_arc`, `degradation_tier` | Constructor derives tier from AST presence and blocking errors. Navigation, diagnostics, code actions and readiness consume these facts. | AST and ordered diagnostics come from the same parser output. A future compatibility tier projects validated terminal state with its limitations. No independent AST/error writer. |
| `parent_map` | Built eagerly from the AST at construction, read by navigation. | Bind to the exact validated AST. Its raw-node relationships require that AST's lifetime. |
| `regex_analysis` | `with_regex_analysis` attaches retained same-parse data; push/pull diagnostics read it. | Bind retention to the operation and input. Preserve unavailable retention; a second parse cannot supply it. |
| `semantic_analyzer`, `type_environment` | Hover requests both; completion also reads inferred types. First uses AST and source, second uses AST. | Generation-bound compatibility views. Require a permitted AST and an explicit input/full-source relationship for any text read. Defer semantic ownership to the semantic subsystem. |
| `source_region_index` | Hover and navigation classify comments, literals, POD and data from full source and hash, including when no AST exists. | Derive from the full snapshot. A classified data region makes no claim about parser coverage. |
| `diagnostic_analysis` | Push/pull diagnostics and native critic share pragma, scope and symbol facts from AST and full source. Recovered ASTs can serve these readers. | Require the same snapshot and projection plus the parser limitations relevant to the reader. An AST-less result cannot supply these facts. |
| Four lazy build counters | Unit tests check at-most-once construction and that unrequested views stay lazy. | Retain as test instrumentation only. |
| `incremental_doc`, `incremental_state` | Feature-gated, eager opt-in in text sync. `IncrementalDocument` retains root/source/version, subtree cache, strategy and metrics. `IncrementalState` exposes source/rope/line index, checkpoints, tokens and a parser snapshot in its read view. | Leave these fields outside the holder and its predecessor predicate. #7246/#7247 own convergence and any edit mapping or execution. |

Other constructors in the server tree are fixtures in `state/document.rs`, `runtime/test_api.rs`, `runtime/text_sync/tests.rs` and `features/diagnostics/pull.rs`. To refresh the inventory, search `ParsedSnapshot::from_parse_result\(`, `with_regex_analysis\(`, `current_parsed\(` and `latest_parsed\(` across the crate, including test-only and fallback branches.

## Which inputs can be consumed today?

| Owner | Landed seam | Missing for holder construction |
| --- | --- | --- |
| #7302 / #7304 / #7652 | [Source identity](../../crates/perl-source-identity/src/lib.rs) defines logical source, content digest, revision and freshness. Live text sync retains an Arc of the full text. [DocumentRevision](../../crates/perl-lsp-rs/src/state/document_revision.rs) stages a process-local accepted-source ordering for #8286. | The live parse call does not carry the authoritative immutable full-source snapshot and revision together with the accepted document instance. Do not mint another instance in the holder. |
| #11595 | [Lexer](../../crates/perl-lexer/src/tokenizer/util.rs) returns an exact prefix at a lexed marker. The semantic envelope's [ParserInputRevision](../../crates/perl-lsp-rs-core/src/semantic_snapshot.rs) contains a digest and byte length. | Neither value proves which full document, generation and range policy produced the prefix. A semantic ticket is downstream of parsing. |
| #7001 | [ParseSnapshot](../../crates/perl-parser/src/incremental/snapshot.rs) contains generation, digest, byte length, typed completion, strategy, geometry attachment and native output. Currently exposed through the parser's incremental feature. | Its public constructor accepts source and output separately. The object's fields do not identify the expected parser implementation/configuration and operation across all inputs. Do not couple LSP build-feature support to the dormant incremental path. |
| #7022 | `validate_against` checks source length/digest, output/completion coherence and geometry subject/status. | A success here is insufficient evidence for complete payload, diagnostic, source-consumption, configuration and work validation. Consume the canonical validation disposition with its subject. |
| #7072 | Snapshot strategy records a production path; metrics exist on individual parser paths. | A strategy enum or counter is insufficient to establish same-operation work. Consume the parser owner's receipt, bound to the verified subject. |

A parser operation may provide more than one of these inputs in a single sealed object. Prefer borrowing from that object wherever it already guarantees the relationship. The missing contract is the cross-owner binding described in [acceptance.md](acceptance.md).
