/// Advance byte offset to just after the next line break (handles \n and \r\n)
fn after_line_break(src: &[u8], mut off: usize) -> usize {
    // Skip to newline if in middle of line
    while off < src.len() && src[off] != b'\n' && src[off] != b'\r' {
        off += 1;
    }
    if off < src.len() {
        if src[off] == b'\r' {
            off += 1;
            if off < src.len() && src[off] == b'\n' {
                off += 1;
            }
        } else if src[off] == b'\n' {
            off += 1;
        }
    }
    off
}

/// Parse heredoc delimiter from a string like "<<EOF", "<<'EOF'", "<<~EOF", "<<`EOF`"
fn parse_heredoc_delimiter(s: &str) -> (String, bool, bool, bool) {
    let mut chars = s.chars();

    // Skip <<
    chars.next();
    chars.next();

    // Check for indented heredoc
    let indented = if chars.as_str().starts_with('~') {
        chars.next();
        true
    } else {
        false
    };

    let rest = chars.as_str().trim();

    // Check for empty label (<<; or <<\n)
    if rest.is_empty() || rest.starts_with(';') {
        return (String::new(), true, indented, false);
    }

    // Check quoting to determine interpolation and command execution.
    // `<<\EOF` is Perl's backslash-quoted heredoc form: the terminator is
    // `EOF`, and the body is not interpolated. The lexer accepts this spelling
    // and includes the leading backslash in token text, so normalize it here
    // before the AST node and collector are populated.
    let (delimiter, interpolated, command) =
        if let Some(label) = rest.strip_prefix('\\') {
            (label.to_string(), false, false)
        } else if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
            // Double-quoted: interpolated body, but the delimiter label itself is
            // literal (Perl 5.38 keeps escape sequences like \n as two bytes).
            (rest[1..rest.len() - 1].to_string(), true, false)
        } else if rest.starts_with('\'') && rest.ends_with('\'') && rest.len() >= 2 {
            // Single-quoted: not interpolated, no unescape
            (rest[1..rest.len() - 1].to_string(), false, false)
        } else if rest.starts_with('`') && rest.ends_with('`') && rest.len() >= 2 {
            // Backtick: interpolated command body; delimiter label stays literal.
            (rest[1..rest.len() - 1].to_string(), true, true)
        } else {
            // Bare word: interpolated, no unescape (except maybe explicit escapes?)
            // Bare identifiers don't usually have escapes, but can have weird chars?
            // "EOF" -> EOF.
            (rest.to_string(), true, false)
        };

    (delimiter, interpolated, indented, command)
}

/// Map heredoc delimiter text to collector QuoteKind
fn map_heredoc_quote_kind(text: &str, _interpolated: bool) -> heredoc_collector::QuoteKind {
    // Skip << and optional ~
    let rest = text.trim_start_matches('<').trim_start_matches('~').trim();

    if rest.starts_with('\\') || rest.starts_with('\'') && rest.ends_with('\'') {
        heredoc_collector::QuoteKind::Single
    } else if rest.starts_with('"') && rest.ends_with('"') {
        heredoc_collector::QuoteKind::Double
    } else if rest.starts_with('`') && rest.ends_with('`') {
        heredoc_collector::QuoteKind::Backtick
    } else {
        // Bare word (unquoted)
        heredoc_collector::QuoteKind::Unquoted
    }
}

const MAX_HEREDOC_DEPTH: usize = 100;

