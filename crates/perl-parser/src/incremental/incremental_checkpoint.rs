//! Incremental parser with lexer checkpointing
//!
//! This module provides a fully incremental parser that uses lexer checkpoints
//! to efficiently re-lex only the changed portions of the input.
//!
//! # Pipeline integration
//!
//! Token caching and `Parser::from_tokens` are now wired together:
//!
//! 1. `parse_with_checkpoints` collects **parser tokens** (trivia-filtered,
//!    kind-converted) and caches them alongside the lexer checkpoints.
//! 2. `reparse_from_checkpoint_two_sided` assembles a mixed token list from:
//!    - cached tokens before the left checkpoint (unchanged prefix)
//!    - freshly-lexed tokens between left and right checkpoints (affected region)
//!    - cached tokens after the right checkpoint, with byte shift applied (unchanged suffix)
//!    - Then calls `Parser::from_tokens` to skip re-lexing the unchanged portions.
//!
//! # Two-Sided Checkpoint Window
//!
//! The incremental parser uses a two-sided checkpoint window approach (#3527):
//!
//! - **Left checkpoint**: The nearest checkpoint at or before the edit start
//! - **Right checkpoint**: The nearest checkpoint at or after the edit end
//!
//! This replaces the previous fixed heuristic (+100 bytes) with checkpoint-based
//! bounds, providing more precise re-lexing regions and better cache utilization.
//!
//! The three-phase reparse algorithm ensures correctness by:
//! 1. Reusing cached tokens from the start up to the left checkpoint
//! 2. Re-lexing from the left checkpoint through the edit to the right checkpoint
//! 3. Reusing cached tokens from the right checkpoint to the end
//!
//! Edge cases are handled gracefully:
//! - No checkpoint before edit → relex from position 0
//! - No checkpoint after edit → relex to `source.len()`
//! - Checkpoint at edit boundary → minimal re-lexing scope
//!
//! # Segment-Level Metrics
//!
//! The incremental parser tracks segment-level metrics to diagnose cache efficiency
//! and fallback behavior. These metrics help understand how well the segment-based
//! caching system is working:
//!
//! - **`segments_reused_before`**: Count of segments reused before the edit.
//!   A high value indicates good cache coverage for the unchanged prefix.
//!
//! - **`segments_reused_after`**: Count of segments reused after the edit.
//!   A high value indicates good cache coverage for the unchanged suffix.
//!
//! - **`segments_invalidated`**: Count of segments invalidated during edit.
//!   A high value indicates high cache churn, which may suggest the need for
//!   more granular segments or different checkpoint placement strategies.
//!
//! - **`full_tail_fallbacks`**: Count of times we had to relex the entire tail
//!   because no cache hit was found after the edit. A high value indicates
//!   cache coverage gaps, which may suggest the need for more checkpoints
//!   in the tail region.
//!
//! These metrics can be accessed via [`CheckpointedIncrementalParser::stats()`]
//! and formatted using the `Display` implementation for debugging and monitoring.

use perl_lexer::{CheckpointCache, Checkpointable, LexerCheckpoint, PerlLexer};
use perl_parser_core::token_stream::{Token, TokenStream};
use perl_parser_core::{
    ast::Node,
    edit::Edit as OriginalEdit,
    error::{ParseError, ParseResult},
    parser::Parser,
};

/// Incremental parser with lexer checkpointing
pub struct CheckpointedIncrementalParser {
    /// Current source text
    source: String,
    /// Current parse tree
    tree: Option<Node>,
    /// Lexer checkpoint cache
    checkpoint_cache: CheckpointCache,
    /// Token cache for reuse — stores **parser** tokens (trivia-filtered, kind-converted).
    token_cache: TokenCache,
    /// Statistics
    stats: IncrementalStats,
}

/// A contiguous segment of cached parser tokens.
///
/// Each segment represents a range of source code that has been parsed and
/// whose tokens can be reused during incremental reparses.
#[derive(Debug, Clone)]
struct TokenSegment {
    /// Start byte position of this segment in the source.
    start: usize,
    /// End byte position of this segment in the source.
    end: usize,
    /// Parser tokens for this segment, in source order.
    tokens: Vec<Token>,
}

impl TokenSegment {
    /// Create a new token segment.
    fn new(start: usize, end: usize, tokens: Vec<Token>) -> Self {
        TokenSegment { start, end, tokens }
    }

    /// Check if this segment overlaps with the given range.
    fn overlaps(&self, start: usize, end: usize) -> bool {
        self.start < end && self.end > start
    }
}

/// Keep a shifted cached parser token in the stream.
///
/// Valid ordered geometry is preserved. After a negative byte shift that
/// clamps to an illegally empty span, the token becomes synthetic `Unknown`
/// (or EOF if even that constructor fails) instead of being dropped.
fn retain_shifted_cached_token(token: &Token, start: usize, end: usize) -> Token {
    match Token::new_checked(token.kind(), token.text.clone(), start, end) {
        Ok(token) => token,
        Err(_) => {
            let ordered_start = start.min(end);
            let ordered_end = start.max(end);
            Token::unknown_at(token.text.clone(), ordered_start, ordered_end)
                .unwrap_or_else(|_| Token::eof_at(ordered_start))
        }
    }
}

/// Cache for parser tokens to avoid re-lexing.
///
/// Stores [`Token`] values (from `perl-token`) rather than raw lexer tokens so
/// that the cached values can be fed directly to [`Parser::from_tokens`].
///
/// The cache is organized as a collection of independent segments, each
/// covering a contiguous range of source code. This allows for partial
/// invalidation when edits affect only part of the source, rather than
/// clearing the entire cache.
///
/// Segments are maintained in sorted order by their start position for
/// efficient binary search operations.
struct TokenCache {
    /// Cached token segments, sorted by start position.
    segments: Vec<TokenSegment>,
}

impl TokenCache {
    /// Create a new empty token cache.
    fn new() -> Self {
        TokenCache { segments: Vec::new() }
    }

    /// Return all segments that overlap with the given range.
    ///
    /// This is useful for determining which segments would be affected by
    /// an edit or for finding cached tokens in a specific region.
    ///
    /// # Arguments
    ///
    /// * `start` - Start byte position of the range.
    /// * `end` - End byte position of the range.
    ///
    /// # Returns
    ///
    /// A vector of segments overlapping the range `[start, end)`, in source order.
    fn get_segments_in_range(&self, start: usize, end: usize) -> Vec<TokenSegment> {
        self.segments.iter().filter(|seg| seg.overlaps(start, end)).cloned().collect()
    }

    /// Add a new segment to the cache, maintaining sorted order.
    ///
    /// If the new segment overlaps with existing segments, those segments are
    /// removed before adding the new one. This ensures the cache maintains
    /// non-overlapping segments.
    ///
    /// # Arguments
    ///
    /// * `segment` - The segment to add.
    fn add_segment(&mut self, segment: TokenSegment) {
        // Remove any overlapping segments
        self.segments.retain(|seg| !seg.overlaps(segment.start, segment.end));

        // Find insertion point to maintain sorted order
        let idx = self.segments.partition_point(|seg| seg.start < segment.start);

        self.segments.insert(idx, segment);
    }

    /// Invalidate segments that overlap with the given range.
    ///
    /// Unlike the monolithic cache which cleared entirely on any overlap,
    /// this only removes the affected segments, preserving unrelated cached
    /// tokens.
    ///
    /// # Arguments
    ///
    /// * `start` - Start byte position of the range to invalidate.
    /// * `end` - End byte position of the range to invalidate.
    fn invalidate_range(&mut self, start: usize, end: usize) {
        let mut rebuilt_segments = Vec::new();

        for segment in &self.segments {
            if !segment.overlaps(start, end) {
                rebuilt_segments.push(segment.clone());
                continue;
            }

            let before_tokens: Vec<Token> =
                segment.tokens.iter().filter(|token| token.end() <= start).cloned().collect();
            if let (Some(first), Some(last)) = (before_tokens.first(), before_tokens.last()) {
                rebuilt_segments.push(TokenSegment::new(first.start(), last.end(), before_tokens));
            }

            let after_tokens: Vec<Token> =
                segment.tokens.iter().filter(|token| token.start() >= end).cloned().collect();
            if let (Some(first), Some(last)) = (after_tokens.first(), after_tokens.last()) {
                rebuilt_segments.push(TokenSegment::new(first.start(), last.end(), after_tokens));
            }
        }

        rebuilt_segments.sort_by_key(|segment| segment.start);
        self.segments = rebuilt_segments;
    }

