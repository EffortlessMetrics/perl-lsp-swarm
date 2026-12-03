# Parser input v1

A native identity-prefix result uses UTF-8 byte offsets in the original input. Executable range is [0, marker.start), or the entire input when the lexer reaches EOF. Keyword excludes header padding. Header includes the keyword and trailing horizontal space. Newline is LF, CRLF, CR or empty at EOF. Payload begins after the newline and ends at document end. Leading BOM bytes count toward offsets. Empty ranges are valid.

The byte-level revision is SHA-256 of the fixed ASCII domain `perl-lsp:parser-input:identity-prefix:v1` and NUL, the executable length as unsigned 64-bit big-endian, executable bytes, and the complete raw marker line including its newline (empty when absent). Explicit length framing separates executable and header. Marker kind, header geometry, line endings and projection policy participate. Trailing data bytes and full-source owner do not. A complete source-bound projection must separately reference the canonical full-document revision and generation. A source-bound region is identified by that subject, policy and exact range. Serialization may disclose version, identities, ranges, disposition and measured work only. Do not serialize source, payload, AST or local paths.

The strict lexer operation admits clean EOF, active DATA or active END. A recovery token or unresolved lexical state refuses the projection. A context requiring unavailable instrumentation refuses it as unsupported. A token stream ending without its terminal observation is an instrument failure. There is no usable revision on refusal. Source identity unavailable, content revision unavailable and invalid source are obligations of the future document-backed entry point. Mapped non-identity and unavailable mappings cannot advertise the native prefix range law. No cancellation claim exists until the lower authority exposes it.

| Proof | Falsifier |
| --- | --- |
| P01 | Marker-like bytes inside a non-code token truncate the executable input. Check quote forms, regex, heredoc, POD, format and comments. |
| P02 | Marker kind, header padding, offset, add/remove/rename/indent or ending is lost. Check empty prefix/payload, multiple markers, Unicode, LF, CRLF, bare CR, BOM and missing final newline. |
| P03 | Equal executable bytes under different marker policies share a revision, a data-only change changes it, or the domain is the full-content digest. Check a separately computed golden digest and second-run determinism. |
| P04 | Lexical ambiguity, unsupported instrumentation or premature stream termination becomes a complete marker-free result. |
| P05 | Full-source substitution passes for another root, generation, or data-only revision. Requires the accepted full-source producer, preserving the exact logical subject separately from P03. |
| P06 | A prefix parse labelled as the full document validates, or an unrelated equal-length parse validates against the genuine executable prefix. |
| P07 | Two distinct invocations on identical bytes/configuration exchange their output, validation or receipt. A genuine tuple must validate and every single-component substitution must fail. Requires operation producer identity. |