impl<'a> Parser<'a> {
    /// Enqueue a heredoc declaration for later content collection
    fn push_heredoc_decl(
        &mut self,
        label: String,
        allow_indent: bool,
        quote: heredoc_collector::QuoteKind,
        decl_start: usize,
        decl_end: usize,
    ) {
        // Once the collection budget is spent, no further declaration can ever be
        // drained: every later drain refuses at its pre-check. Admitting them anyway
        // would grow a queue that is never released, and the depth guard below would
        // then blame the user's source with `Heredoc depth limit exceeded` for what is
        // really a resource limit — reintroducing, one guard over, exactly the
        // misclassification this budget was written to remove. The placeholder node is
        // already in the AST and stays visibly unresolved; the typed terminal recorded
        // at refusal is what explains it.
        if self.operation.heredoc_budget_terminal_recorded() {
            return;
        }

        if self.pending_heredocs.len() >= MAX_HEREDOC_DEPTH {
            self.record_error(ParseError::syntax(
                format!("Heredoc depth limit exceeded (max {})", MAX_HEREDOC_DEPTH),
                decl_start,
            ));
            return;
        }

        self.pending_heredocs.push_back(PendingHeredoc {
            label: Arc::from(label.as_str()),
            allow_indent,
            quote,
            decl_span: heredoc_collector::Span { start: decl_start, end: decl_end },
            body_start: after_line_break(self.src_bytes, decl_end),
        });
    }

    /// Record the deterministic heredoc-budget terminal for this operation.
    ///
    /// Exhaustion is one event per parse, not one per affected declaration: the
    /// diagnostic is emitted once and anchored at the first refused or
    /// overrunning declaration. Later declarations in the same parse are still
    /// refused; they add no further diagnostics, so consumers must treat the
    /// terminal — not the diagnostic count — as the signal that heredoc content
    /// is incomplete.
    ///
    /// The diagnostic and the terminal are deliberately separate. A diagnostic
    /// records that the budget was *spent*; the terminal asserts that work was
    /// *refused*. Only the pre-check refuses work, so only the pre-check records
    /// the terminal — see `record_heredoc_budget_terminal`.
    fn report_heredoc_budget_exhausted(&mut self, location: usize) {
        let (limit, usage) = self.operation.heredoc_scan_state();
        let already_reported = self
            .errors
            .iter()
            .any(|error| matches!(error, ParseError::HeredocBudgetExhausted { .. }));
        if !already_reported {
            // Not terminal: this reports a drain that *overran* but finished,
            // so the parse is complete and the diagnostic is an ordinary one.
            // Only the pre-check refuses work and records the terminal, so only
            // `report_heredoc_budget_refusal` may outlive the budget (#8786).
            self.record_error(ParseError::HeredocBudgetExhausted { limit, usage, location });
        }
    }

    /// Report a refused collection, re-anchoring an earlier overrun diagnostic.
    ///
    /// The one-diagnostic policy and the anchor contract collide here. An
    /// admitted drain that overran already pushed a diagnostic anchored at the
    /// declaration it was collecting — and that declaration is *fully attached*.
    /// If a later drain is then refused, plain deduplication keeps the earlier
    /// anchor, so the diagnostic points at a heredoc that parsed perfectly while
    /// the one whose body is actually missing carries no source location at all.
    ///
    /// Refusal is the more actionable anchor: it names the declaration the user
    /// has lost content for. So the first refusal re-anchors an existing
    /// diagnostic in place rather than adding a second one, keeping exactly one
    /// diagnostic per parse. Later refusals do not re-anchor — exhaustion is one
    /// event, and the first declaration refused is the one that explains it.
    fn report_heredoc_budget_refusal(&mut self, location: usize) {
        if self.operation.heredoc_budget_terminal_recorded() {
            // A refusal already re-anchored this parse's diagnostic.
            return;
        }
        let (limit, usage) = self.operation.heredoc_scan_state();
        let refusal = ParseError::HeredocBudgetExhausted { limit, usage, location };
        match self
            .errors
            .iter_mut()
            .find(|error| matches!(error, ParseError::HeredocBudgetExhausted { .. }))
        {
            Some(existing) => *existing = refusal,
            None => self.retain_terminal_diagnostic(refusal),
        }
    }