    /// Adjust segment positions after an edit.
    ///
    /// Segments that start after `edit_start` have their positions shifted
    /// by the difference between `new_len` and `old_len`. This keeps the
    /// cache consistent with the modified source.
    ///
    /// # Arguments
    ///
    /// * `edit_start` - Start byte position of the edit.
    /// * `old_len` - Length of the removed text.
    /// * `new_len` - Length of the inserted text.
    ///
    /// # Implementation notes
    ///
    /// Adjust segment bounds after an edit.
    ///
    /// Only `segment.start` and `segment.end` are shifted; individual token byte
    /// positions within each segment are intentionally left at their pre-edit
    /// coordinates.  Phase-3 in `reparse_from_checkpoint_two_sided` applies
    /// `byte_shift` to each reused token at consumption time, so the shift must
    /// be applied exactly once.  If `adjust_positions` also shifted token coords,
    /// Phase-3 would double-shift and produce wrong offsets.
    ///
    /// Consequence: `get_tokens_from(position)` and `get_tokens_before(position)`
    /// must be called with a position expressed in the same pre-edit coordinate
    /// space as the token offsets.  The left checkpoint sits at or before the
    /// edit start, where pre- and post-edit coincide, so `relex_start` is valid
    /// as-is; the right checkpoint was shifted into post-edit space by
    /// `checkpoint_cache.apply_edit`, so Phase-3 maps `relex_end` back by the
    /// edit's byte shift before the suffix lookup (#17397).  Passing post-edit
    /// `relex_end` directly drops or duplicates the tokens straddling a nonzero
    /// shift at the re-lex/suffix seam.  See the
    /// `test_adjust_positions_shifts_segment_bounds_not_token_coords` test for
    /// the invariant this method does guarantee.
    fn adjust_positions(&mut self, edit_start: usize, old_len: usize, new_len: usize) {
        let delta = new_len as isize - old_len as isize;

        if delta == 0 {
            return;
        }

        for segment in &mut self.segments {
            if segment.start >= edit_start {
                // Use saturating arithmetic to prevent underflow when delta
                // is negative and larger than the segment offset (#2457).
                segment.start = (segment.start as isize + delta).max(0) as usize;
                segment.end = (segment.end as isize + delta).max(0) as usize;
            }
        }
    }

    /// Return cached tokens whose `start` is `>= position`.
    ///
    /// This method maintains backward compatibility with the original
    /// monolithic cache API by collecting tokens from all relevant segments.
    ///
    /// # Arguments
    ///
    /// * `position` - The byte position to search from.
    ///
    /// # Returns
    ///
    /// A slice of tokens starting at or after `position`, or `None` if no
    /// cached tokens exist in that range.
    fn get_tokens_from(&self, position: usize) -> Option<Vec<Token>> {
        let mut all_tokens = Vec::new();
        for segment in &self.segments {
            for token in &segment.tokens {
                if token.start() >= position {
                    all_tokens.push(token.clone());
                }
            }
        }

        if all_tokens.is_empty() { None } else { Some(all_tokens) }
    }

    /// Return cached tokens that end at or before `position`.
    ///
    /// This method maintains backward compatibility with the original
    /// monolithic cache API by collecting tokens from all relevant segments.
    ///
    /// # Arguments
    ///
    /// * `position` - The byte position to search up to.
    ///
    /// # Returns
    ///
    /// A slice of tokens ending at or before `position`, or `None` if no
    /// cached tokens exist in that range.
    fn get_tokens_before(&self, position: usize) -> Option<Vec<Token>> {
        let mut all_tokens = Vec::new();
        for segment in &self.segments {
            for token in &segment.tokens {
                if token.end() <= position {
                    all_tokens.push(token.clone());
                }
            }
        }

        if all_tokens.is_empty() { None } else { Some(all_tokens) }
    }

    fn count_segments_with_tokens_before(&self, position: usize) -> usize {
        self.segments
            .iter()
            .filter(|segment| segment.tokens.iter().any(|token| token.end() <= position))
            .count()
    }

    fn count_segments_with_tokens_after(&self, position: usize) -> usize {
        self.segments
            .iter()
            .filter(|segment| segment.tokens.iter().any(|token| token.start() >= position))
            .count()
    }

    /// Add a new segment to the cache.
    ///
    /// This replaces the original `cache_tokens` method which replaced the
    /// entire cache. The new implementation adds tokens as an independent
    /// segment, allowing for partial invalidation.
    ///
    /// # Arguments
    ///
    /// * `start` - Start byte position of the segment.
    /// * `end` - End byte position of the segment.
    /// * `tokens` - Parser tokens for this segment.
    fn cache_tokens(&mut self, start: usize, end: usize, tokens: Vec<Token>) {
        if tokens.is_empty() {
            return;
        }

        let segment = TokenSegment::new(start, end, tokens);
        self.add_segment(segment);
    }
}

/// Statistics for incremental parsing
#[derive(Debug, Default)]
pub struct IncrementalStats {
    pub total_parses: usize,
    pub incremental_parses: usize,
    pub tokens_reused: usize,
    pub tokens_relexed: usize,
    pub checkpoints_used: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    /// Distance from edit start to the left checkpoint (in bytes)
    pub left_checkpoint_distance: usize,
    /// Distance from edit end to the right checkpoint (in bytes)
    pub right_checkpoint_distance: usize,
    /// Total bytes relexed during incremental parsing
    pub bytes_relexed: usize,
    /// Count of segments reused before the edit (cache efficiency metric)
    pub segments_reused_before: usize,
    /// Count of segments reused after the edit (cache efficiency metric)
    pub segments_reused_after: usize,
    /// Count of segments invalidated during edit (cache churn metric)
    pub segments_invalidated: usize,
    /// Count of times we had to relex the entire tail (cache coverage gaps)
    pub full_tail_fallbacks: usize,
    /// Total bytes re-lexed while handling full tail fallbacks.
    pub tail_fallback_bytes: usize,
}

impl std::fmt::Display for IncrementalStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Incremental Parsing Statistics:")?;
        writeln!(f, "  Total parses: {}", self.total_parses)?;
        writeln!(f, "  Incremental parses: {}", self.incremental_parses)?;
        writeln!(f, "  Tokens reused: {}", self.tokens_reused)?;
        writeln!(f, "  Tokens relexed: {}", self.tokens_relexed)?;
        writeln!(f, "  Checkpoints used: {}", self.checkpoints_used)?;
        writeln!(f, "  Cache hits: {}", self.cache_hits)?;
        writeln!(f, "  Cache misses: {}", self.cache_misses)?;
        writeln!(f, "  Left checkpoint distance: {} bytes", self.left_checkpoint_distance)?;
        writeln!(f, "  Right checkpoint distance: {} bytes", self.right_checkpoint_distance)?;
        writeln!(f, "  Bytes relexed: {}", self.bytes_relexed)?;
        writeln!(f, "  Segments reused before edit: {}", self.segments_reused_before)?;
        writeln!(f, "  Segments reused after edit: {}", self.segments_reused_after)?;
        writeln!(f, "  Segments invalidated: {}", self.segments_invalidated)?;
        writeln!(f, "  Full tail fallbacks: {}", self.full_tail_fallbacks)?;
        writeln!(f, "  Tail fallback bytes: {}", self.tail_fallback_bytes)?;
        Ok(())
    }
}

/// Simple edit structure for demos
#[derive(Debug, Clone)]
pub struct SimpleEdit {
    pub start: usize,
    pub end: usize,
    pub new_text: String,
}

impl SimpleEdit {
    /// Convert to original Edit format if needed
    pub fn to_original_edit(&self) -> OriginalEdit {
        // Simplified conversion - would need proper position tracking
        OriginalEdit::new(
            self.start,
            self.end,
            self.start + self.new_text.len(),
            perl_parser_core::position::Position::new(self.start, 0, 0),
            perl_parser_core::position::Position::new(self.end, 0, 0),
            perl_parser_core::position::Position::new(self.start + self.new_text.len(), 0, 0),
        )
    }
}

impl Default for CheckpointedIncrementalParser {
    fn default() -> Self {
        Self::new()
    }
}

impl CheckpointedIncrementalParser {
    /// Create a new incremental parser
    pub fn new() -> Self {
        CheckpointedIncrementalParser {
            source: String::new(),
            tree: None,
            checkpoint_cache: CheckpointCache::new(50), // Keep 50 checkpoints for large files (#2080)
            token_cache: TokenCache::new(),
            stats: IncrementalStats::default(),
        }
    }

