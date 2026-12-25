use super::super::{
    CompletionContext, CompletionItem, CompletionProvider, builtins, file_path, functions,
    is_completion_identifier_char, keywords, methods, packages, snippets, test_more, variables,
    workspace, xs_api,
};
use super::CompletionFlow;
use perl_lexer::{PerlLexer, TokenType};
use perl_pragma::PragmaTracker;
use perl_semantic_analyzer::symbol::SymbolKind;

pub(super) fn complete_dispatch(
    provider: &CompletionProvider,
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    source: &str,
    position: usize,
    filepath: Option<&str>,
    is_cancelled: &dyn Fn() -> bool,
) -> CompletionFlow {
    if complete_use_or_structural_context(
        provider,
        completions,
        context,
        source,
        position,
        filepath,
        is_cancelled,
    ) {
        return CompletionFlow::SortAndReturn;
    }

    // If the prefix starts with a sigil inside a string, this is variable
    // interpolation (e.g. "Hello $na|me"). Run sigil completion first so
    // variable candidates are offered, then fall through to file-path context
    // only if the prefix doesn't look like a variable. (COMPOSE-1d)
    let prefix_starts_with_sigil =
        context.prefix.chars().next().is_some_and(|c| c == '$' || c == '@' || c == '%');

    if context.in_string && !prefix_starts_with_sigil {
        complete_file_path_context(completions, context, source, is_cancelled);
        return CompletionFlow::SortAndReturn;
    }

    if let Some(flow) = complete_sigil_context(provider, completions, context, source, is_cancelled)
    {
        // If we were in a string and sigil completion matched, we're done.
        // Otherwise fall through to file-path for string context.
        if context.in_string {
            return flow;
        }
        return flow;
    }

    if complete_symbol_namespace_context(provider, completions, context, source) {
        return CompletionFlow::SortAndReturn;
    }

    complete_general_context(provider, completions, context, source, filepath, is_cancelled)
}

fn complete_use_or_structural_context(
    provider: &CompletionProvider,
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    source: &str,
    position: usize,
    filepath: Option<&str>,
    is_cancelled: &dyn Fn() -> bool,
) -> bool {
    if let Some((module_name, qw_prefix)) =
        CompletionProvider::detect_use_qw_import_context(source, position)
    {
        workspace::add_use_qw_import_completions(
            completions,
            context,
            &provider.workspace_index,
            &module_name,
            &qw_prefix,
        );
        return true;
    }

    if context.in_use_statement && !context.prefix.starts_with('$') {
        workspace::add_use_module_completions_with_cache(
            completions,
            context,
            &provider.workspace_index,
            &provider.include_paths,
            &provider.system_inc_paths,
            provider.include_system_inc,
            provider.scan_cache.as_deref(),
            is_cancelled,
        );
        return true;
    }

    if provider.is_has_type_value_context(source, position) {
        provider.add_has_type_completions(completions, context);
        return true;
    }

    if provider.is_has_options_key_context(source, position) {
        provider.add_has_option_completions(completions, context);
        return true;
    }

    if !context.in_string
        && !context.in_regex
        && let Some((varname, key_prefix)) =
            CompletionProvider::detect_hash_key_context(source, position)
    {
        CompletionProvider::add_hash_key_completions(
            completions,
            context,
            source,
            &varname,
            &key_prefix,
        );
        return true;
    }

    if let Some(package_name) = provider.object_pad_constructor_package(source, position) {
        provider.add_object_pad_constructor_completions(completions, context, &package_name);
        return true;
    }

    if !context.in_string && is_method_arrow_context(context) {
        methods::add_method_completions(
            completions,
            context,
            source,
            &provider.symbol_table,
            provider.type_engine.as_ref(),
        );
        workspace::add_workspace_method_completions(
            completions,
            context,
            source,
            &provider.symbol_table,
            provider.type_engine.as_ref(),
            &provider.workspace_index,
            &provider.used_modules,
            // The request's document identity (canonical `file://` URL) feeds
            // the same-document freshness seam; absent identity keeps the
            // index-only behavior (#17084).
            filepath.unwrap_or(""),
        );
        return true;
    }

    complete_indirect_method_context(provider, completions, context, source, filepath)
}

fn is_method_arrow_context(context: &CompletionContext) -> bool {
    let Some(arrow) = context.prefix.rfind("->") else {
        return false;
    };
    if arrow == 0 || context.prefix.len() <= arrow + 2 {
        return context.prefix.ends_with("->") && arrow > 0;
    }

    context.prefix[arrow + 2..].chars().all(is_completion_identifier_char)
}

