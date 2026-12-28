//! Native formatter public surface.
//!
//! The implementation remains in `native/implementation.rs`; typed terminal outcomes live
//! beside it so compatibility callers can retain [`FormatResult`] while new
//! callers consume an explicit outcome contract.
//!
//! [`native::terminal_sequence`] and [`native::edit_application`] are the
//! #8048 shift-left proof seam: pure, production-unwired policy and oracle
//! code whose integration owners are #10239/#10242.

/// Formatter configuration types and modes.
#[path = "native/config.rs"]
pub mod config;
#[path = "native/counters.rs"]
pub(crate) mod counters;
/// Formatted document representation.
#[path = "native/doc.rs"]
pub mod doc;
/// Formatting results, diagnostics, and text edits.
#[path = "native/result.rs"]
pub mod result;

pub use config::{
    BracePlacement, ElsePlacement, FinalNewline, FormatConfig, FormatterMode, KeywordSpacing,
    TrailingComma,
};
pub use doc::FormatDoc;
pub use result::{
    FormatDiagnostic, FormatDiagnosticSeverity, FormatResult, TextEdit, TextPosition, TextRange,
};
#[path = "native/edit_application.rs"]
mod edit_application;
#[cfg(feature = "engine")]
#[path = "native/implementation.rs"]
mod implementation;
#[path = "native/line_ending.rs"]
mod line_ending;
#[path = "native/outcome.rs"]
mod outcome;
#[path = "native/terminal_sequence.rs"]
mod terminal_sequence;

pub use counters::{
    COUNTER_CLOCK_TAG, COUNTER_SCHEMA_V1, MAX_REPLACEMENT_BYTES_PER_SOURCE_BYTE_V1,
    NativePipelineCounters, PipelineCollectorScope, SCALING_ABSOLUTE_SLACK_V1,
    SCALING_RATIO_BOUND_V1, exceeds_replacement_envelope_v1,
};
pub use edit_application::{EditApplicationError, EditSpec, PositionEncoding, apply_edits_exact};
#[cfg(feature = "engine")]
pub use implementation::*;
pub use line_ending::{inferred_line_ending, inferred_line_ending_at};
pub use outcome::*;
pub use terminal_sequence::{
    FinalNewlinePolicy, PolicyOutcome, TerminalChange, TerminalNewlineEvidence, TerminalRun,
    TerminalSequence, apply_terminal_sequence_policy, source_convention, trailing_run,
};