    /// Parse the initial source
    pub fn parse(&mut self, source: String) -> ParseResult<Node> {
        self.source = source;
        self.stats.total_parses += 1;

        // Full parse with checkpoint collection
        let tree = self.parse_with_checkpoints()?;
        self.tree = Some(tree.clone());

        Ok(tree)
    }

    /// Apply an edit and reparse incrementally
    pub fn apply_edit(&mut self, edit: &SimpleEdit) -> ParseResult<Node> {
        self.validate_edit(edit)?;

        self.stats.total_parses += 1;
        self.stats.incremental_parses += 1;

        // Apply edit to source
        let new_content = &edit.new_text;
        self.source.replace_range(edit.start..edit.end, new_content);

        // Track segments that will be invalidated before invalidating
        let invalidated_segments = self.token_cache.get_segments_in_range(edit.start, edit.end);
        self.stats.segments_invalidated += invalidated_segments.len();

        // Invalidate token cache for edited range
        self.token_cache.invalidate_range(edit.start, edit.end);

        // Update checkpoint cache
        let old_len = edit.end - edit.start;
        let new_len = new_content.len();
        self.checkpoint_cache.apply_edit(edit.start, old_len, new_len);

        // Adjust token cache segment positions for the edit
        self.token_cache.adjust_positions(edit.start, old_len, new_len);

        // Find nearest checkpoints before and after the edit for two-sided window.
        // Right-side entries are geometry only: a shifted suffix checkpoint is
        // not a restore authority after fail-closed invalidation.
        let mut left_checkpoint = self.checkpoint_cache.find_before(edit.start).cloned();
        let right_checkpoint = self.checkpoint_cache.find_after(edit.start + new_len).cloned();

        if let Some(checkpoint) = left_checkpoint.as_mut()
            && checkpoint
                .rebind_to_source(&self.source, perl_source_identity::SourceGeneration::Unknown)
                .is_err()
        {
            self.stats.cache_misses += 1;
            return self.parse_with_checkpoints();
        }

        // An unrestorable left checkpoint must never be restored. Fail closed
        // to a full reparse instead of synthesizing default lexer state.
        let probe = PerlLexer::new(&self.source);
        if left_checkpoint.as_ref().is_some_and(|checkpoint| !probe.can_restore(checkpoint)) {
            self.stats.cache_misses += 1;
            return self.parse_with_checkpoints();
        }

        if left_checkpoint.is_some() || right_checkpoint.is_some() {
            self.stats.checkpoints_used += 1;
            self.reparse_from_checkpoint_two_sided(left_checkpoint, right_checkpoint, edit)
        } else {
            // No checkpoint found, full reparse
            self.parse_with_checkpoints()
        }
    }

    /// Validate that an edit's byte range is within bounds and aligned to UTF-8
    /// character boundaries, returning an error before any state mutation occurs.
    fn validate_edit(&self, edit: &SimpleEdit) -> ParseResult<()> {
        if edit.start > edit.end {
            return Err(ParseError::syntax(
                format!(
                    "invalid edit range: start {} is greater than end {}",
                    edit.start, edit.end
                ),
                edit.start,
            ));
        }

        if edit.end > self.source.len() {
            return Err(ParseError::syntax(
                format!(
                    "invalid edit range: end {} exceeds document length {}",
                    edit.end,
                    self.source.len()
                ),
                edit.end,
            ));
        }

        if !self.source.is_char_boundary(edit.start) {
            return Err(ParseError::syntax(
                format!(
                    "invalid edit boundary: start {} is not on a UTF-8 character boundary",
                    edit.start
                ),
                edit.start,
            ));
        }

        if !self.source.is_char_boundary(edit.end) {
            return Err(ParseError::syntax(
                format!(
                    "invalid edit boundary: end {} is not on a UTF-8 character boundary",
                    edit.end
                ),
                edit.end,
            ));
        }

        Ok(())
    }

    /// Parse with checkpoint collection and parser-token caching.
    ///
    /// Collects lexer checkpoints at pre-defined positions and caches the full
    /// set of **parser** tokens (trivia-filtered) so they can be reused during
    /// subsequent incremental reparses.
    ///
    /// # Checkpoint-distance contract (#13217, #17397)
    ///
    /// Each target in `[0, 100, 500, 1000, 5000]` is recorded at a token
    /// boundary at-or-after the target: every iteration drains all targets
    /// `<=` the previous boundary and records the checkpoint at the end of
    /// the token being scanned, so a target straddled by a token can neither
    /// be skipped nor block later targets. An edit below the largest
    /// recorded checkpoint therefore sees bounded left/right windows (the
    /// `checkpoint_distance` bench pins `<= 5000` for its 150/600/2000 edits
    /// against this guarantee). Right distance stays unbounded in general: with
    /// no checkpoint at-or-after the edit end the window falls back to EOF by
    /// design (see `test_checkpoint_window_reuses_suffix_without_tail_fallback`),
    /// so the `<= 5000` bound is a property of that fixture's geometry, not a
    /// library invariant — do not raise it without a contract-backed explanation.
    fn parse_with_checkpoints(&mut self) -> ParseResult<Node> {
        // A full reparse must rebuild both caches from the current source
        // state; carrying forward shifted checkpoints from a prior incremental
        // edit can poison later checkpoint selection.
        self.checkpoint_cache.clear();
        self.token_cache = TokenCache::new();

        let mut lexer = PerlLexer::new(&self.source);
        let mut raw_tokens = Vec::new();
        let mut checkpoint_positions = vec![0, 100, 500, 1000, 5000];

        // Collect raw lexer tokens and save checkpoints at specific positions
        let mut position = 0;
        while let Some(token) = lexer.next_token() {
            // Record each target at the token boundary closing the token
            // being scanned when the target is met: drain every target at or
            // behind the previous boundary so a straddled target can neither
            // be skipped nor block later ones. One checkpoint covers every
            // target met here (same lexer state; the cache replaces
            // same-position entries, #17401 review).
            let mut drained = false;
            while checkpoint_positions.first().is_some_and(|target| *target <= position) {
                checkpoint_positions.remove(0);
                drained = true;
            }
            if drained {
                let checkpoint = lexer.checkpoint();
                self.checkpoint_cache.add(checkpoint);
            }

            position = token.end;

            // Stop at EOF
            if matches!(token.token_type, perl_lexer::TokenType::EOF) {
                break;
            }

            raw_tokens.push(token);
        }

        // Convert raw lexer tokens to parser tokens (trivia-filtered + kind-mapped)
        // and cache them for reuse in incremental reparses.
        let parser_tokens = TokenStream::lexer_tokens_to_parser_tokens(raw_tokens);

        if let (Some(first), Some(last)) = (parser_tokens.first(), parser_tokens.last()) {
            let start = first.start();
            let end = last.end();
            self.token_cache.cache_tokens(start, end, parser_tokens);
        }

        // Full parse from source — this initial parse still uses the lexer
        // directly so that context-sensitive constructs (e.g. regex vs division)
        // are correctly disambiguated.
        let mut parser = Parser::new(&self.source);
        parser.parse()
    }

