//! Production parse-operation context owned by [`super::Parser`].
//!
//! This is the #8757 / #8700 B01 authority: one immutable configuration
//! identity, one live [`BudgetTracker`], one cancellation-probe handle, one
//! operation identity, and one terminal-state accumulator. Token, node, and
//! diagnostic charging remain #8786 (B02). [`crate::parser_context::ParserContext`]
//! is a parallel AST-v2 helper, not this authority (#8700 B04 / #7105).

use crate::error::{
    BudgetTracker, ParseBudget, ParseCoreDimension, ParseError, ParseResult, ParseStopCause,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Core work a nested sub-parse had already charged to its own tracker at the
/// moment it failed (#8786).
///
/// Carried out of the nested parse so the adopting operation can charge it:
/// the nested tracker is discarded on the failure path, and dropping its
/// charges with it would let a failed nested parse cost the parent nothing.
///
/// Diagnostics are deliberately absent: they are adopted by *retention*
/// through the parent's `record_error` seam, not as a raw usage number. A
/// count adopted here would charge `max_errors` for diagnostics the parent
/// never retained and never returned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NestedCoreUsage {
    pub(crate) tokens: usize,
    pub(crate) nodes: usize,
}

/// Immutable identity of the production parser configuration selected for an
/// operation.
///
/// Convenience constructors [`super::Parser::new`],
/// [`super::Parser::new_with_recovery_config`], and
/// [`super::Parser::with_production_config`] select the same documented default
/// through one path. This is not the public configuration API (#7080).
///
/// [`crate::parser_context::ParserContext`] cannot produce this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParserConfigIdentity {
    budget: ParseBudget,
    max_recursion_depth: usize,
    max_block_nesting_depth: usize,
    /// Recursion depth already spent by the operation that started this one.
    /// Zero except for a nested parse, which shares its parent's stack.
    inherited_depth: usize,
    /// Block nesting already open in the operation that started this one, for
    /// the same reason. Seeds [`super::Parser::block_depth`].
    inherited_block_depth: usize,
}

impl ParserConfigIdentity {
    /// Documented production default shared by strict and recovery-aware
    /// constructors.
    ///
    /// Recursion still uses the historical production limit (128), not
    /// [`ParseBudget::max_depth`] (256). Changing that limit would change
    /// when `RecursionDepthExhausted` fires.
    pub fn production_default() -> Self {
        Self {
            budget: ParseBudget::default(),
            max_recursion_depth: super::MAX_RECURSION_DEPTH,
            max_block_nesting_depth: super::MAX_BLOCK_NESTING_DEPTH,
            inherited_depth: 0,
            inherited_block_depth: 0,
        }
    }

    /// Budget identity stored for this operation. Charging sites land in B02.
    pub fn budget(self) -> ParseBudget {
        self.budget
    }

    /// Select an explicit resource budget for this configuration identity.
    ///
    /// Budget policy is part of the configuration identity, so two parsers with
    /// different budgets are different configurations and may legitimately
    /// reach different typed terminals for the same source (#7291). Recursion
    /// and block-nesting limits are unchanged: they remain the historical
    /// production values, not [`ParseBudget`] fields.
    #[must_use]
    pub fn with_budget(self, budget: ParseBudget) -> Self {
        Self { budget, ..self }
    }

    /// Production recursion-depth limit checked by the live context API.
    pub fn max_recursion_depth(self) -> usize {
        self.max_recursion_depth
    }

    /// Structural block-nesting limit. [`super::Parser::block_depth`] remains
    /// syntactic context, not this resource-control authority.
    pub fn max_block_nesting_depth(self) -> usize {
        self.max_block_nesting_depth
    }

    /// Block nesting a parser with this configuration starts from.
    pub(crate) fn inherited_block_depth(self) -> usize {
        self.inherited_block_depth
    }
}

/// Unique identity of one parser operation on a [`super::Parser`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParserOperationId(u64);

impl ParserOperationId {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// Raw identity value. Distinct operations receive distinct values.
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Live operation-local state owned by the production parser.
pub(crate) struct ParserOperationContext {
    config: ParserConfigIdentity,
    tracker: BudgetTracker,
    cancellation: Option<Arc<AtomicBool>>,
    cancellation_check_counter: usize,
    operation_id: ParserOperationId,
    terminal: Option<ParseStopCause>,
    diagnostics_observed: usize,
}

impl ParserOperationContext {
    pub(crate) fn new(config: ParserConfigIdentity, cancellation: Option<Arc<AtomicBool>>) -> Self {
        Self {
            config,
            tracker: BudgetTracker::new(),
            cancellation,
            cancellation_check_counter: 0,
            operation_id: ParserOperationId::next(),
            terminal: None,
            diagnostics_observed: 0,
        }
    }