    /// Record the typed terminal for a collection this parse actually refused.
    ///
    /// `ParseOutput::stop_cause` documents itself as `None` for completed —
    /// clean or recovered — parses, and `ParseOutput::terminated_early` is
    /// exactly `stop_cause.is_some()`, so a consumer cannot separate them. A
    /// drain that overran the limit but finished still attached every body it
    /// collected and let parsing run to EOF: that parse is complete, and
    /// asserting a terminal for it would tell consumers a lossless AST was
    /// truncated. Only refusal — the pre-check declining to begin a collection —
    /// is early termination, so only the pre-check records the terminal.
    fn record_heredoc_budget_terminal(&mut self) {
        let (limit, usage) = self.operation.heredoc_scan_state();
        self.operation.record_terminal(ParseStopCause::HeredocBudgetExhausted { limit, usage });
    }

    /// Drain heredocs added after `pending_start` and retain any parent statement's queue.
    ///
    /// A compound statement can declare a heredoc in its condition before recursively
    /// parsing its block. Statements in that block must attach their own heredocs as
    /// they complete, but cannot consume the parent's placeholder before its AST node
    /// exists. Keeping the prefix also prevents sequential block statements from
    /// accumulating against the global depth cap.
    #[allow(clippy::print_stderr, reason = "debug-only diagnostic — conditional on debug_assertions, cannot use #[expect]")]
    fn drain_pending_heredocs_from(
        &mut self,
        pending_start: usize,
        root: &mut Node,
    ) -> ParseResult<()> {
        if pending_start >= self.pending_heredocs.len() {
            return Ok(());
        }

        // Queue stage (#7291 / #13786): refuse to begin collection once cancelled.
        self.check_cancelled()?;
        // Deterministic collection bound (#7291).
        //
        // Attachment work (#7291 / #13786): each collected body is attached with
        // at most one depth-first walk over the enclosing statement subtree.
        // That subtree is bounded by the nodes the statement parse already
        // constructed and by `MAX_HEREDOC_DEPTH` on queued declarations. Scan
        // bytes already bound the collector's monotone pass over source, so
        // attachment is not charged separately — only documented and tested
        // here as an incidental, finite bound.
        // Heredoc collection was previously abandoned when more than five
        // wall-clock seconds had elapsed since the queue became non-empty. That
        // timer spanned the whole enclosing statement — including nested blocks
        // containing no heredocs at all — so tracing, sanitizers, a debugger
        // pause, or a loaded host could drop bodies from source that is
        // perfectly valid, and report the loss as a syntax error against the
        // user's code.
        //
        // The bound is now charged in source bytes, so identical source and
        // configuration consume identical budget on every host. Exhaustion is a
        // typed resource-limit terminal, never a syntax claim, and the queue is
        // deliberately left intact so a truncated parse cannot be mistaken for
        // an ordinary complete one.
        //
        // Exhaustion is reported at both edges of the work, but only this edge
        // is early termination. The check here refuses to *begin* another
        // collection, so it reports the diagnostic and records the terminal;
        // the check after charging reports a drain that crossed the limit while
        // running, which is a diagnostic only. Reporting nothing after the work
        // would let a single oversized collection spend the whole budget
        // silently whenever no later drain followed it.
        if self.operation.heredoc_scan_exhausted() {
            let location =
                self.pending_heredocs.get(pending_start).map_or(self.byte_cursor, |decl| {
                    decl.decl_span.start
                });
            self.report_heredoc_budget_refusal(location);
            self.record_heredoc_budget_terminal();
            return Ok(());
        }

        // Keep a copy of the suffix declarations so we can match outputs back to inputs.
        // The prefix belongs to an enclosing statement and must remain queued until that
        // statement has a complete AST node for attachment.
        let queued = self.pending_heredocs.split_off(pending_start);
        let pending: Vec<_> = queued.iter().cloned().collect();

        // Collection walks forward monotonically from the first queued body, so
        // the span it advances over is a deterministic upper bound on the
        // source it traversed. Charging after the work means one drain can
        // overshoot the limit, bounded by a single monotone pass over the
        // remaining source; the total stays a pure function of source and
        // configuration, never of elapsed time.
        let scan_start = pending.first().map_or(self.byte_cursor, |decl| decl.body_start);

        let out = collect_at_declaration_offsets_with_probe(self.src_bytes, queued, |next_offset| {
            if self.operation.is_pre_cancelled() {
                Err(HeredocCollectInterrupt::Cancelled { next_offset })
            } else {
                Ok(())
            }
        })
        .map_err(|interrupt| match interrupt {
            HeredocCollectInterrupt::Cancelled { next_offset } => {
                self.operation
                    .record_heredoc_scan(next_offset.saturating_sub(scan_start));
                ParseError::Cancelled
            }
        })?;

        self.operation.record_heredoc_scan(out.next_offset.saturating_sub(scan_start));

        // A drain that crossed the limit while running spent budget that no
        // pre-check refused. Without a report here, an oversized first
        // collection could consume the whole budget in silence when no later
        // drain follows. The bodies this drain already collected are still
        // attached below: work that was actually done is not discarded, it is
        // only accounted.
        //
        // Diagnostic only, deliberately: this drain *finished*. Every body it
        // collected is attached and parsing continues to EOF, so the parse is
        // complete and recording a terminal would tell consumers — through
        // `terminated_early()` — that a lossless AST was truncated. Refusal of
        // the *next* collection at the pre-check above is what constitutes early
        // termination, and that is where the terminal is recorded.
        //
        // The test is a strict overrun, not the inclusive `heredoc_scan_exhausted`
        // the pre-check uses. A drain that lands exactly on the limit spent
        // exactly its budget and truncated nothing, so it has nothing to report
        // at all.
        if self.operation.heredoc_scan_overrun() {
            let location = pending.first().map_or(scan_start, |decl| decl.decl_span.start);
            self.report_heredoc_budget_exhausted(location);
        }

        // Zip 1:1 in order (collector preserves input order)
        for (decl, body) in pending.into_iter().zip(out.contents) {
            // Attachment stage (#7291 / #13786).
            self.check_cancelled()?;

            let mut attached = self.try_attach_heredoc_at_node(root, decl.decl_span, &body);
            if !attached {
                // Fallback: when statement recovery mutates span boundaries, the exact
                // decl-span match may miss the placeholder node. In that case, attach to
                // the next unresolved Heredoc node in source order.
                attached = self.try_attach_next_unresolved_heredoc(root, &body);
            }

            if !body.terminated {
                let label = if decl.label.is_empty() { "<empty>" } else { decl.label.as_ref() };
                // Pin diagnostics to the opener and unterminated body — never EOF.
                // EOF geometry spills past recovered trailing statements and made
                // `malformed_heredoc_recovery` diverge from its manifest region
                // contract (`first_error_line = 3`, region 3..=4) (#9153).
                // Body-line evidence is required so the recovery oracle can keep
                // region 3..=4 without treating UnknownRest (which swallows the
                // recovered `sub`) as an Error-node span.
                //
                // Prefer the collector's body span start over `decl.body_start`:
                // later heredocs on the same declaration line share one
                // `body_start` at queue time, while FIFO collection advances the
                // actual body offset.
                self.record_error(ParseError::SyntaxError {
                    message: format!("Unterminated heredoc: {}", label),
                    location: decl.decl_span.start,
                });
                let body_location = if body.full_span.start < body.full_span.end {
                    Some(body.full_span.start)
                } else if decl.body_start < self.src_bytes.len()
                    && decl.body_start != decl.decl_span.start
                {
                    Some(decl.body_start)
                } else {
                    None
                };
                if let Some(body_location) = body_location
                    && body_location != decl.decl_span.start {
                        self.record_error(ParseError::SyntaxError {
                            message: format!("Unterminated heredoc body: {}", label),
                            location: body_location,
                        });
                    }
            }

            // Defensive guardrail: warn if heredoc node wasn't found at expected span
            #[cfg(debug_assertions)]
            if !attached {
                eprintln!(
                    "[WARNING] drain_pending_heredocs: Failed to attach heredoc content at span {}..{} - no matching Heredoc node found in AST",
                    decl.decl_span.start, decl.decl_span.end
                );
            }
        }
        // A nested statement may attach a later body before its enclosing statement
        // attaches an earlier declaration. Never move the cursor backwards when the
        // parent queue is finally drained.
        self.byte_cursor = self.byte_cursor.max(out.next_offset);
        Ok(())
    }

