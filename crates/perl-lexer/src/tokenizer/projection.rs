//! Native v1 byte projection. The input is an immutable UTF-8 string; this
//! layer knows neither the logical document/generation nor the parse invocation.

use std::ops::Range;

use sha2::{Digest, Sha256};
use thiserror::Error;

use super::util::{MarkerScanMode, scan_marker};

/// Policy and version included in the parser-input revision preimage.
pub const POLICY: &str = "perl-lsp:parser-input:identity-prefix:v1";

/// The first active marker on the native prefix route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MarkerKind {
    /// Perl's package data section.
    Data,
    /// Perl's end-of-program section.
    End,
}

/// Byte coordinates in the original source. The header excludes its line ending.
#[derive(Debug, Eq, PartialEq)]
pub struct MarkerRanges {
    kind: MarkerKind,
    start: usize,
    header_end: usize,
    payload_start: usize,
    source_end: usize,
}

impl MarkerRanges {
    /// Observed lexer marker kind.
    pub fn kind(&self) -> MarkerKind {
        self.kind
    }

    /// Exact keyword bytes.
    pub fn keyword(&self) -> Range<usize> {
        let len = match self.kind {
            MarkerKind::Data => "__DATA__".len(),
            MarkerKind::End => "__END__".len(),
        };
        self.start..self.start + len
    }

    /// Entire marker line up to its newline, including any trailing padding.
    pub fn header(&self) -> Range<usize> {
        self.start..self.header_end
    }

    /// Exact newline, empty at EOF.
    pub fn newline(&self) -> Range<usize> {
        self.header_end..self.payload_start
    }

    /// Trailing data, excluding the complete marker line.
    pub fn payload(&self) -> Range<usize> {
        self.payload_start..self.source_end
    }
}

/// SHA-256 of the executable bytes, marker line and versioned prefix policy.
/// This type has no document, generation or operation identity.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ParserInputRevision([u8; 32]);

impl ParserInputRevision {
    /// Raw digest in SHA-256 output order.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// A byte view with the native identity-prefix mapping. No source bytes are
/// serialized or included in a derived debug representation.
pub struct LexedParserInput<'a> {
    executable: &'a str,
    marker: Option<MarkerRanges>,
    revision: ParserInputRevision,
    tokens_examined: usize,
}

impl<'a> LexedParserInput<'a> {
    /// Exact bytes to supply to the native parser.
    pub fn executable(&self) -> &'a str {
        self.executable
    }

    /// On this policy every executable byte has the same original byte offset.
    pub fn executable_range(&self) -> Range<usize> {
        0..self.executable.len()
    }

    /// Active marker and trailing section geometry, when present.
    pub fn marker(&self) -> Option<&MarkerRanges> {
        self.marker.as_ref()
    }

    /// Number of tokens observed up to and including the first active marker
    /// or EOF. This counts lexer output, not bytes internally inspected.
    pub fn tokens_examined(&self) -> usize {
        self.tokens_examined
    }

    /// Stable across edits confined to the payload.
    pub fn revision(&self) -> ParserInputRevision {
        self.revision
    }
}

/// Refusal to identify parser input from the available lexer evidence.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum ProjectionError {
    /// Recovery could change the active marker.
    #[error("ambiguous lexical state before projection completed")]
    AmbiguousLexicalState,
    /// The standalone marker lexer lacks context for this construct.
    #[error("unsupported marker projection context")]
    UnsupportedContext,
    /// The lexer did not supply a consistent marker or an explicit terminal.
    #[error("incomplete or inconsistent marker instrumentation")]
    InstrumentFailure,
}

/// Derive the executable bytes and their revision from the same lexer
/// observation. A caller cannot supply a digest or label independently.
/// The accepted document owner must retain its own typed full subject.
pub fn derive_parser_input(source: &str) -> Result<LexedParserInput<'_>, ProjectionError> {
    let observation = scan_marker(source, MarkerScanMode::Strict)?;
    let mut marker = None;
    let mut executable = source;
    let mut marker_line = "";
    if let Some(token) = observation.marker {
        let kind = match &*token.text {
            "__DATA__" => MarkerKind::Data,
            "__END__" => MarkerKind::End,
            _ => return Err(ProjectionError::UnsupportedContext),
        };
        marker_line =
            source.get(token.start..token.end).ok_or(ProjectionError::InstrumentFailure)?;
        if !marker_line.starts_with(&*token.text) {
            return Err(ProjectionError::InstrumentFailure);
        }
        executable = &source[..token.start];
        let header = marker_line.strip_suffix('\n').unwrap_or(marker_line);
        let header = header.strip_suffix('\r').unwrap_or(header);
        marker = Some(MarkerRanges {
            kind,
            start: token.start,
            header_end: token.start + header.len(),
            payload_start: token.end,
            source_end: source.len(),
        });
    }
    let mut hash = Sha256::new();
    hash.update(POLICY.as_bytes());
    hash.update([0]);
    hash.update((executable.len() as u64).to_be_bytes());
    hash.update(executable.as_bytes());
    hash.update(marker_line.as_bytes());
    Ok(LexedParserInput {
        executable,
        tokens_examined: observation.tokens_examined,
        marker,
        revision: ParserInputRevision(hash.finalize().into()),
    })
}