    /// Reparse using two-sided checkpoint windows.
    ///
    /// This method implements a two-sided checkpoint window approach for incremental
    /// parsing, which provides more precise bounds for re-lexing than the previous
    /// fixed heuristic (+100 bytes).
    ///
    /// # Two-Sided Checkpoint Window Algorithm
    ///
    /// The algorithm works in three phases:
    ///
    /// 1. **Phase 1 - Before the edit**: Find the nearest checkpoint before the edit
    ///    and reuse all cached tokens from the beginning of the source up to that
    ///    checkpoint position.
    ///
    /// 2. **Phase 2 - Between checkpoints**: Re-lex the region between the left
    ///    checkpoint (before the edit) and the right checkpoint (after the edit).
    ///    This ensures we capture any context-sensitive changes that might affect
    ///    tokenization beyond the immediate edit region.
    ///
    /// 3. **Phase 3 - After the edit**: Reuse all cached tokens from the right
    ///    checkpoint position to the end of the source, applying a byte shift to
    ///    account for the edit's size change.
    ///
    /// # Edge Cases
    ///
    /// - **No checkpoint before edit**: The relex region starts at position 0.
    /// - **No checkpoint after edit**: The relex region ends at `source.len()`.
    /// - **Checkpoint at edit boundary**: The checkpoint is used as-is, providing
    ///   minimal re-lexing scope.
    /// - **Edit spans multiple checkpoint boundaries**: All affected segments are
    ///   invalidated, and the relex region spans from the leftmost to rightmost
    ///   checkpoint boundaries.
    ///
    /// # Correctness
    ///
    /// The two-sided checkpoint window ensures correctness by:
    ///
    /// - Re-lexing from a stable checkpoint state (left checkpoint) to capture
    ///   context-sensitive tokenization changes.
    /// - Re-lexing through the edit and continuing until the next checkpoint to
    ///   ensure any ripple effects are captured.
    /// - Reusing cached tokens only from regions that are guaranteed to be
    ///   unaffected by the edit.
    ///
    /// # Arguments
    ///
    /// * `left_checkpoint` - Optional checkpoint before the edit (used to start re-lexing)
    /// * `right_checkpoint` - Optional checkpoint after the edit (used to stop re-lexing)
    /// * `edit` - The edit being applied
    ///
    /// # Returns
    ///
    /// The parsed AST node.
    fn reparse_from_checkpoint_two_sided(
        &mut self,
        left_checkpoint: Option<LexerCheckpoint>,
        right_checkpoint: Option<LexerCheckpoint>,
        edit: &SimpleEdit,
    ) -> ParseResult<Node> {
        // Calculate relex bounds using checkpoint positions
        let relex_start = left_checkpoint.as_ref().map(|cp| cp.position()).unwrap_or(0);
        let relex_end =
            right_checkpoint.as_ref().map(|cp| cp.position()).unwrap_or(self.source.len());

        // A zero-width window re-lexes nothing (Phase 2 breaks before pushing
        // any token), so a joining edit across it would silently drop the
        // joined token. Fail closed to a full reparse (#17401 review).
        if relex_start >= relex_end {
            self.stats.cache_misses += 1;
            return self.parse_with_checkpoints();
        }

        // Track checkpoint distances for statistics
        let edit_end = edit.start + edit.new_text.len();
        if edit.start >= relex_start {
            self.stats.left_checkpoint_distance = edit.start - relex_start;
        }
        if relex_end >= edit_end {
            self.stats.right_checkpoint_distance = relex_end - edit_end;
        }

        let mut parser_tokens: Vec<Token> = Vec::new();
        let mut newly_lexed_parser_tokens: Vec<Token> = Vec::new();

        // --- Phase 1: reuse cached tokens before the left checkpoint ---
        let segments_before = self.token_cache.count_segments_with_tokens_before(relex_start);
        self.stats.segments_reused_before += segments_before;
        let cached_before = self.token_cache.get_tokens_before(relex_start);

        // If we cannot prove unchanged prefix reuse for a nonzero relex window,
        // preserve correctness by rebuilding from a full parse.
        if relex_start > 0 && cached_before.is_none() {
            self.stats.cache_misses += 1;
            return self.parse_with_checkpoints();
        }

        if let Some(cached) = cached_before {
            self.stats.cache_hits += 1;
            let reused_count = cached.len();
            parser_tokens.extend(cached);
            self.stats.tokens_reused += reused_count;
        }

        // --- Phase 2: re-lex the region between checkpoints ---
        // Restore lexer at left checkpoint position (or start of source)
        let mut lexer = PerlLexer::new(&self.source);
        if let Some(cp) = left_checkpoint.as_ref()
            && lexer.restore(cp).is_err()
        {
            self.stats.cache_misses += 1;
            return self.parse_with_checkpoints();
        }

        let mut raw_relexed: Vec<perl_lexer::Token> = Vec::new();
        let mut bytes_relexed_this_phase = 0usize;

        loop {
            match lexer.next_token() {
                Some(token) if matches!(token.token_type, perl_lexer::TokenType::EOF) => break,
                Some(token) => {
                    let token_end = token.end;
                    let token_start = token.start;
                    if token_start >= relex_end {
                        break;
                    }
                    raw_relexed.push(token);
                    self.stats.tokens_relexed += 1;
                    bytes_relexed_this_phase += token_end - token_start;
                    if token_end >= relex_end {
                        break;
                    }
                }
                None => break,
            }
        }
        self.stats.bytes_relexed += bytes_relexed_this_phase;

        let converted = TokenStream::lexer_tokens_to_parser_tokens(raw_relexed);
        newly_lexed_parser_tokens.extend(converted.iter().cloned());
        parser_tokens.extend(converted);

        // --- Phase 3: reuse cached tokens after the right checkpoint ---
        let byte_shift: isize = edit.new_text.len() as isize - (edit.end - edit.start) as isize;

        if right_checkpoint.is_some() {
            // Phase 2 finishes the token straddling `relex_end`, so the
            // re-lexed span runs past it; the suffix must start after the
            // ACTUAL re-lexed end, or tokens in the overhang are both
            // re-lexed and reused (#17401 review). `relex_end` is post-edit
            // geometry (the right checkpoint was shifted by
            // `CheckpointCache::apply_edit`), but cached tokens still carry
            // pre-edit coordinates. Map the suffix lookup back to pre-edit
            // space so the Phase-2/Phase-3 seam neither drops nor duplicates
            // tokens when the byte shift is nonzero (#17397).
            // (The prefix side needs no mapping: the left checkpoint sits at
            // or before the edit start, where pre- and post-edit coincide.)
            let actual_relex_end =
                newly_lexed_parser_tokens.last().map(|token| token.end()).unwrap_or(relex_end);
            let suffix_lookup = (actual_relex_end as isize - byte_shift).max(0) as usize;
            let segments_after = self.token_cache.count_segments_with_tokens_after(suffix_lookup);
            self.stats.segments_reused_after += segments_after;

            if let Some(cached) = self.token_cache.get_tokens_from(suffix_lookup) {
                self.stats.cache_hits += 1;
                for token in cached {
                    // Adjust byte positions to account for the inserted/removed bytes.
                    // Use max(0) to prevent underflow on negative shifts (#2457).
                    let start = (token.start() as isize + byte_shift).max(0) as usize;
                    let end = (token.end() as isize + byte_shift).max(0) as usize;
                    parser_tokens.push(retain_shifted_cached_token(&token, start, end));
                    self.stats.tokens_reused += 1;
                }
            } else {
                self.stats.cache_misses += 1;
                self.stats.full_tail_fallbacks += 1;
                // No cache hit — lex the remainder of the source.
                let mut raw_tail: Vec<perl_lexer::Token> = Vec::new();
                let mut tail_bytes = 0usize;
                while let Some(token) = lexer.next_token() {
                    if matches!(token.token_type, perl_lexer::TokenType::EOF) {
                        break;
                    }
                    tail_bytes += token.end - token.start;
                    raw_tail.push(token);
                    self.stats.tokens_relexed += 1;
                }
                self.stats.tail_fallback_bytes += tail_bytes;
                let tail_converted = TokenStream::lexer_tokens_to_parser_tokens(raw_tail);
                newly_lexed_parser_tokens.extend(tail_converted.iter().cloned());
                parser_tokens.extend(tail_converted);
            }
        }

        // Update token cache only for the freshly re-lexed region so preserved
        // prefix/suffix segments remain available for future edits.
        if let (Some(first), Some(last)) =
            (newly_lexed_parser_tokens.first(), newly_lexed_parser_tokens.last())
        {
            let start = first.start();
            let end = last.end();
            self.token_cache.cache_tokens(start, end, newly_lexed_parser_tokens);
        }

        // A buffered stream cannot authorize a contextual angle scan. Rebuild
        // both caches and the tree from the edited source on that typed refusal.
        let mut parser = Parser::from_tokens(parser_tokens, &self.source);
        let tree = match parser.parse() {
            Err(ParseError::AngleContextFallback { .. }) => {
                self.stats.cache_misses += 1;
                self.parse_with_checkpoints()?
            }
            result => result?,
        };
        self.tree = Some(tree.clone());

        Ok(tree)
    }

    /// Get parsing statistics
    pub fn stats(&self) -> &IncrementalStats {
        &self.stats
    }