    /// Reify collected body bytes into AST storage for one heredoc node.
    fn reify_heredoc_body(&self, body: &HeredocContent) -> (String, Option<SourceLocation>) {
        let mut content = String::new();
        for (index, segment) in body.segments.iter().enumerate() {
            if segment.end > segment.start {
                let bytes = &self.src_bytes[segment.start..segment.end];
                content.push_str(std::str::from_utf8(bytes).unwrap_or_default());
            }
            if index + 1 < body.segments.len() {
                content.push('\n');
            }
        }
        let body_span = if body.full_span.start < body.full_span.end {
            Some(SourceLocation {
                start: body.full_span.start,
                end: body.full_span.end,
            })
        } else {
            None
        };
        (content, body_span)
    }

    /// Attach collected heredoc content to its declaration node by matching declaration span
    /// Returns true if a matching Heredoc node was found and updated, false otherwise
    fn try_attach_heredoc_at_node(
        &self,
        root: &mut Node,
        decl_span: heredoc_collector::Span,
        body: &HeredocContent,
    ) -> bool {
        // Depth-first search for the Heredoc node with matching declaration span
        self.try_attach_at_node(root, decl_span, body)
    }

    /// Try to attach heredoc content at this node or its children
    #[allow(clippy::print_stderr, reason = "debug-only diagnostic — conditional on debug_assertions, cannot use #[expect]")]
    fn try_attach_at_node(
        &self,
        node: &mut Node,
        decl_span: heredoc_collector::Span,
        body: &HeredocContent,
    ) -> bool {
        // Check if this node's span matches the declaration span
        let node_matches =
            node.location.start == decl_span.start && node.location.end == decl_span.end;

        if node_matches {
            // Try to attach at this node
            if let NodeKind::Heredoc { content, body_span, .. } = &mut node.kind {
                let (reified, span) = self.reify_heredoc_body(body);
                *content = reified;
                *body_span = span;
                return true;
            }
        }

        // Recursively search children (DFS) using for_each_child_mut
        let mut found = false;
        node.for_each_child_mut(|child| {
            if !found && self.try_attach_at_node(child, decl_span, body) {
                found = true;
            }
        });

        #[cfg(debug_assertions)]
        if !found && node_matches {
            eprintln!(
                "warn: no Heredoc node found for decl span {}..{} (matched span but not Heredoc kind)",
                decl_span.start, decl_span.end
            );
        }

        found
    }