/// Statement-level keywords and I/O builtins that look like a bareword method
/// at a statement start but are never a user-defined indirect-method call we
/// want to complete (`my $x`, `return $foo`, `print $fh`, `die $e`, ...).
///
/// The dual gate (classify_receiver + workspace probe) already filters most
/// false positives, but these builtins are excluded eagerly to prevent
/// spurious method completions in the very common `die $exception_obj` and
/// `warn $obj` patterns where the receiver resolves to a real class.
const INDIRECT_METHOD_EXCLUDED: &[&str] = &[
    "my", "our", "local", "state", "sub", "return", "if", "unless", "while", "until", "for",
    "foreach", "do", "use", "no", "require", "else", "elsif", "print", "printf", "say", "and",
    "or", "not", "eq", "ne", "lt", "gt", "le", "ge", "cmp", "x", "package", "qw",
    // Exception/error builtins — very commonly called with exception objects
    // (`die $e`, `warn $msg`), triggering false method completions otherwise.
    "die", "warn", "eval",
    // Object-inspection builtins — `ref $obj`, `defined $obj`, `bless $ref`
    // take an object as argument but are not method calls.
    "ref", "defined", "bless",
    // List/array builtins that may take a variable-length list starting with
    // what looks like a receiver.
    "push", "pop", "shift", "unshift", "splice", "grep", "map", "sort",
    // File/IO builtins not already covered by `print`/`printf`/`say`.
    "open", "close", "read", "write", "seek", "tell", "eof", "binmode", "chomp", "chop", "chdir",
    "stat", "unlink", "rename", "chmod", "undef",
    // Carp exporters — `croak $obj` / `confess $msg` are diagnostic calls, not
    // method calls. These are imported subs, so the lexer's builtin set below
    // does not cover them; list them explicitly.
    "croak", "carp", "confess", "cluck",
];

/// True when `word` is a plausible indirect-method name: a lowercase-initial
/// bareword (`new`, `process`, ...) that is not a statement keyword, Carp
/// exporter, or Perl builtin function. Uppercase-initial words (`Foo`,
/// `STDOUT`) and sigil/`::` tokens are rejected so we only fire on the method
/// slot of `method RECEIVER ...`.
fn is_indirect_method_word(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first == '_') {
        return false;
    }
    if !word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    if INDIRECT_METHOD_EXCLUDED.contains(&word) {
        return false;
    }
    // Perl builtin functions (`length $s`, `keys %h`, `scalar @a`, `delete
    // $h{k}`, ...) take their argument as a list, not an indirect-object
    // receiver. Defer to the lexer's authoritative builtin set so we don't
    // hand-maintain every name; `new` and user subs are not builtins and pass.
    !perl_lexer::builtins::builtin_signatures_phf::is_builtin(word)
}

/// Advance over `[A-Za-z0-9_]` from `from`, returning the byte offset of the
/// first non-word byte (the end of the method token under the cursor).
fn indirect_word_end(source: &str, from: usize) -> usize {
    let bytes = source.as_bytes();
    let mut i = from.min(bytes.len());
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i
}

/// Parse the receiver token that follows the method name in indirect-object
/// syntax: a `$scalar` variable (`method $obj`) or an uppercase-initial bareword
/// class (`new Class`, `new Class::Name`). Requires at least one separating
/// space. Returns `None` for array/hash receivers (`method @args`) and anything
/// else, so those degrade gracefully to ordinary completion.
fn parse_indirect_receiver(source: &str, from: usize) -> Option<String> {
    let bytes = source.as_bytes();
    let mut i = from;
    let ws_start = i;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    if i == ws_start || i >= bytes.len() {
        return None;
    }

    if bytes[i] == b'$' {
        let start = i;
        i += 1;
        let id_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if i == id_start {
            return None;
        }
        return Some(source[start..i].to_string());
    }

    if bytes[i].is_ascii_uppercase() {
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b':')
        {
            i += 1;
        }
        return Some(source[start..i].to_string());
    }

    None
}

