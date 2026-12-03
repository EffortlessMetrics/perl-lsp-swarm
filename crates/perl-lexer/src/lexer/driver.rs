use crate::{LexerConfig, LexerMode, PerlLexer, Position};

impl<'a> PerlLexer<'a> {
    /// Create a new lexer with default configuration.
    pub fn new(input: &'a str) -> Self {
        Self::with_config(input, LexerConfig::default())
    }

    /// Create a new lexer with explicit configuration.
    pub fn with_config(input: &'a str, config: LexerConfig) -> Self {
        Self {
            angle_scan_bytes: 0,
            angle_scan_steps: 0,
            input,
            input_bytes: input.as_bytes(),
            position: 0,
            mode: LexerMode::ExpectTerm,
            config,
            delimiter_stack: Vec::new(),
            in_prototype: false,
            prototype_depth: 0,
            prototype_signature_seen: false,
            after_sub: false,
            after_arrow: false,
            hash_brace_depth: 0,
            after_var_subscript: false,
            paren_depth: 0,
            print_list_parens: Vec::new(),
            pending_print_list_paren: false,
            current_pos: Position::start(),
            after_newline: true,
            pending_heredocs: Vec::new(),
            line_start_offset: 0,
            emit_heredoc_body_tokens: false,
            current_quote_op: None,
            qw_recovery_enabled: true,
            eof_emitted: false,
            pod_cut_cache: None,
            stray_cut_opens: Vec::new(),
            scan_limit: None,
            logical_source: None,
            generation: perl_source_identity::SourceGeneration::Unknown,
            content_digest: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn without_qw_recovery(input: &'a str, config: LexerConfig) -> Self {
        let mut lexer = Self::with_config(input, config);
        lexer.qw_recovery_enabled = false;
        lexer
    }
}