    /// Fallback attachment strategy used when exact declaration-span matching fails.
    ///
    /// This can happen when error recovery shifts statement boundaries around the
    /// heredoc declaration. The collector output still preserves FIFO order, so
    /// attaching to the next unresolved Heredoc node keeps body/placeholder pairing
    /// stable while avoiding dropped heredoc bodies.
    fn try_attach_next_unresolved_heredoc(&self, root: &mut Node, body: &HeredocContent) -> bool {
        self.try_attach_at_next_unresolved_node(root, body)
    }

    fn try_attach_at_next_unresolved_node(&self, node: &mut Node, body: &HeredocContent) -> bool {
        if let NodeKind::Heredoc { content, body_span, .. } = &mut node.kind {
            let unresolved = content.is_empty() && body_span.is_none();
            if unresolved {
                let (text, span) = self.reify_heredoc_body(body);
                *content = text;
                *body_span = span;
                return true;
            }
        }

        let mut found = false;
        node.for_each_child_mut(|child| {
            if !found && self.try_attach_at_next_unresolved_node(child, body) {
                found = true;
            }
        });
        found
    }

}

#[cfg(test)]
mod heredoc_fuzz_tests {
    use super::{map_heredoc_quote_kind, parse_heredoc_delimiter};
    use crate::engine::parser::heredoc_collector::QuoteKind;
    use proptest::prelude::*;