/// Heuristic: detect if the cursor is in a value/expression position.
/// Statement-only keywords (`package`, `use`, compound openers) are invalid
/// there; expression-capable keywords (anonymous `sub`, `do`, `eval`) remain
/// admissible. Returns true if the text immediately before the prefix suggests
/// an expression context. (UX_GAP_02 / #14844)
///
/// A trailing `:` is treated as a statement-label colon (`LABEL:`) when the
/// identifier preceding it sits at statement-start, and as an expression
/// position otherwise (ternary `? :`, package separator `::`). The same
/// trailing character therefore splits into two syntactic roles (#15806).
fn is_in_expression_position(source: &str, prefix_start: usize) -> bool {
    if prefix_start == 0 {
        return false; // start of file — statement position
    }
    // Walk backward past whitespace to find the last non-whitespace char
    let before = &source[..prefix_start];
    let trimmed = before.trim_end();
    let Some(last_char) = trimmed.chars().next_back() else {
        return false; // blank line — statement position
    };
    // Expression indicators: assignment, list, operator contexts.
    // Multi-character value operators (`=>`, `==`, `=~`, `//`, …) already end
    // in one of these characters; they must stay expression positions even
    // when the prefix is flush against the operator (#14844).
    // `;` ends a statement unless it separates C-style `for (;;)` clauses,
    // which are still term positions.
    if last_char == ';' {
        return c_style_for_header_owns_semicolon(trimmed);
    }
    if last_char == ':' {
        // Distinguish statement-label `LABEL:` from ternary `? :` and the
        // package separator `Foo::`. Only the label form sits at
        // statement-start; the others are expression positions.
        return !is_statement_label_colon(trimmed);
    }
    matches!(
        last_char,
        '=' | ','
            | '('
            | '['
            | '{'
            | '+'
            | '-'
            | '*'
            | '/'
            | '%'
            | '.'
            | '&'
            | '|'
            | '!'
            | '<'
            | '>'
            | '?'
            | ':'
            | '~'
            | '\\'
    )
}

/// True when a prefix ending in `:` is a statement label (`LABEL:`) rather
/// than a ternary else (`? :`) or the package separator (`Foo::`).
///
/// Statement labels are an identifier followed by exactly one colon, sitting
/// at statement-start. The trailing `::` form is always the package separator
/// and stays in expression position. For a single-colon suffix we walk back
/// over the trailing identifier, then over any separating whitespace, and
/// check whether the character before it is a statement boundary (`;`, `{`,
/// `}`, or another label's `:`). Anything else — operator, operand, comment
/// ending, etc. — means the `:` is part of a larger expression, not a label.
///
/// This is intentionally a prefix heuristic. Labels that appear inside an
/// argument list (`foo(\n  LABEL: ...)`) are still surfaced here; if that
/// ever matters the caller can layer a real parser classification on top.
fn is_statement_label_colon(trimmed: &str) -> bool {
    // Trailing `::` is always the package separator, never a label.
    if trimmed.ends_with("::") {
        return false;
    }
    let bytes = trimmed.as_bytes();
    // Walk back over the trailing identifier (the label name).
    let mut ident_end = bytes.len().saturating_sub(1); // skip the trailing `:`
    while ident_end > 0
        && (bytes[ident_end - 1].is_ascii_alphanumeric() || bytes[ident_end - 1] == b'_')
    {
        ident_end -= 1;
    }
    let before_ident = &trimmed[..ident_end];
    let before_trimmed = before_ident.trim_end();
    let Some(prev) = before_trimmed.chars().next_back() else {
        // Nothing before the label — start of line/statement.
        return true;
    };
    matches!(prev, ';' | '{' | '}' | ':')
}

/// True when `trimmed` ends at a `;` that separates C-style `for`/`foreach`
/// header clauses rather than a completed statement.
///
/// Walks lexer tokens of the whole prefix so `for`/`foreach` inside strings or
/// comments cannot open a header, parentheses inside literals are not
/// delimiters, and `{` / `}` nesting keeps `do { foo; ` as a statement. Still a
/// prefix heuristic: unusual `q()`/`qq()` delimiters and heredocs are not claimed.
fn c_style_for_header_owns_semicolon(trimmed: &str) -> bool {
    let Some(before_semi) = trimmed.strip_suffix(';') else {
        return false;
    };

    let mut lexer = PerlLexer::new(before_semi);
    let mut paren_depth: u32 = 0;
    let mut brace_depth: u32 = 0;
    let mut after_for_keyword = false;
    // (paren depth of the header `(`, brace depth when that `(` opened)
    let mut headers: Vec<(u32, u32)> = Vec::new();

    while let Some(token) = lexer.next_token() {
        if token.token_type.is_trivia() {
            continue;
        }
        match &token.token_type {
            TokenType::EOF => break,
            TokenType::Keyword(name) if is_for_or_foreach(name) => {
                after_for_keyword = true;
            }
            TokenType::LeftParen => {
                paren_depth = paren_depth.saturating_add(1);
                if after_for_keyword {
                    headers.push((paren_depth, brace_depth));
                }
                after_for_keyword = false;
            }
            TokenType::RightParen => {
                after_for_keyword = false;
                paren_depth = paren_depth.saturating_sub(1);
                while headers.last().is_some_and(|&(paren_open, _)| paren_open > paren_depth) {
                    headers.pop();
                }
            }
            TokenType::LeftBrace => {
                after_for_keyword = false;
                brace_depth = brace_depth.saturating_add(1);
            }
            TokenType::RightBrace => {
                after_for_keyword = false;
                brace_depth = brace_depth.saturating_sub(1);
            }
            _ => {
                after_for_keyword = false;
            }
        }
    }

    headers.last().is_some_and(|&(_, brace_open)| brace_depth == brace_open)
}