    /// Clear all caches
    pub fn clear_caches(&mut self) {
        self.checkpoint_cache.clear();
        self.token_cache = TokenCache::new();
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use perl_parser_core::NodeKind;
    use perl_parser_core::token_stream::TokenKind;
    use perl_tdd_support::{must, must_some, must_some_with, must_with};

    /// Cache-geometry tests care about span overlap, not identifier spelling.
    /// Pad a single label character so `text.len()` matches `end - start`.
    fn ident_at(label: char, start: usize, end: usize) -> Token {
        let width = end.saturating_sub(start);
        let text = label.to_string().repeat(width);
        Token::new_checked(TokenKind::Identifier, text, start, end).expect("valid token")
    }

    #[test]
    fn retain_shifted_cached_token_keeps_valid_geometry() {
        let token = Token::new_checked(TokenKind::Identifier, "x", 10, 11).expect("valid token");
        let shifted = retain_shifted_cached_token(&token, 4, 5);
        assert_eq!(shifted.kind(), TokenKind::Identifier);
        assert_eq!(shifted.start(), 4);
        assert_eq!(shifted.end(), 5);
        assert_eq!(&*shifted.text, "x");
    }

    #[test]
    fn retain_shifted_cached_token_does_not_drop_clamped_empty_identifier() {
        let token = Token::new_checked(TokenKind::Identifier, "x", 1, 2).expect("valid token");
        let shifted = retain_shifted_cached_token(&token, 0, 0);
        assert_eq!(shifted.kind(), TokenKind::Eof);
        assert_eq!(shifted.start(), 0);
        assert_eq!(shifted.end(), 0);
        assert_eq!(&*shifted.text, "");
    }

    #[test]
    fn test_checkpoint_incremental_parsing() {
        let mut parser = CheckpointedIncrementalParser::new();

        // Initial parse
        let source = "my $x = 42;\nmy $y = 99;\n".to_string();
        let tree1 = must(parser.parse(source));

        // Edit: change 42 to 4242
        let edit = SimpleEdit { start: 8, end: 10, new_text: "4242".to_string() };

        let tree2 = must(parser.apply_edit(&edit));

        // Check stats
        let stats = parser.stats();
        assert_eq!(stats.total_parses, 2);
        assert_eq!(stats.incremental_parses, 1);
        assert!(stats.checkpoints_used > 0 || stats.tokens_relexed > 0);

        // Trees should be structurally similar
        if let (NodeKind::Program { statements: s1 }, NodeKind::Program { statements: s2 }) =
            (&tree1.kind, &tree2.kind)
        {
            assert_eq!(s1.len(), s2.len());
        } else {
            unreachable!("Expected program nodes");
        }
    }

    #[test]
    fn test_checkpoint_cache_update() {
        let mut parser = CheckpointedIncrementalParser::new();

        // Parse a larger file
        let mut expected_source = "my $x = 1;\n".repeat(20);
        must(parser.parse(expected_source.clone()));

        // Multiple edits
        let edit1 = SimpleEdit { start: 8, end: 9, new_text: "42".to_string() };
        must(parser.apply_edit(&edit1));
        expected_source.replace_range(edit1.start..edit1.end, &edit1.new_text);
        let checkpoints_after_first = parser.stats().checkpoints_used;
        let cache_events_after_first = parser.stats().cache_hits + parser.stats().cache_misses;

        let edit2 = SimpleEdit { start: 20, end: 21, new_text: "99".to_string() };
        let incremental_tree = must(parser.apply_edit(&edit2));
        expected_source.replace_range(edit2.start..edit2.end, &edit2.new_text);

        let stats = parser.stats();
        assert_eq!(stats.incremental_parses, 2);
        assert!(
            stats.checkpoints_used > checkpoints_after_first,
            "expected second edit to exercise checkpoint bookkeeping, got {stats:?}"
        );
        assert!(
            stats.cache_hits + stats.cache_misses > cache_events_after_first,
            "expected second edit to consult cache bookkeeping, got {stats:?}"
        );

        let mut full = CheckpointedIncrementalParser::new();
        let full_tree = must(full.parse(expected_source));
        assert_eq!(incremental_tree, full_tree, "incremental tree diverged from fresh full parse");
    }

    #[test]
    fn test_checkpointed_reparse_tracks_cache_or_fallback_path() {
        // The current cache is still monolithic, so an interior edit can
        // conservatively fall back to a full reparse once the unchanged prefix
        // can no longer be proven safe. What remains guaranteed is that the
        // incremental checkpoint/cache path is exercised and accounted for.
        let mut parser = CheckpointedIncrementalParser::new();

        // Source large enough to establish checkpoints and cached tokens.
        let source = format!("my $preamble = {};\n", "1".repeat(5));
        must(parser.parse(source.clone()));

        // Edit after the preamble so the incremental path consults the checkpoint window.
        let edit_start = source.find('=').unwrap_or(13) + 2; // just past `= `
        let edit_end = edit_start + 5; // covers "11111"
        let edit = SimpleEdit { start: edit_start, end: edit_end, new_text: "99999".to_string() };

        let checkpoints_before = parser.stats().checkpoints_used;
        let cache_events_before = parser.stats().cache_hits + parser.stats().cache_misses;

        let incremental_tree = must(parser.apply_edit(&edit));
        let mut expected_source = source;
        expected_source.replace_range(edit.start..edit.end, &edit.new_text);

        let stats = parser.stats();
        assert_eq!(stats.incremental_parses, 1);
        assert!(
            stats.checkpoints_used > checkpoints_before,
            "expected checkpoint bookkeeping from incremental reparse, got {stats:?}"
        );
        assert!(
            stats.cache_hits + stats.cache_misses > cache_events_before,
            "expected cache bookkeeping from incremental reparse or conservative fallback, got {stats:?}"
        );

        let mut full = CheckpointedIncrementalParser::new();
        let full_tree = must(full.parse(expected_source));
        assert_eq!(incremental_tree, full_tree, "incremental tree diverged from fresh full parse");
    }

    #[test]
    fn checkpoint_edit_rebuilds_angle_from_live_source() {
        let source = "my $value = <a b>; my $after = 7;";
        let mut incremental = CheckpointedIncrementalParser::new();
        must(incremental.parse(source.to_owned()));
        let start = must_some(source.find('7'));
        let edit = SimpleEdit { start, end: start + 1, new_text: "8".to_owned() };
        let tree = must_with(incremental.apply_edit(&edit), "buffered angle needs live rebuild");
        let stats = incremental.stats();
        assert_eq!(stats.checkpoints_used, 1);
        assert!(stats.tokens_reused > 0 && stats.tokens_relexed > 0, "{stats:?}");
        let edited = source.replace('7', "8");
        assert_eq!(tree, must(Parser::new(&edited).parse()));
        assert_eq!(incremental.tree.as_ref(), Some(&tree));
    }

    #[test]
    fn test_full_fallback_rebuilds_checkpoint_cache() {
        let source = "my $value = 1;\n".repeat(80);
        let edit = SimpleEdit { start: 125, end: 126, new_text: "999".to_string() };

        let mut edited_source = source.clone();
        edited_source.replace_range(edit.start..edit.end, &edit.new_text);

        let mut incremental = CheckpointedIncrementalParser::new();
        must(incremental.parse(source));
        // Force the fail-closed full-reparse path. Dense at-or-after
        // checkpoints (#17397) route this edit through the incremental path,
        // which keeps shifted — not rebuilt — checkpoints, so the bare edit no
        // longer reaches the fallback whose cache rebuild this test pins. An
        // unrestorable left candidate (mid-token offset 125, which no live
        // checkpoint can occupy) makes `apply_edit` fall back to
        // `parse_with_checkpoints`, mirroring
        // `test_invalidated_checkpoint_falls_back_before_restore`.
        #[expect(deprecated, reason = "test-only unrestorable cache key, not a live boundary")]
        incremental.checkpoint_cache.add(LexerCheckpoint::at_position(edit.start));
        must(incremental.apply_edit(&edit));
        assert_eq!(
            incremental.stats().checkpoints_used,
            0,
            "injected checkpoint must force the fallback path, got {:?}",
            incremental.stats()
        );
        assert!(
            incremental.stats().cache_misses > 0,
            "injected checkpoint must trigger the conservative fallback, got {:?}",
            incremental.stats()
        );

        let mut full = CheckpointedIncrementalParser::new();
        must(full.parse(edited_source.clone()));

        for query in (0..=edited_source.len()).step_by(17) {
            let incremental_before =
                incremental.checkpoint_cache.find_before(query).map(|cp| cp.position());
            let full_before = full.checkpoint_cache.find_before(query).map(|cp| cp.position());
            assert_eq!(incremental_before, full_before, "mismatched left checkpoint at {query}");

            let incremental_after =
                incremental.checkpoint_cache.find_after(query).map(|cp| cp.position());
            let full_after = full.checkpoint_cache.find_after(query).map(|cp| cp.position());
            assert_eq!(incremental_after, full_after, "mismatched right checkpoint at {query}");
        }
    }

    #[test]
    fn test_invalidated_checkpoint_falls_back_before_restore() {
        let source = "my $value = 1;\n".repeat(25);
        let edit = SimpleEdit { start: 90, end: 110, new_text: String::new() };

        let mut parser = CheckpointedIncrementalParser::new();
        must(parser.parse(source.clone()));

        // Force an unrestorable position label to be the left restore
        // candidate. Production restore must fail closed rather than treat
        // `at_position` as a live boundary.
        #[expect(deprecated, reason = "test-only unrestorable cache key, not a live boundary")]
        parser.checkpoint_cache.add(LexerCheckpoint::at_position(90));
        let tree = must(parser.apply_edit(&edit));

        let mut expected_source = source;
        expected_source.replace_range(edit.start..edit.end, &edit.new_text);
        let mut full = CheckpointedIncrementalParser::new();
        let full_tree = must(full.parse(expected_source));

        assert_eq!(
            tree, full_tree,
            "invalidated checkpoint path must produce the same tree as a full parse"
        );
        assert_eq!(
            parser.stats().checkpoints_used,
            0,
            "invalidated checkpoint must not be restored"
        );
        assert!(
            parser.stats().cache_misses > 0,
            "invalidated checkpoint must trigger the conservative fallback"
        );
    }

    #[test]
    fn test_invalidate_range_splits_segment_and_preserves_non_overlapping_tokens() {
        let mut cache = TokenCache::new();
        let tokens = vec![
            ident_at('a', 0, 10),
            ident_at('b', 10, 20),
            ident_at('c', 20, 30),
            ident_at('d', 30, 40),
        ];
        cache.cache_tokens(0, 40, tokens);

        cache.invalidate_range(15, 25);

        assert_eq!(cache.segments.len(), 2, "overlap invalidation should split one segment");
        assert_eq!(cache.segments[0].start, 0);
        assert_eq!(cache.segments[0].end, 10);
        assert_eq!(cache.segments[1].start, 30);
        assert_eq!(cache.segments[1].end, 40);
    }

    #[test]
    fn test_checkpoint_window_reuses_suffix_without_tail_fallback() {
        let mut parser = CheckpointedIncrementalParser::new();
        let source = "my $x = 1;\n".repeat(140);
        must(parser.parse(source.clone()));

        let edit = SimpleEdit { start: 545, end: 546, new_text: "777".to_string() };
        let incremental_tree = must(parser.apply_edit(&edit));

        let stats = parser.stats();
        assert!(stats.segments_reused_before > 0, "expected prefix segment reuse, got {stats:?}");
        assert_eq!(
            stats.full_tail_fallbacks, 0,
            "missing-right-checkpoint path should not be counted as tail fallback, got {stats:?}"
        );
        assert!(stats.bytes_relexed > 0, "expected bounded relex bytes, got {stats:?}");
        assert!(
            stats.bytes_relexed <= source.len(),
            "relexed bytes should be bounded by source length, got {stats:?}"
        );

        let mut expected_source = source;
        expected_source.replace_range(edit.start..edit.end, &edit.new_text);
        let mut full = CheckpointedIncrementalParser::new();
        let full_tree = must(full.parse(expected_source));
        assert_eq!(incremental_tree, full_tree, "incremental tree diverged from fresh full parse");
    }

    /// Mirror of the `checkpoint_distance` bench fixture
    /// (`crates/perl-incremental-parsing/benches/incremental_parsing_benchmarks.rs`).
    /// Kept byte-identical so this test pins the geometry the bench asserts on;
    /// update both together if the fixture ever changes.
    fn bench_fixture_with_checkpoints() -> String {
        let mut source = String::new();

        source.push_str("# Preamble to position 100\n");
        for i in 0..20 {
            source.push_str(&format!("my $var{i} = {i};\n"));
        }

        source.push_str("\n# Content between 100 and 500\n");
        for i in 0..100 {
            source.push_str(&format!("my $mid{i} = {};\n", i * 2));
        }

        source.push_str("\n# Content between 500 and 1000\n");
        for i in 0..250 {
            source.push_str(&format!("my $late{i} = {};\n", i * 3));
        }

        source.push_str("\n# Content beyond 1000\n");
        for i in 0..1000 {
            source.push_str(&format!("my $end{i} = {};\n", i * 4));
        }

        source
    }

    #[test]
    fn test_bench_fixture_records_checkpoint_at_or_after_each_target() {
        // Regression test for #17397 (contract question from #13217): every
        // checkpoint target must resolve to a recorded checkpoint at-or-after
        // it, so the `checkpoint_distance` bench edits see bounded windows.
        let source = bench_fixture_with_checkpoints();
        assert_eq!(
            source.len(),
            25_262,
            "fixture transcription must match the bench geometry that panicked with 25107"
        );

        let mut parser = CheckpointedIncrementalParser::new();
        must_with(parser.parse(source.clone()), "bench fixture must parse");

        // Density: all five targets sit below EOF, so all five must record.
        // Before the fix only targets hit by exact token-end equality survived.
        assert_eq!(
            parser.checkpoint_cache.len(),
            5,
            "each target in [0, 100, 500, 1000, 5000] must record a checkpoint"
        );

        // At-or-after with locality: the fixture is short `my $v = N;` lines,
        // so the closing boundary of the token scanned when a target is met
        // stays well within 100 bytes beyond it; a skipped target would
        // resolve >= 400 bytes out (the smallest gap between later targets).
        for target in [0, 100, 500, 1000, 5000] {
            let checkpoint = must_some_with(
                parser.checkpoint_cache.find_after(target),
                format!("target {target} must resolve to a checkpoint at-or-after it"),
            );
            assert!(
                checkpoint.position() >= target,
                "target {target} resolved behind itself at {}",
                checkpoint.position()
            );
            assert!(
                checkpoint.position() - target < 100,
                "target {target} overshot to {}",
                checkpoint.position()
            );
        }

        // Behavioral contract: the bench's edits must take the incremental path
        // (`checkpoints_used == 1` pins this; the fallback leaves distances at
        // 0 and would pass the bounds below vacuously), see bounded windows,
        // and produce trees identical to a fresh full parse.
        for pos in [150, 600, 2000] {
            let mut parser = CheckpointedIncrementalParser::new();
            must_with(parser.parse(source.clone()), "bench fixture must parse");
            let edit = SimpleEdit { start: pos, end: pos + 5, new_text: "xxxxx".to_string() };
            let incremental_tree =
                must_with(parser.apply_edit(&edit), format!("edit at {pos} must apply"));
            let stats = parser.stats();
            assert_eq!(
                stats.checkpoints_used, 1,
                "edit at {pos} must take the incremental path, got {stats:?}"
            );
            assert!(
                stats.left_checkpoint_distance <= 5000,
                "left checkpoint distance too large for edit at {pos}: {}",
                stats.left_checkpoint_distance
            );
            assert!(
                stats.right_checkpoint_distance <= 5000,
                "right checkpoint distance too large for edit at {pos}: {}",
                stats.right_checkpoint_distance
            );

            let mut expected_source = source.clone();
            expected_source.replace_range(edit.start..edit.end, &edit.new_text);
            let mut full = CheckpointedIncrementalParser::new();
            let full_tree = must_with(full.parse(expected_source), "edited fixture must parse");
            assert_eq!(
                incremental_tree, full_tree,
                "incremental tree diverged from fresh full parse for edit at {pos}"
            );
        }

        // Shifted edits must keep the re-lex/suffix seam exact in both
        // directions: the suffix lookup runs in pre-edit coordinates while the
        // re-lex window runs in post-edit coordinates (#17397).
        for (start, end, new_text) in
            [(600, 600, "hello"), (600, 605, ""), (2000, 2000, "world"), (2000, 2010, "")]
        {
            let mut parser = CheckpointedIncrementalParser::new();
            must_with(parser.parse(source.clone()), "bench fixture must parse");
            let edit = SimpleEdit { start, end, new_text: new_text.to_string() };
            let incremental_tree =
                must_with(parser.apply_edit(&edit), format!("edit at {start}..{end} must apply"));
            let stats = parser.stats();
            assert_eq!(
                stats.checkpoints_used, 1,
                "edit at {start}..{end} must take the incremental path, got {stats:?}"
            );
            assert!(
                stats.left_checkpoint_distance <= 5000 && stats.right_checkpoint_distance <= 5000,
                "unbounded window for edit at {start}..{end}, got {stats:?}"
            );

            let mut expected_source = source.clone();
            expected_source.replace_range(edit.start..edit.end, &edit.new_text);
            let mut full = CheckpointedIncrementalParser::new();
            let full_tree = must_with(full.parse(expected_source), "edited fixture must parse");
            assert_eq!(
                incremental_tree, full_tree,
                "incremental tree diverged from fresh full parse for edit at {start}..{end}"
            );
        }
    }

    #[test]
    fn test_boundary_deletion_joining_tokens_matches_full_parse() {
        // Regression probe for #17401 review (checkpoint-boundary deletion):
        // deleting a separator exactly at a recorded checkpoint must not
        // drop the joined token. Sweep small deletions at and around every
        // recorded checkpoint of the bench fixture; each must produce a
        // tree identical to a fresh full parse (the incremental path and
        // the fail-closed fallback agree by construction, so any divergence
        // is a wrong incremental tree).
        let source = bench_fixture_with_checkpoints();
        let mut probe = CheckpointedIncrementalParser::new();
        must_with(probe.parse(source.clone()), "bench fixture must parse");
        let mut checkpoints = Vec::new();
        let mut cursor = 0;
        while let Some(found) = probe.checkpoint_cache.find_after(cursor).map(|cp| cp.position()) {
            checkpoints.push(found);
            cursor = found + 1;
        }
        assert!(checkpoints.len() >= 2, "sweep needs recorded checkpoints, got {checkpoints:?}");

        let mut incremental_taken = 0usize;
        for origin in &checkpoints {
            for delta in [-2isize, -1, 0, 1] {
                for len in [1usize, 3] {
                    let start = origin.saturating_add_signed(delta);
                    let end = (start + len).min(source.len());
                    if start >= end {
                        continue;
                    }
                    let mut parser = CheckpointedIncrementalParser::new();
                    must_with(parser.parse(source.clone()), "bench fixture must parse");
                    let edit = SimpleEdit { start, end, new_text: String::new() };
                    let incremental_tree = must_with(
                        parser.apply_edit(&edit),
                        format!("deletion at {start}..{end} must apply"),
                    );
                    if parser.stats().checkpoints_used == 1 {
                        incremental_taken += 1;
                    }
                    let mut expected_source = source.clone();
                    expected_source.replace_range(start..end, "");
                    let mut full = CheckpointedIncrementalParser::new();
                    let full_tree =
                        must_with(full.parse(expected_source), "edited fixture must parse");
                    assert_eq!(
                        incremental_tree,
                        full_tree,
                        "incremental tree diverged from fresh full parse for \
                         deletion at {start}..{end} near checkpoint {origin}, \
                         stats {:?}",
                        parser.stats()
                    );
                }
            }
        }
        assert!(
            incremental_taken > 0,
            "sweep must exercise the incremental path at least once, all fell back"
        );
    }

    #[test]
    fn test_consecutive_trivia_insertions_match_full_parse() {
        // Regression probe for #17401 review (cumulative shifts): retained
        // suffix segments keep pre-edit coordinates in the cache while only
        // segment bounds shift, so a second shifted edit must still resolve
        // suffix tokens at correct offsets. Two consecutive trivia-only
        // insertions (no parser tokens produced) must each take the
        // incremental path and agree with a fresh full parse.
        let source = bench_fixture_with_checkpoints();
        let mut parser = CheckpointedIncrementalParser::new();
        must_with(parser.parse(source.clone()), "bench fixture must parse");
        let mut expected_source = source.clone();
        for (start, new_text) in
            [(600usize, " "), (600usize, " ".repeat(50).leak() as &str), (2000usize, "  ")]
        {
            let edit = SimpleEdit { start, end: start, new_text: new_text.to_string() };
            let used_before = parser.stats().checkpoints_used;
            let incremental_tree =
                must_with(parser.apply_edit(&edit), format!("insertion at {start} must apply"));
            let stats = parser.stats();
            assert_eq!(
                stats.checkpoints_used - used_before,
                1,
                "insertion at {start} must take the incremental path, got {stats:?}"
            );
            expected_source.insert_str(start, new_text);
            let mut full = CheckpointedIncrementalParser::new();
            let full_tree =
                must_with(full.parse(expected_source.clone()), "edited fixture must parse");
            assert_eq!(
                incremental_tree, full_tree,
                "incremental tree diverged from fresh full parse after insertion at {start}"
            );
        }
    }

    #[test]
    fn test_invalidate_range_non_overlapping_preserves_all_segments() {
        // A range that doesn't touch any segment must leave the cache intact.
        let mut cache = TokenCache::new();
        let tokens = vec![ident_at('a', 0, 10), ident_at('b', 10, 20)];
        cache.cache_tokens(0, 20, tokens);

        // Invalidate a range entirely after the cached segment — no overlap.
        cache.invalidate_range(30, 50);

        assert_eq!(
            cache.segments.len(),
            1,
            "non-overlapping invalidation should leave segment intact"
        );
        assert_eq!(cache.segments[0].start, 0);
        assert_eq!(cache.segments[0].end, 20);
        assert_eq!(cache.segments[0].tokens.len(), 2);
    }

    #[test]
    fn test_invalidate_range_entirely_inside_segment_drops_middle_tokens() {
        // Invalidating a range that is entirely inside a segment that has tokens
        // on both sides must produce two sub-segments, neither empty.
        let mut cache = TokenCache::new();
        let tokens = vec![
            ident_at('a', 0, 5),
            ident_at('b', 5, 10),
            ident_at('c', 10, 15),
            ident_at('d', 15, 20),
        ];
        cache.cache_tokens(0, 20, tokens);

        // Invalidate exactly the middle two tokens' span.
        cache.invalidate_range(5, 15);

        assert_eq!(cache.segments.len(), 2, "should produce prefix and suffix sub-segments");

        // Prefix: only token "a" [0,5] has end <= 5.
        assert_eq!(cache.segments[0].start, 0);
        assert_eq!(cache.segments[0].end, 5);
        assert_eq!(cache.segments[0].tokens.len(), 1);

        // Suffix: only token "d" [15,20] has start >= 15.
        assert_eq!(cache.segments[1].start, 15);
        assert_eq!(cache.segments[1].end, 20);
        assert_eq!(cache.segments[1].tokens.len(), 1);
    }

    #[test]
    fn test_get_segments_in_range_returns_only_overlapping_segments_in_order() {
        let mut cache = TokenCache::new();
        cache.cache_tokens(30, 40, vec![ident_at('c', 30, 40)]);
        cache.cache_tokens(0, 10, vec![ident_at('a', 0, 10)]);
        cache.cache_tokens(15, 25, vec![ident_at('b', 15, 25)]);

        let segments = cache.get_segments_in_range(8, 31);

        assert_eq!(segments.len(), 3, "range should overlap all three segment edges");
        assert_eq!(segments[0].start, 0, "segments should stay sorted after out-of-order insert");
        assert_eq!(segments[1].start, 15);
        assert_eq!(segments[2].start, 30);

        let boundary_only = cache.get_segments_in_range(10, 15);
        assert!(
            boundary_only.is_empty(),
            "half-open ranges touching only segment boundaries must not overlap"
        );
    }

    #[test]
    fn test_add_segment_replaces_overlaps_without_dropping_neighbors() {
        let mut cache = TokenCache::new();
        cache.cache_tokens(0, 10, vec![ident_at('a', 0, 10)]);
        cache.cache_tokens(20, 30, vec![ident_at('b', 20, 30)]);
        cache.cache_tokens(40, 50, vec![ident_at('c', 40, 50)]);

        cache.add_segment(TokenSegment::new(25, 45, vec![ident_at('r', 25, 45)]));

        assert_eq!(cache.segments.len(), 2, "new segment should replace both overlaps");
        assert_eq!(cache.segments[0].start, 0, "non-overlapping prefix segment should remain");
        assert_eq!(cache.segments[0].end, 10);
        assert_eq!(cache.segments[1].start, 25, "replacement should be inserted in order");
        assert_eq!(cache.segments[1].end, 45);
    }

    #[test]
    fn test_cache_tokens_ignores_empty_token_segments() {
        let mut cache = TokenCache::new();

        cache.cache_tokens(5, 10, Vec::new());

        assert!(cache.segments.is_empty(), "empty token vectors should not create segments");
        assert!(cache.get_tokens_before(10).is_none());
        assert!(cache.get_tokens_from(5).is_none());
    }

    #[test]
    fn test_token_lookup_and_segment_counts_span_multiple_segments() {
        let mut cache = TokenCache::new();
        cache.cache_tokens(0, 20, vec![ident_at('a', 0, 5), ident_at('b', 10, 20)]);
        cache.cache_tokens(30, 50, vec![ident_at('c', 30, 35), ident_at('d', 45, 50)]);

        let before = must_some(cache.get_tokens_before(35));
        let after = must_some(cache.get_tokens_from(10));

        assert_eq!(before.len(), 3, "tokens ending at the boundary should be included");
        assert_eq!(after.len(), 3, "tokens starting at the boundary should be included");
        assert_eq!(cache.count_segments_with_tokens_before(35), 2);
        assert_eq!(cache.count_segments_with_tokens_after(10), 2);
        assert_eq!(cache.count_segments_with_tokens_before(0), 0);
        assert_eq!(cache.count_segments_with_tokens_after(50), 0);
    }

    #[test]
    fn test_adjust_positions_shifts_segment_bounds_not_token_coords() {
        // adjust_positions must shift segment.start/end but leave token byte
        // positions in their pre-edit coordinates so Phase-3 byte_shift can
        // apply exactly once when the cached tokens are consumed.
        let mut cache = TokenCache::new();
        let tokens = vec![ident_at('x', 100, 110), ident_at('y', 110, 120)];
        cache.cache_tokens(100, 120, tokens);

        // Simulate an insertion of 5 bytes before position 50 (before the segment).
        cache.adjust_positions(50, 0, 5); // old_len=0 new_len=5 → delta=+5

        // Segment bounds must be shifted by +5.
        assert_eq!(cache.segments[0].start, 105, "segment start should shift by +5");
        assert_eq!(cache.segments[0].end, 125, "segment end should shift by +5");

        // But individual token positions must remain at their original values so
        // Phase-3's byte_shift application later yields the right final position.
        assert_eq!(
            cache.segments[0].tokens[0].start(),
            100,
            "token start must NOT be shifted by adjust_positions"
        );
        assert_eq!(
            cache.segments[0].tokens[0].end(),
            110,
            "token end must NOT be shifted by adjust_positions"
        );
        assert_eq!(
            cache.segments[0].tokens[1].start(),
            110,
            "token start must NOT be shifted by adjust_positions"
        );
    }

    #[test]
    fn test_apply_edit_rejects_out_of_bounds_range() {
        let mut parser = CheckpointedIncrementalParser::new();
        must(parser.parse("my $x = 1;\n".to_string()));

        let edit = SimpleEdit { start: 0, end: 100, new_text: "2".to_string() };
        let result = parser.apply_edit(&edit);

        assert!(result.is_err(), "out-of-bounds edit should return an error");
        assert!(matches!(result, Err(ParseError::SyntaxError { location: 100, .. })));
    }

    #[test]
    fn test_apply_edit_rejects_non_char_boundary_start() {
        let mut parser = CheckpointedIncrementalParser::new();
        must(parser.parse("my $x = \"é\";\n".to_string()));

        let source = parser.source.clone();
        let char_start = must_some(source.find('é'));
        let invalid_start = char_start + 1;
        let edit =
            SimpleEdit { start: invalid_start, end: invalid_start + 1, new_text: "e".to_string() };
        let result = parser.apply_edit(&edit);

        assert!(result.is_err(), "non-char-boundary edit should return an error");
        assert!(matches!(
            result,
            Err(ParseError::SyntaxError {
                location,
                message,
            }) if location == invalid_start && message.contains("UTF-8 character boundary")
        ));
    }

    #[test]
    fn test_apply_edit_rejects_non_char_boundary_end() {
        // Tests that `end` splitting a multibyte codepoint is caught even when
        // `start` lands on a valid char boundary. Uses a 4-byte emoji so three
        // interior bytes are all invalid landing spots.
        let mut parser = CheckpointedIncrementalParser::new();
        // 🎉 is U+1F389, encoded as 4 UTF-8 bytes
        must(parser.parse("my $x = 1; # \u{1F389}\n".to_string()));

        let source = parser.source.clone();
        let emoji_pos = must_some(source.find('\u{1F389}'));
        // start = beginning of emoji (valid boundary), end = 1 byte inside (invalid)
        let valid_start = emoji_pos;
        let invalid_end = emoji_pos + 1;
        let edit = SimpleEdit { start: valid_start, end: invalid_end, new_text: "x".to_string() };
        let result = parser.apply_edit(&edit);

        assert!(result.is_err(), "edit whose end splits a 4-byte codepoint should return an error");
        assert!(matches!(
            result,
            Err(ParseError::SyntaxError { location, .. }) if location == invalid_end
        ));
    }

    #[test]
    fn test_apply_edit_accepts_full_source_replacement() {
        // Edge: start=0, end=len replaces the entire document — must succeed.
        let mut parser = CheckpointedIncrementalParser::new();
        let original = "my $x = 1;\n".to_string();
        must(parser.parse(original.clone()));

        let edit =
            SimpleEdit { start: 0, end: original.len(), new_text: "my $y = 2;\n".to_string() };
        let result = parser.apply_edit(&edit);
        assert!(result.is_ok(), "full-document replacement should succeed: {result:?}");
    }

    #[test]
    fn test_apply_edit_accepts_empty_insert_at_end() {
        // Edge: start=len, end=len (insertion at document end) must succeed.
        let mut parser = CheckpointedIncrementalParser::new();
        let original = "my $x = 1;\n".to_string();
        must(parser.parse(original.clone()));

        let edit = SimpleEdit {
            start: original.len(),
            end: original.len(),
            new_text: "my $y = 2;\n".to_string(),
        };
        let result = parser.apply_edit(&edit);
        assert!(result.is_ok(), "insert-at-end edit should succeed: {result:?}");
    }

    #[test]
    fn test_apply_edit_rejects_three_byte_bmp_boundary() {
        // Tests a 3-byte BMP character (€ = U+20AC) so the interior bytes
        // trigger the char-boundary check.
        let mut parser = CheckpointedIncrementalParser::new();
        // € is U+20AC, encoded as 3 UTF-8 bytes: 0xE2 0x82 0xAC
        must(parser.parse("my $cost = 1; # \u{20AC}\n".to_string()));

        let source = parser.source.clone();
        let euro_pos = must_some(source.find('\u{20AC}'));
        let invalid_start = euro_pos + 1; // inside the 3-byte sequence
        let edit =
            SimpleEdit { start: invalid_start, end: invalid_start + 1, new_text: "e".to_string() };
        let result = parser.apply_edit(&edit);

        assert!(result.is_err(), "edit splitting a 3-byte BMP codepoint should return an error");
        assert!(matches!(
            result,
            Err(ParseError::SyntaxError { location, .. }) if location == invalid_start
        ));
    }

    #[test]
    fn test_apply_edit_rejects_inverted_range() {
        // start > end should return an error without panicking.
        let mut parser = CheckpointedIncrementalParser::new();
        must(parser.parse("my $x = 1;\n".to_string()));

        let edit = SimpleEdit { start: 5, end: 2, new_text: "z".to_string() };
        let result = parser.apply_edit(&edit);

        assert!(result.is_err(), "inverted range should return an error");
        assert!(matches!(result, Err(ParseError::SyntaxError { location: 5, .. })));
    }

    #[test]
    fn test_apply_edit_accepts_insert_into_empty_source() {
        // Edge: apply_edit on a never-parsed parser (source = "").
        // start=0, end=0 is a valid insert-at-start-of-empty-document.
        // LSP clients can send an initial edit before a parse has occurred.
        let mut parser = CheckpointedIncrementalParser::new();

        let edit = SimpleEdit { start: 0, end: 0, new_text: "my $x = 1;\n".to_string() };
        let result = parser.apply_edit(&edit);
        assert!(result.is_ok(), "insert into empty source should succeed: {result:?}");
    }

    #[test]
    fn test_apply_edit_rejects_nonzero_range_on_empty_source() {
        // Edge: end > 0 on an empty source must be rejected as out-of-bounds.
        let mut parser = CheckpointedIncrementalParser::new();

        let edit = SimpleEdit { start: 0, end: 1, new_text: "x".to_string() };
        let result = parser.apply_edit(&edit);
        assert!(result.is_err(), "end=1 on empty source should be rejected");
        assert!(matches!(result, Err(ParseError::SyntaxError { location: 1, .. })));
    }
}