    fn heredoc_text_strategy() -> impl Strategy<Value = String> {
        prop::collection::vec(any::<char>(), 0..64).prop_map(|chars| chars.into_iter().collect())
    }

    proptest! {
        #[test]
        fn fuzz_parse_heredoc_delimiter_never_panics(input in heredoc_text_strategy()) {
            let source = format!("<<{input}");
            let (delimiter, _interpolated, _indented, _command) = parse_heredoc_delimiter(&source);
            prop_assert!(delimiter.len() <= source.len());
        }

        #[test]
        fn fuzz_tilde_prefix_sets_indent_flag(payload in heredoc_text_strategy()) {
            let source = format!("<<~{payload}");
            let (_delimiter, _interpolated, indented, _command) = parse_heredoc_delimiter(&source);
            prop_assert!(indented);
        }

        #[test]
        fn fuzz_quote_kind_matches_outer_delimiters(label in "[^\n\r']{0,32}") {
            let single = format!("<<'{label}'");
            prop_assert!(matches!(map_heredoc_quote_kind(&single, false), QuoteKind::Single));

            let double = format!("<<\"{label}\"");
            prop_assert!(matches!(map_heredoc_quote_kind(&double, true), QuoteKind::Double));

            let backtick = format!("<<`{label}`");
            prop_assert!(matches!(map_heredoc_quote_kind(&backtick, true), QuoteKind::Backtick));
        }
    }
}

#[cfg(test)]
mod heredoc_branch_tests {
    use super::{after_line_break, map_heredoc_quote_kind, parse_heredoc_delimiter};
    use crate::engine::parser::heredoc_collector::QuoteKind;

    #[test]
    fn parses_empty_and_semicolon_terminated_labels() {
        assert_eq!(parse_heredoc_delimiter("<<"), (String::new(), true, false, false));
        assert_eq!(
            parse_heredoc_delimiter("<<;"),
            (String::new(), true, false, false)
        );
    }

    #[test]
    fn parses_indented_and_quoted_labels() {
        assert_eq!(
            parse_heredoc_delimiter("<<~EOF"),
            ("EOF".to_string(), true, true, false)
        );
        assert_eq!(
            parse_heredoc_delimiter("<<'EOF'"),
            ("EOF".to_string(), false, false, false)
        );
        // <<"E\nOF" keeps the backslash-n pair literal in the delimiter name;
        // quoting controls body interpolation, not label unescaping.
        assert_eq!(
            parse_heredoc_delimiter("<<\"E\\nOF\""),
            ("E\\nOF".to_string(), true, false, false)
        );
    }

    #[test]
    fn parses_literal_and_command_labels() {
        assert_eq!(
            parse_heredoc_delimiter(r"<<\EOF"),
            ("EOF".to_string(), false, false, false)
        );
        let command = format!("<<{}echo EOF{}", 96 as char, 96 as char);
        assert_eq!(
            parse_heredoc_delimiter(&command),
            ("echo EOF".to_string(), true, false, true)
        );
    }

    #[test]
    fn maps_quote_kinds_for_supported_delimiters() {
        assert!(matches!(
            map_heredoc_quote_kind(r"<<\EOF", false),
            QuoteKind::Single
        ));
        assert!(matches!(
            map_heredoc_quote_kind("<<'EOF'", false),
            QuoteKind::Single
        ));
        assert!(matches!(
            map_heredoc_quote_kind("<<\"EOF\"", true),
            QuoteKind::Double
        ));
        let command = format!("<<{}EOF{}", 96 as char, 96 as char);
        assert!(matches!(
            map_heredoc_quote_kind(&command, true),
            QuoteKind::Backtick
        ));
        assert!(matches!(
            map_heredoc_quote_kind("<<EOF", true),
            QuoteKind::Unquoted
        ));
    }