fn is_for_or_foreach(name: &str) -> bool {
    name == "for" || name == "foreach"
}

/// Route Perl indirect-object method calls (`method $obj @args`, `new Class`)
/// through the same method-completion providers as the arrow form (#1758).
///
/// The receiver follows the method in indirect syntax, so we detect the
/// `method RECEIVER` shape from source text and synthesize an equivalent
/// arrow-form context (`RECEIVER->`) that the existing receiver-classification
/// and workspace-method logic already understands. We only commit to method
/// completion when the receiver resolves to a concrete package that actually
/// contributes workspace methods — otherwise ordinary statements (`my $x`,
/// `print $fh`) fall through unchanged.
fn complete_indirect_method_context(
    provider: &CompletionProvider,
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    source: &str,
    filepath: Option<&str>,
) -> bool {
    if context.in_string || context.in_regex || context.in_comment {
        return false;
    }
    if !is_indirect_method_word(&context.prefix) {
        return false;
    }
    // Reject method/glob/qualified segments (`$x->word`, `&word`, `Foo::word`):
    // those are not statement-level indirect calls.
    if context.prefix_start > 0 {
        let prev = source.as_bytes()[context.prefix_start - 1];
        if matches!(prev, b'>' | b'&' | b'$' | b'@' | b'%' | b':') {
            return false;
        }
    }

    let word_end = indirect_word_end(source, context.position);
    let Some(receiver) = parse_indirect_receiver(source, word_end) else {
        return false;
    };

    // Synthesize the equivalent arrow boundary `receiver->`. `prefix_start` and
    // `position` are preserved so completion text edits still replace the
    // indirect method token under the cursor.
    let mut synth = context.clone();
    synth.prefix = format!("{receiver}->");

    // Gate: require a concrete receiver package. `Dynamic`/`Unknown` receivers
    // (e.g. `print $fh`, `return $foo`) carry no package and fall through.
    let evidence = workspace::classify_receiver_with_symbol_table(
        &synth,
        source,
        provider.type_engine.as_ref(),
        Some(&provider.symbol_table),
    );
    if evidence.package().is_none() {
        return false;
    }

    // Second gate: the resolved package must contribute at least one class-specific
    // method — i.e. something beyond the UNIVERSAL defaults every Perl object
    // inherits (`new`, `isa`, `can`, `DOES`, `VERSION`, `DESTROY`, `AUTOLOAD`).
    //
    // The probe consults *both* providers so an in-file package that hasn't been
    // indexed into the workspace yet is still recognised.  Filtering the UNIVERSAL
    // defaults before the emptiness check ensures a genuinely-unknown class
    // (`new SomeUnknownThing`) still falls through even though
    // `add_method_completions` adds those defaults for every receiver.
    const OBJECT_DEFAULTS: &[&str] =
        &["new", "isa", "can", "DOES", "VERSION", "DESTROY", "AUTOLOAD"];
    let mut probe = Vec::new();
    workspace::add_workspace_method_completions(
        &mut probe,
        &synth,
        source,
        &provider.symbol_table,
        provider.type_engine.as_ref(),
        &provider.workspace_index,
        &provider.used_modules,
        filepath.unwrap_or(""),
    );
    methods::add_method_completions(
        &mut probe,
        &synth,
        source,
        &provider.symbol_table,
        provider.type_engine.as_ref(),
    );
    if !probe.iter().any(|c| !OBJECT_DEFAULTS.contains(&c.label.as_ref())) {
        return false;
    }

    let inserted_start = completions.len();
    methods::add_method_completions(
        completions,
        &synth,
        source,
        &provider.symbol_table,
        provider.type_engine.as_ref(),
    );
    workspace::add_workspace_method_completions(
        completions,
        &synth,
        source,
        &provider.symbol_table,
        provider.type_engine.as_ref(),
        &provider.workspace_index,
        &provider.used_modules,
        filepath.unwrap_or(""),
    );

    // The arrow-form providers emit parenthesized insert text (`run()`), which is
    // correct for `$obj->run()` but invalid in indirect syntax: accepting it in
    // `new Child` would produce `run() Child`. The edit range only replaces the
    // method token, so normalize the inserted items to the bare method name
    // (`run`) — yielding the valid indirect call `run Child` / `run $obj`.
    for item in completions.iter_mut().skip(inserted_start) {
        item.insert_text = Some(item.label.clone());
    }
    // A variable after the word is far more often the first argument of a
    // function (`like $res->content, ...`), so its methods must not replace
    // the ordinary names. A class name after the word leaves little else.
    !receiver.starts_with('$')
}

