//! Error types and recovery helpers for the parser engine.
//!
//! Defines error classifications and recovery workflows used during the Parse and
//! Analyze stages of the LSP pipeline. These types are surfaced in diagnostics,
//! syntax checking, and recovery-oriented parsing APIs.
//!
//! # Examples
//!
//! ```rust
//! use perl_parser_core::error::ParseError;
//!
//! let err = ParseError::UnexpectedEof;
//! println!("Parse error: {}", err);
//! ```

/// Implementation of ErrorRecovery trait for ParserContext.
pub mod context_impls;

/// Error classification and diagnostic generation.
pub mod classifier {
    /// Parse-error classification types and the classifier that produces them.
    pub use crate::syntax::error::classifier::*;
}
/// Error recovery strategies and traits for the Perl parser.
pub mod recovery {
    /// Recovery traits and helpers used to continue parsing after an error.
    pub use crate::syntax::error::recovery::*;
}

/// Actionable hints for parse errors, shared by `--check` and LSP diagnostics.
pub use crate::syntax::error::hints::{build_parse_error_hint, build_parse_error_hint_with_source};
/// Error types and result aliases used by the parser engine.
pub use crate::syntax::error::{
    BudgetTracker, ErrorCategory, ErrorClass, ErrorContext, InvalidSignatureOrderingKind,
    InvalidSignatureParameterKind, ParseBudget, ParseBudgetExhaustionDimension,
    ParseCancellationIdentity, ParseCatastrophicCause, ParseCompletion, ParseCompletionClass,
    ParseCompletionRange, ParseCompletionStage, ParseCompletionValidationError, ParseCoreDimension,
    ParseDiagnosticAnchor, ParseDiagnosticSeverity, ParseError, ParseOutput, ParseResult,
    ParseStopCause, RecoveryKind, RecoverySalvageClass, RecoverySalvageProfile, RecoverySite,
    ResolvedParseDiagnosticAnchor, get_error_contexts,
};