    /// Start a fresh operation: new identity, zeroed tracker/terminal/counter.
    /// Configuration and the cancellation-probe handle are retained.
    pub(crate) fn begin(&mut self) {
        self.operation_id = ParserOperationId::next();
        self.tracker = BudgetTracker::new();
        self.cancellation_check_counter = 0;
        self.terminal = None;
        self.diagnostics_observed = 0;
    }

    pub(crate) fn config(&self) -> ParserConfigIdentity {
        self.config
    }

    pub(crate) fn operation_id(&self) -> ParserOperationId {
        self.operation_id
    }

    #[cfg(test)]
    pub(crate) fn tracker(&self) -> &BudgetTracker {
        &self.tracker
    }

    pub(crate) fn take_tracker(&mut self) -> BudgetTracker {
        std::mem::take(&mut self.tracker)
    }

    /// Record the terminal cause for this operation, preserving the first.
    ///
    /// More than one `Ok`-path branch can record a terminal in a single parse:
    /// a refused heredoc collection does not stop statement parsing, so a later
    /// lexer-budget `UnknownRest` could otherwise overwrite the heredoc cause
    /// and leave `stop_cause()` disagreeing with the diagnostic vector. The
    /// first selected cause is the causal one and is immutable for the rest of
    /// the operation; [`ParserOperationContext::begin`] clears it.
    pub(crate) fn record_terminal(&mut self, cause: ParseStopCause) {
        self.terminal.get_or_insert(cause);
    }

    pub(crate) fn take_terminal(&mut self) -> Option<ParseStopCause> {
        self.terminal.take()
    }

    /// Whether this operation has already selected the heredoc-collection budget
    /// as its terminal.
    ///
    /// Deliberately distinct from
    /// [`ParserOperationContext::heredoc_scan_exhausted`], which is true as soon as
    /// charged usage reaches the limit — including before any collection has been
    /// attempted at all, when the configured budget is zero. Heredoc admission must
    /// let that first declaration through so the drain can refuse it and report the
    /// typed terminal; only once that report exists is further admission pointless.
    pub(crate) fn heredoc_budget_terminal_recorded(&self) -> bool {
        matches!(self.terminal, Some(ParseStopCause::HeredocBudgetExhausted { .. }))
    }