    #[test]
    fn advances_over_lf_crlf_and_end_of_input() {
        assert_eq!(after_line_break(b"abc\ndef", 0), 4);
        assert_eq!(after_line_break(b"abc\r\ndef", 0), 5);
        assert_eq!(after_line_break(b"abc\rdef", 0), 4);
        assert_eq!(after_line_break(b"abcdef", 0), 6);
        assert_eq!(after_line_break(b"abc\ndef", 99), 99);
    }

    // --- parse_heredoc_delimiter indented-combination branch coverage ---

    /// Indented heredoc (`<<~`) combined with every quoting style must set
    /// `indented = true` while preserving the correct interpolated / command
    /// semantics for each quote kind.  The non-indented variants are already
    /// covered by `parses_indented_and_quoted_labels` and
    /// `parses_literal_and_command_labels`; this test targets the previously
    /// missing `indented = true` × quote-kind cross product.
    #[test]
    fn parses_indented_combined_with_every_quote_style() {
        // <<~'EOF'  — indented + single-quoted → not interpolated, not command
        assert_eq!(
            parse_heredoc_delimiter("<<~'EOF'"),
            ("EOF".to_string(), false, true, false)
        );

        // <<~"EOF"  — indented + double-quoted → interpolated, not command
        assert_eq!(
            parse_heredoc_delimiter("<<~\"EOF\""),
            ("EOF".to_string(), true, true, false)
        );

        // <<~`cmd`  — indented + backtick → interpolated, command execution
        let indented_backtick = format!("<<~{}cmd{}", 96u8 as char, 96u8 as char);
        assert_eq!(
            parse_heredoc_delimiter(&indented_backtick),
            ("cmd".to_string(), true, true, true)
        );

        // <<~\EOF  — indented + backslash-quoted → not interpolated, not command
        assert_eq!(
            parse_heredoc_delimiter("<<~\\EOF"),
            ("EOF".to_string(), false, true, false)
        );
    }

    /// `<<~;` and `<<~` (empty after the tilde) must trigger the early-return
    /// path with `indented = true`.  The non-indented equivalents (`<<;`, `<<`)
    /// are already covered; this test proves the indented flag is preserved even
    /// on the early-exit path.
    #[test]
    fn parses_indented_empty_and_semicolon_labels() {
        // <<~   — nothing after the tilde
        assert_eq!(
            parse_heredoc_delimiter("<<~"),
            (String::new(), true, true, false)
        );
        // <<~;  — semicolon acts as the statement terminator, not part of the label
        assert_eq!(
            parse_heredoc_delimiter("<<~;"),
            (String::new(), true, true, false)
        );
    }

    // --- map_heredoc_quote_kind indented-prefix branch coverage ---

    /// `map_heredoc_quote_kind` strips both `<` characters and the optional `~`
    /// before inspecting the quote delimiter.  Callers can pass the raw token
    /// text with the `~` prefix; the function must resolve to the same
    /// QuoteKind as the non-indented equivalent.
    #[test]
    fn maps_quote_kinds_for_indented_delimiters() {
        // <<~'EOF' → Single (same as <<\EOF and <<'EOF')
        assert!(matches!(
            map_heredoc_quote_kind("<<~'EOF'", false),
            QuoteKind::Single
        ));
        // <<~"EOF" → Double
        assert!(matches!(
            map_heredoc_quote_kind("<<~\"EOF\"", true),
            QuoteKind::Double
        ));
        // <<~`EOF` → Backtick
        let indented_backtick = format!("<<~{}EOF{}", 96u8 as char, 96u8 as char);
        assert!(matches!(
            map_heredoc_quote_kind(&indented_backtick, true),
            QuoteKind::Backtick
        ));
        // <<~EOF   → Unquoted (bare word)
        assert!(matches!(
            map_heredoc_quote_kind("<<~EOF", true),
            QuoteKind::Unquoted
        ));
        // <<~\EOF  → Single (backslash-quoted is mapped to Single)
        assert!(matches!(
            map_heredoc_quote_kind("<<~\\EOF", false),
            QuoteKind::Single
        ));
    }
}