fn complete_sigil_context(
    provider: &CompletionProvider,
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    source: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<CompletionFlow> {
    let (sigil, kind) = sigil_kind(context)?;

    if context.prefix.contains("::") {
        packages::add_package_completions(
            completions,
            context,
            &provider.symbol_table,
            &provider.workspace_index,
        );
        if !completions.is_empty() {
            return Some(CompletionFlow::Return(std::mem::take(completions)));
        }
    }

    variables::add_variable_completions(completions, context, kind, &provider.symbol_table, source);
    if is_cancelled() {
        return Some(CompletionFlow::Cancelled);
    }
    variables::add_special_variables(completions, context, sigil);
    Some(CompletionFlow::SortAndReturn)
}

fn sigil_kind(context: &CompletionContext) -> Option<(&'static str, SymbolKind)> {
    if context.prefix.starts_with('$') {
        Some(("$", SymbolKind::scalar()))
    } else if context.prefix.starts_with('@') {
        Some(("@", SymbolKind::array()))
    } else if context.prefix.starts_with('%') {
        Some(("%", SymbolKind::hash()))
    } else {
        None
    }
}

fn complete_symbol_namespace_context(
    provider: &CompletionProvider,
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    source: &str,
) -> bool {
    if context.prefix.starts_with('&') {
        functions::add_function_completions(
            completions,
            &functions::context_with_function_suffix(context, source),
            &provider.symbol_table,
        );
        return true;
    }

    if context.prefix.contains("::") {
        packages::add_package_completions(
            completions,
            context,
            &provider.symbol_table,
            &provider.workspace_index,
        );
        return true;
    }

    false
}

fn complete_file_path_context(
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    source: &str,
    is_cancelled: &dyn Fn() -> bool,
) {
    let line_prefix = &source[..context.position];
    let Some(start) = line_prefix.rfind(['"', '\'']) else {
        return;
    };

    let Some(quote_char) = source.get(start..).and_then(|text| text.chars().next()) else {
        return;
    };
    let string_end =
        source[start + 1..].find(quote_char).map(|index| start + 1 + index).unwrap_or(source.len());
    let full_string_content = &source[start + 1..string_end];
    if full_string_content.contains('\0') {
        return;
    }

    let path_prefix = &line_prefix[start + 1..];
    if looks_like_path_prefix(path_prefix) {
        let file_context =
            file_path::FileCompletionContext::new(path_prefix, start + 1, context.position);
        completions.extend(file_path::complete_file_paths(&file_context, is_cancelled));
    }
}

fn looks_like_path_prefix(path_prefix: &str) -> bool {
    path_prefix.contains('/')
        || path_prefix.contains('\\')
        || path_prefix.chars().all(|c| c.is_alphanumeric() || c == '.' || c == '_' || c == '-')
}

fn complete_general_context(
    provider: &CompletionProvider,
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    source: &str,
    filepath: Option<&str>,
    is_cancelled: &dyn Fn() -> bool,
) -> CompletionFlow {
    let (import_map, used_modules) = provider.import_state_at(context.position);
    // Value positions still admit expression-capable keywords (anonymous `sub`,
    // `do`, `eval`) while suppressing statement-only ones (`package`, `use`,
    // phasers, compound-statement openers). Statement positions get both sets.
    // (#14844 — one boolean cannot express that split.)
    let in_expression_position = is_in_expression_position(source, context.prefix_start);
    let keyword_set = keywords::keywords_for_position(in_expression_position);
    if context.prefix.is_empty() || provider.could_be_keyword(&context.prefix, keyword_set) {
        keywords::add_keyword_completions(
            completions,
            context,
            keyword_set,
            in_expression_position,
        );
        if is_cancelled() {
            return CompletionFlow::Cancelled;
        }
    }

    let builtin_set = builtins::builtin_set();
    let pragma_state = PragmaTracker::state_for_offset(&provider.pragma_map, context.position);
    let mut filtered_builtins = builtin_set.clone();
    builtins::filter_pragma_gated(&mut filtered_builtins, &pragma_state);
    xs_api::add_xs_api_completions(completions, context, source, filepath);
    if context.prefix.is_empty() || provider.could_be_function(&context.prefix, builtin_set) {
        builtins::add_builtin_completions(completions, context, &filtered_builtins);
        if is_cancelled() {
            return CompletionFlow::Cancelled;
        }
        functions::add_function_completions(
            completions,
            &functions::context_with_function_suffix(context, source),
            &provider.symbol_table,
        );
        if is_cancelled() {
            return CompletionFlow::Cancelled;
        }
    }

    snippets::add_snippet_completions(completions, context);
    if is_cancelled() {
        return CompletionFlow::Cancelled;
    }

    // Document lexicals at a non-sigil (typically empty) prefix. The sigil
    // path (`complete_sigil_context`) owns `$`/`@`/`%`-prefixed requests, so
    // without this admission the file's own variables only reach the page
    // through the interpolation-context inventory (`add_all_variables`,
    // sort tier `5x_`), which ranks below builtins and keywords and falls
    // past the runtime page cap — the #11858 contract says document
    // variables must appear at an empty prefix. Same lexical-visibility
    // admission (#8941) as the sigil path; the identity merge keeps the
    // better-ranked candidate when both inventories produce one label.
    for kind in [SymbolKind::scalar(), SymbolKind::array(), SymbolKind::hash()] {
        variables::add_variable_completions(
            completions,
            context,
            kind,
            &provider.symbol_table,
            source,
        );
        if is_cancelled() {
            return CompletionFlow::Cancelled;
        }
    }

    variables::add_all_variables(completions, context, &provider.symbol_table);
    if is_cancelled() {
        return CompletionFlow::Cancelled;
    }

    workspace::add_visible_symbol_completions(
        completions,
        context,
        &provider.workspace_index,
        filepath,
        &import_map,
        &used_modules,
    );
    if is_cancelled() {
        return CompletionFlow::Cancelled;
    }

    workspace::add_workspace_symbol_completions(
        completions,
        context,
        &provider.workspace_index,
        &import_map,
        &used_modules,
    );
    if is_cancelled() {
        return CompletionFlow::Cancelled;
    }

    if provider.is_test_context(source, filepath) {
        test_more::add_test_more_completions(completions, context);
    }

    CompletionFlow::SortAndReturn
}

#[cfg(test)]
mod indirect_helper_tests {
    use super::{
        indirect_word_end, is_in_expression_position, is_indirect_method_word,
        is_statement_label_colon, parse_indirect_receiver,
    };

    #[test]
    fn is_indirect_method_word_accepts_lowercase_barewords() {
        assert!(is_indirect_method_word("new"));
        assert!(is_indirect_method_word("process"));
        assert!(is_indirect_method_word("_private"));
        assert!(is_indirect_method_word("spawn2"));
    }

    #[test]
    fn is_indirect_method_word_call_presence_observer() {
        assert!(is_indirect_method_word("new"), "input that reaches call word.chars()");
        assert!(
            !is_indirect_method_word(""),
            "input that reaches call chars.next() and takes the empty-word branch"
        );
        assert!(
            !is_indirect_method_word("Foo"),
            "input that reaches call first.is_ascii_lowercase() and rejects uppercase receivers"
        );
        assert!(
            is_indirect_method_word("_private"),
            "input that reaches call first.is_ascii_lowercase() and accepts underscore methods"
        );
        assert!(
            !is_indirect_method_word("new::Child"),
            "input that reaches call word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')"
        );
        assert!(
            !is_indirect_method_word("print"),
            "input that reaches call INDIRECT_METHOD_EXCLUDED.contains(&word)"
        );
        assert!(
            !is_indirect_method_word("length"),
            "input that reaches call perl_lexer::builtins::builtin_signatures_phf::is_builtin(word)"
        );
    }

    #[test]
    fn is_indirect_method_word_rejects_non_method_words() {
        // Uppercase-initial (classes / filehandles) are receivers, not methods.
        assert!(!is_indirect_method_word("Foo"));
        assert!(!is_indirect_method_word("STDOUT"));
        // Empty / sigil / non-word.
        assert!(!is_indirect_method_word(""));
        assert!(!is_indirect_method_word("$obj"));
        // Statement keywords and Carp exporters.
        assert!(!is_indirect_method_word("my"));
        assert!(!is_indirect_method_word("return"));
        assert!(!is_indirect_method_word("croak"));
        // Perl builtin functions (via the lexer set).
        assert!(!is_indirect_method_word("length"));
        assert!(!is_indirect_method_word("keys"));
        assert!(!is_indirect_method_word("delete"));
        assert!(!is_indirect_method_word("print"));
    }

    #[test]
    fn indirect_word_end_stops_at_first_non_word_byte() {
        assert_eq!(indirect_word_end("new Child", 0), 3);
        assert_eq!(indirect_word_end("new Child", 3), 3); // already at the space
        assert_eq!(indirect_word_end("process $obj", 0), 7);
        assert_eq!(indirect_word_end("run", 0), 3); // word runs to end of input
        assert_eq!(indirect_word_end("", 0), 0);
        assert_eq!(indirect_word_end("ab", 9), 2); // clamps out-of-range start
    }

    #[test]
    fn indirect_word_end_call_presence_observer() {
        assert_eq!(
            indirect_word_end("process $obj", 0),
            7,
            "input that reaches call source.as_bytes()"
        );
        assert_eq!(
            indirect_word_end("process $obj", 9),
            12,
            "input that reaches call from.min(bytes.len())"
        );
        assert_eq!(
            indirect_word_end("process $obj", 7),
            7,
            "input that rejects non-word boundary after bytes[i].is_ascii_alphanumeric()"
        );
        assert_eq!(
            indirect_word_end("run_more Child", 0),
            8,
            "input that reaches call bytes[i].is_ascii_alphanumeric()"
        );
    }

    #[test]
    fn parse_indirect_receiver_reads_uppercase_class() {
        // Grips dispatch.rs:231 — the uppercase-class branch.
        assert_eq!(parse_indirect_receiver("new Child", 3), Some("Child".to_string()));
        // Grips dispatch.rs:234 — the `::` scan for qualified class names.
        assert_eq!(parse_indirect_receiver("new Foo::Bar", 3), Some("Foo::Bar".to_string()));
        // Trailing punctuation ends the class token.
        assert_eq!(parse_indirect_receiver("new Child, 1", 3), Some("Child".to_string()));
    }

    #[test]
    fn parse_indirect_receiver_reads_scalar_variable() {
        assert_eq!(parse_indirect_receiver("process $obj", 7), Some("$obj".to_string()));
        assert_eq!(parse_indirect_receiver("m $self_ref", 1), Some("$self_ref".to_string()));
    }

    #[test]
    fn parse_indirect_receiver_call_presence_observer() {
        assert_eq!(
            parse_indirect_receiver("process $obj", 7),
            Some("$obj".to_string()),
            "input that reaches call source.as_bytes()"
        );
        assert_eq!(
            parse_indirect_receiver("process $obj_2", 7),
            Some("$obj_2".to_string()),
            "input that reaches call bytes[i].is_ascii_alphanumeric()"
        );
        assert_eq!(
            parse_indirect_receiver("process $", 7),
            None,
            "input that hits scalar boundary i == id_start"
        );
        assert_eq!(
            parse_indirect_receiver("new Child::Package", 3),
            Some("Child::Package".to_string()),
            "input that reaches class scan boundary bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b':'"
        );
        assert_eq!(
            parse_indirect_receiver("new child", 3),
            None,
            "input that rejects lowercase receiver at bytes[i].is_ascii_uppercase()"
        );
    }

    #[test]
    fn parse_indirect_receiver_rejects_non_receivers() {
        // Lowercase bareword is NOT a receiver — deleting the uppercase guard at
        // dispatch.rs:231 would wrongly accept it, so this pins that branch.
        assert_eq!(parse_indirect_receiver("foo bar", 3), None);
        // Array/hash sigils are not single-object receivers.
        assert_eq!(parse_indirect_receiver("method @args", 6), None);
        assert_eq!(parse_indirect_receiver("method %opts", 6), None);
        // Bare `$` with no identifier.
        assert_eq!(parse_indirect_receiver("method $", 6), None);
        // No separating whitespace.
        assert_eq!(parse_indirect_receiver("methodChild", 6), None);
        // Nothing after the method word.
        assert_eq!(parse_indirect_receiver("method ", 6), None);
        assert_eq!(parse_indirect_receiver("method", 6), None);
    }

    #[test]
    fn expression_position_uses_last_non_whitespace_character() {
        assert!(is_in_expression_position("value = ", 8));
        assert!(!is_in_expression_position("value ", 6));
        assert!(!is_in_expression_position("   ", 3));
    }

    #[test]
    fn flush_value_operators_are_expression_positions() {
        assert!(is_in_expression_position("k =>", 4));
        assert!(is_in_expression_position("k => ", 5));
        assert!(is_in_expression_position("x ==", 4));
        assert!(is_in_expression_position("x !=", 4));
        assert!(is_in_expression_position("x <=", 4));
        assert!(is_in_expression_position("x >=", 4));
        assert!(is_in_expression_position("x =~", 4));
        assert!(is_in_expression_position("x //", 4));
    }

    #[test]
    fn semicolon_is_a_statement_position() {
        assert!(!is_in_expression_position("foo;", 4));
        assert!(!is_in_expression_position("foo; ", 5));
        assert!(!is_in_expression_position("foo();\n", 7));
    }

    #[test]
    fn c_style_for_semicolons_are_expression_positions() {
        let cond = "for (my $i = 0; ";
        let incr = "for (my $i = 0; $i < 10; ";
        let flush = "for (my $i = 0;";
        assert!(is_in_expression_position(cond, cond.len()));
        assert!(is_in_expression_position(incr, incr.len()));
        assert!(is_in_expression_position(flush, flush.len()));
        assert!(is_in_expression_position("foreach (my $i = 0; ", 20));
        let after_body_stmt = "for (my $i = 0; $i < 10; $i++) { foo;";
        assert!(!is_in_expression_position(after_body_stmt, after_body_stmt.len()));
        let paren_in_string = r#"for (my $x = "("; "#;
        assert!(is_in_expression_position(paren_in_string, paren_in_string.len()));
        let nested_do_block = "for (do { foo; ";
        assert!(!is_in_expression_position(nested_do_block, nested_do_block.len()));
        let quoted_for = r#"my $x = "for ("; "#;
        assert!(!is_in_expression_position(quoted_for, quoted_for.len()));
        let comment_for = "# for (\nmy $x = 1;";
        assert!(!is_in_expression_position(comment_for, comment_for.len()));
    }

    #[test]
    fn statement_label_colon_recognizes_label_forms() {
        // Pure label at start of input.
        assert!(is_statement_label_colon("LABEL:"));
        // Label after a semicolon (statement terminator).
        assert!(is_statement_label_colon("foo; LABEL:"));
        // Label after a closing brace.
        assert!(is_statement_label_colon("sub bar { 1 } LABEL:"));
        // Label after another label.
        assert!(is_statement_label_colon("FOO: BAR:"));
        // Label with underscores and digits.
        assert!(is_statement_label_colon("loop_42:"));
    }

    #[test]
    fn statement_label_colon_rejects_ternary_else() {
        // `cond ? a :` is the ternary else branch — expression position.
        assert!(!is_statement_label_colon("cond ? a :"));
        // `cond ?: ` (flush ternary) — still expression position.
        assert!(!is_statement_label_colon("cond ?:"));
        // `: ` standalone after an expression fragment — ternary.
        assert!(!is_statement_label_colon("x ? y :"));
    }

    #[test]
    fn statement_label_colon_rejects_package_separator() {
        // Trailing `::` is the package separator, always expression.
        assert!(!is_statement_label_colon("Foo::"));
        assert!(!is_statement_label_colon("Foo::bar::"));
        assert!(!is_statement_label_colon("::"));
    }

    #[test]
    fn statement_label_colon_rejects_label_after_expression() {
        // An identifier with whitespace before `:` is not a label (Perl requires
        // the colon to be flush), and treating it as a label would swallow
        // expression-position keyword completion.
        assert!(!is_statement_label_colon("x = LABEL"));
        assert!(!is_statement_label_colon("return foo"));
    }

    #[test]
    fn label_colon_makes_cursor_a_statement_position() {
        // `LABEL: wh|` — the fix from #15806.
        assert!(!is_in_expression_position("LABEL: ", 7));
        // `LABEL:` at start of file.
        assert!(!is_in_expression_position("FOO:", 4));
        // After `;`.
        assert!(!is_in_expression_position("foo(); LABEL: ", 14));
    }

    #[test]
    fn ternary_else_stays_an_expression_position() {
        // The `:` in `? :` must still be an expression position.
        assert!(is_in_expression_position("cond ? a : ", 10));
        assert!(is_in_expression_position("$x ? 1 : ", 9));
    }

    #[test]
    fn package_separator_stays_an_expression_position() {
        // The `::` in `Foo::bar` must still be an expression position.
        assert!(is_in_expression_position("Foo::", 5));
        assert!(is_in_expression_position("my $x = Foo::", 13));
    }
}