    pub(crate) fn is_pre_cancelled(&self) -> bool {
        self.cancellation.as_ref().is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub(crate) fn probe_cancellation(&mut self) -> ParseResult<()> {
        self.cancellation_check_counter = self.cancellation_check_counter.wrapping_add(1);
        if self.cancellation_check_counter & 63 == 0
            && let Some(ref flag) = self.cancellation
            && flag.load(Ordering::Relaxed)
        {
            return Err(ParseError::Cancelled);
        }
        Ok(())
    }

    /// Check the next depth before entering, then record current and maximum
    /// depth once. Does not increment when the next depth would exceed the
    /// production recursion limit.
    pub(crate) fn enter_recursion(&mut self) -> ParseResult<()> {
        let next = self
            .config
            .inherited_depth
            .saturating_add(self.tracker.current_depth)
            .saturating_add(1);
        if next > self.config.max_recursion_depth {
            return Err(ParseError::RecursionDepthExhausted {
                depth: next,
                max_depth: self.config.max_recursion_depth,
            });
        }
        self.tracker.enter_depth();
        Ok(())
    }

    pub(crate) fn exit_recursion(&mut self) {
        self.tracker.exit_depth();
    }

    /// Whether the deterministic heredoc collection budget is already spent.
    ///
    /// This is the before-work half of the #7291 charge rule: the parser
    /// refuses to begin another heredoc collection once the charged total
    /// reaches the configured limit.
    pub(crate) fn heredoc_scan_exhausted(&self) -> bool {
        self.tracker.heredoc_scan_exhausted(&self.config.budget())
    }

    /// Whether charged collection work has *overrun* the heredoc budget.
    ///
    /// This is the after-work half of the same rule, and it is deliberately
    /// strict where [`ParserOperationContext::heredoc_scan_exhausted`] is
    /// inclusive. Landing exactly on the limit means the budget is spent — no
    /// further collection may begin — but nothing was truncated: the drain
    /// finished and every body it collected is attached. Reporting that as a
    /// resource limit would put a blocking diagnostic on a parse that lost
    /// nothing, which is the same false claim against valid source that the
    /// removed wall clock used to make. Only a drain that crossed the limit
    /// while running has actually spent more than it was allowed.
    ///
    /// A file that lands on the boundary and then declares another heredoc is
    /// still reported: the before-work check refuses that next collection.
    pub(crate) fn heredoc_scan_overrun(&self) -> bool {
        let (limit, usage) = self.heredoc_scan_state();
        usage > limit
    }

    /// Configured heredoc scan limit and the usage charged so far.
    pub(crate) fn heredoc_scan_state(&self) -> (usize, usize) {
        (self.config.budget().max_heredoc_scan_bytes, self.tracker.heredoc_scan_bytes)
    }

    /// Charge source bytes traversed by heredoc collection (after-work half).
    pub(crate) fn record_heredoc_scan(&mut self, bytes: usize) {
        self.tracker.record_heredoc_scan(bytes);
    }

    /// Authorize consuming one non-EOF token, charging it before the token
    /// leaves the stream (#8786).
    ///
    /// The single production caller is [`super::Parser::advance_token`]; every
    /// parser token advance reaches the stream through it.
    pub(crate) fn authorize_token_consume(&mut self) -> ParseResult<()> {
        self.authorize_core(ParseCoreDimension::TokensConsumed)
    }

    /// Authorize constructing one AST node, charging it before construction
    /// (#8786).
    ///
    /// The single production caller is [`super::Parser::charge_node`].
    pub(crate) fn authorize_node_construct(&mut self) -> ParseResult<()> {
        self.authorize_core(ParseCoreDimension::NodesConstructed)
    }

    /// Authorize retaining one parser diagnostic, charging it before retention
    /// (#8786).
    ///
    /// The single production caller is [`super::Parser::record_error`]. A
    /// refusal means the configured [`crate::ParseBudget::max_errors`] is
    /// spent: the diagnostic is dropped rather than retained, and the charged
    /// count — not `diagnostics.len()` — is the authority for that decision.
    pub(crate) fn authorize_diagnostic_emit(&mut self) -> ParseResult<()> {
        self.authorize_core(ParseCoreDimension::DiagnosticsEmitted)
    }

    /// One charge-before-work entry point shared by the admitted core
    /// dimensions, so every dimension uses the same limit comparison,
    /// saturating arithmetic, and typed refusal.
    fn authorize_core(&mut self, dimension: ParseCoreDimension) -> ParseResult<()> {
        self.tracker.authorize_core(&self.config.budget(), dimension)
    }

    /// The parent's *remaining* core allowance, as a budget for a nested parse.
    ///
    /// Handing a nested parse the parent's full configuration bounds one level
    /// but not recursion: each nested `*{ ... }` would get a fresh allowance and
    /// the aggregate would be unbounded. Each admitted core dimension is
    /// therefore reduced by what this operation has already charged, so nested
    /// work can never spend more than the parent has left (#8786).
    ///
    /// Non-core dimensions keep the parent's limits unchanged: they are charged
    /// by their own owners (#7074 / #7291) and are not adopted here.
    pub(crate) fn remaining_core_budget(&self) -> ParseBudget {
        let mut budget = self.config.budget();
        budget.max_tokens_consumed = budget
            .max_tokens_consumed
            .saturating_sub(self.tracker.core_usage(ParseCoreDimension::TokensConsumed));
        budget.max_nodes_constructed = budget
            .max_nodes_constructed
            .saturating_sub(self.tracker.core_usage(ParseCoreDimension::NodesConstructed));
        budget.max_errors = budget
            .max_errors
            .saturating_sub(self.tracker.core_usage(ParseCoreDimension::DiagnosticsEmitted));
        budget
    }

    /// Configuration for a nested parse whose tree this operation adopts.
    ///
    /// The nested parser runs on this one's stack, so it continues from the
    /// current recursion depth and from `block_depth`, the parser's current
    /// block nesting, as well as from the remaining core allowance. Plain
    /// blocks spend no recursion depth, so a nested parse that started again
    /// from zero blocks would get a fresh block allowance at every level.
    pub(crate) fn nested_config(&self, block_depth: usize) -> ParserConfigIdentity {
        ParserConfigIdentity {
            inherited_block_depth: block_depth,
            inherited_depth: self.config.inherited_depth.saturating_add(self.tracker.current_depth),
            ..self.config.with_budget(self.remaining_core_budget())
        }
    }

    /// Charge the outer operation for tokens an inner sub-parse consumed and
    /// whose nodes this AST adopted (#8786).
    pub(crate) fn authorize_adopted_tokens(&mut self, count: usize) -> ParseResult<()> {
        self.tracker.authorize_core_batch(
            &self.config.budget(),
            ParseCoreDimension::TokensConsumed,
            count,
        )
    }

    /// Tokens charged so far in this operation, for handing a nested parse's
    /// usage back to its adopting parent.
    pub(crate) fn charged_tokens(&self) -> usize {
        self.tracker.core_usage(ParseCoreDimension::TokensConsumed)
    }

    /// Charge the outer operation for nodes an inner sub-parse constructed and
    /// handed back into this AST (#8786).
    ///
    /// `parse_inline_expression` runs a nested `Parser` with its own operation
    /// and tracker, but its nodes are spliced into *this* tree. Without this
    /// the outer `nodes_constructed` would under-report and
    /// `max_nodes_constructed` would not govern them. The charge is necessarily
    /// after the fact, so the overshoot is exactly the nested parse's own node
    /// count, itself bounded by that parse's configuration.
    pub(crate) fn authorize_adopted_nodes(&mut self, count: usize) -> ParseResult<()> {
        self.tracker.authorize_core_batch(
            &self.config.budget(),
            ParseCoreDimension::NodesConstructed,
            count,
        )
    }

    /// Nodes charged so far in this operation, for handing a nested parse's
    /// usage back to its adopting parent.
    pub(crate) fn charged_nodes(&self) -> usize {
        self.tracker.core_usage(ParseCoreDimension::NodesConstructed)
    }

    /// Everything this operation has charged across the admitted core
    /// dimensions, for handing a *failed* nested parse's work to its adopting
    /// parent (#8786).
    pub(crate) fn core_usage_snapshot(&self) -> NestedCoreUsage {
        NestedCoreUsage {
            tokens: self.tracker.core_usage(ParseCoreDimension::TokensConsumed),
            nodes: self.tracker.core_usage(ParseCoreDimension::NodesConstructed),
        }
    }

    /// Adopt the work a failed nested sub-parse already performed, and restate
    /// its refusal in this operation's budget coordinates (#8786).
    ///
    /// A nested parse runs under [`Self::remaining_core_budget`], so a
    /// `CoreBudgetExhausted` it raises names the *remainder* it was handed and
    /// its own local usage. Propagating that verbatim contradicts this
    /// operation's receipt: the caller reads a limit that is not the configured
    /// limit and a usage that excludes everything the parent had already
    /// charged. Because the nested charge is bounded by the remainder, charging
    /// it here and re-reading the configured limit reproduces exactly the
    /// refusal the parent would have raised had it done the work itself.
    ///
    /// Errors other than core exhaustion carry no budget coordinates and are
    /// returned unchanged — but the work is adopted either way, so the tracker
    /// never understates a failed nested parse.
    pub(crate) fn adopt_nested_failure(
        &mut self,
        error: ParseError,
        nested: NestedCoreUsage,
    ) -> ParseError {
        self.tracker.record_core_batch(ParseCoreDimension::TokensConsumed, nested.tokens);
        self.tracker.record_core_batch(ParseCoreDimension::NodesConstructed, nested.nodes);
        // Diagnostics are not adopted here. The caller forwards the nested
        // parse's retained diagnostics through `record_error` first, so by the
        // time this runs `DiagnosticsEmitted` already counts exactly what this
        // operation retained — no more (#8786).
        match error {
            ParseError::CoreBudgetExhausted { dimension, .. } => ParseError::CoreBudgetExhausted {
                dimension,
                limit: self.config.budget().core_limit(dimension),
                usage: self.tracker.core_usage(dimension),
            },
            other => other,
        }
    }

    /// Note that the parser detected a diagnostic-worthy condition, whether or
    /// not the diagnostic was retained.
    ///
    /// This is **not** a budget authority and gates nothing: it is a detection
    /// signal, deliberately monotonic and unbounded, so that grammar decisions
    /// which need to know *whether inner recovery happened* cannot be changed
    /// by how many diagnostics the configuration allows the parser to keep.
    ///
    /// Before #8786 the hash-versus-block disambiguation (#1352) read the
    /// growth of the retained diagnostic vector. Once retention became bounded
    /// by the operation's configured `max_errors`, a spent diagnostic budget
    /// silently made that growth zero and the parser chose a different branch —
    /// so the same source parsed to a different AST depending only on a
    /// diagnostic limit. Observation is kept separate from retention to make
    /// that class of coupling impossible.
    pub(crate) fn note_diagnostic_observed(&mut self) {
        self.diagnostics_observed = self.diagnostics_observed.saturating_add(1);
    }

    /// Diagnostic-worthy conditions detected so far in this operation.
    ///
    /// Monotonic within an operation and reset by
    /// [`ParserOperationContext::begin`]. Compare two readings to learn whether
    /// inner recovery occurred across a span of parsing.
    pub(crate) fn diagnostics_observed(&self) -> usize {
        self.diagnostics_observed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused heredoc collection does not stop statement parsing, so a later
    /// lexer-budget stop can be recorded in the same operation. The first cause
    /// is the causal one: without this, `stop_cause()` could name a different
    /// limit than the diagnostic vector reports.
    #[test]
    fn first_recorded_terminal_wins_and_begin_clears_it() {
        let mut ctx = ParserOperationContext::new(ParserConfigIdentity::production_default(), None);

        ctx.record_terminal(ParseStopCause::HeredocBudgetExhausted { limit: 4, usage: 9 });
        ctx.record_terminal(ParseStopCause::LexerBudgetExhausted);

        assert_eq!(
            ctx.take_terminal(),
            Some(ParseStopCause::HeredocBudgetExhausted { limit: 4, usage: 9 }),
            "a later terminal must not overwrite the first causal one"
        );

        ctx.record_terminal(ParseStopCause::LexerBudgetExhausted);
        ctx.begin();
        assert_eq!(ctx.take_terminal(), None, "a new operation must start with no terminal");
    }

    #[test]
    fn production_default_identity_is_stable() {
        assert_eq!(
            ParserConfigIdentity::production_default(),
            ParserConfigIdentity::production_default()
        );
        assert_eq!(
            ParserConfigIdentity::production_default().max_recursion_depth(),
            super::super::MAX_RECURSION_DEPTH
        );
    }

    #[test]
    fn enter_records_max_and_exit_unwinds_current() {
        let mut ctx = ParserOperationContext::new(ParserConfigIdentity::production_default(), None);
        ctx.enter_recursion().expect("depth 1");
        ctx.enter_recursion().expect("depth 2");
        assert_eq!(ctx.tracker.current_depth, 2);
        assert_eq!(ctx.tracker.max_depth_reached, 2);
        ctx.exit_recursion();
        assert_eq!(ctx.tracker.current_depth, 1);
        assert_eq!(ctx.tracker.max_depth_reached, 2);
        ctx.exit_recursion();
        assert_eq!(ctx.tracker.current_depth, 0);
        assert_eq!(ctx.tracker.max_depth_reached, 2);
    }

    #[test]
    fn exhaustion_checks_next_depth_without_entering() {
        let mut ctx = ParserOperationContext::new(ParserConfigIdentity::production_default(), None);
        for _ in 0..super::super::MAX_RECURSION_DEPTH {
            ctx.enter_recursion().expect("within limit");
        }
        let err = ctx.enter_recursion().expect_err("limit + 1 must fail");
        assert!(matches!(
            err,
            ParseError::RecursionDepthExhausted { depth, max_depth }
            if depth == super::super::MAX_RECURSION_DEPTH.saturating_add(1)
                && max_depth == super::super::MAX_RECURSION_DEPTH
        ));
        assert_eq!(ctx.tracker.current_depth, super::super::MAX_RECURSION_DEPTH);
        ctx.exit_recursion();
        assert_eq!(ctx.tracker.current_depth, super::super::MAX_RECURSION_DEPTH.saturating_sub(1));
    }

    #[test]
    fn begin_resets_tracker_and_allocates_a_new_operation_id() {
        let mut ctx = ParserOperationContext::new(ParserConfigIdentity::production_default(), None);
        ctx.enter_recursion().expect("depth");
        ctx.record_terminal(ParseStopCause::Cancelled);
        let first_id = ctx.operation_id;
        ctx.begin();
        assert_ne!(ctx.operation_id, first_id);
        assert_eq!(ctx.tracker.current_depth, 0);
        assert_eq!(ctx.tracker.max_depth_reached, 0);
        assert!(ctx.terminal.is_none());
        assert_eq!(ctx.config, ParserConfigIdentity::production_default());
    }

    #[test]
    fn operation_ids_are_unique() {
        let a = ParserOperationId::next();
        let b = ParserOperationId::next();
        assert_ne!(a, b);
    }
}
