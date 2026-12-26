//! Variable completion for Perl
//!
//! Provides completion for scalar, array, and hash variables with scope analysis.
//! Variables are ranked by scope distance: immediate scope > parent scope >
//! package level, giving users the most relevant completions first.
//!
//! Every local variable path admits candidates through
//! [`lexical_visibility`] BEFORE construction: a binding that is not visible
//! at the cursor never becomes a candidate, regardless of rank (#8941).

use super::lexical_visibility::{admit, select_exact_identities};
use super::scope_distance::compute_scope_sort_key;
use super::{context::CompletionContext, items::CompletionItem, items::InsertTextFormat};
use crate::providers::completion_item::CompletionItemLabelDetails;
use perl_semantic_analyzer::symbol::{ScopeId, Symbol, SymbolKind, SymbolTable};
use std::borrow::Cow;

fn admitted_symbols<'a>(
    symbol_table: &'a SymbolTable,
    cursor_scope_id: ScopeId,
    cursor_position: usize,
    symbols: impl IntoIterator<Item = &'a Symbol>,
) -> Vec<&'a Symbol> {
    let admitted: Vec<&Symbol> = symbols
        .into_iter()
        .filter(|symbol| admit(symbol_table, cursor_scope_id, cursor_position, symbol).is_visible())
        .collect();
    select_exact_identities(symbol_table, admitted)
}

fn variable_item(
    context: &CompletionContext,
    symbol_table: &SymbolTable,
    symbol: &Symbol,
    name: &str,
    sigil: &str,
    sort_tier: char,
    detail: String,
) -> CompletionItem {
    let insert_text = format!("{sigil}{name}");
    let scope_sort_key =
        compute_scope_sort_key(symbol_table, context.cursor_scope_id, symbol.scope_id);
    CompletionItem {
        label: Cow::Owned(insert_text.clone()),
        kind: super::items::CompletionItemKind::Variable,
        detail: Some(Cow::Owned(detail)),
        documentation: symbol.documentation.clone().map(Cow::Owned),
        insert_text: Some(Cow::Owned(insert_text.clone())),
        sort_text: Some(Cow::Owned(format!("{sort_tier}{scope_sort_key}_{name}"))),
        // Include the sigil in filter_text so strict-filtering clients match
        // when the user types the sigil prefix (e.g. `$c` matching `$count`).
        // (#5050 item 4)
        filter_text: Some(Cow::Owned(insert_text)),
        additional_edits: vec![],
        text_edit_range: Some((context.prefix_start, context.suffix_end)),
        commit_characters: None,
        insert_text_format: InsertTextFormat::PlainText,
        label_details: None,
    }
}

/// Add variable completions with scope-distance ranking.
///
/// Variables from the immediate scope rank highest, then parent scopes,
/// then package/global scope. This produces more relevant completion
/// lists when the same prefix matches variables at multiple scope depths.
pub fn add_variable_completions(
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    kind: SymbolKind,
    symbol_table: &SymbolTable,
    source: &str,
) {
    let sigil = kind.sigil().unwrap_or("");
    let prefix_without_sigil = context.prefix.trim_start_matches(sigil);
    // Accepting a name in the middle of a variable replaces the remaining
    // identifier too. Keep punctuation and adjacent expressions outside the edit,
    // and leave the non-sigil inventory's insertion geometry unchanged.
    //
    // #18462: the extension must stop exactly where the lexer's variable token
    // ends. `is_perl_identifier_continue` accepts `'` unconditionally (it
    // serves bareword identifiers), but the lexer folds an apostrophe into a
    // name only as an old-style package separator with a further name segment
    // behind it (`consume_qualified_identifier_in_string`), matching real
    // perl, where `print $dog'9` fails to parse because the apostrophe opens
    // a string instead of joining the name. So `$dog'9` and `$dog'` end the
    // token at `$dog` and the apostrophe stays outside the edit, while
    // `$dog's` and `$Foo'Bar` are one variable token (perl interpolates
    // `"$dog's"` as `$dog::s`) and the extension covers them whole.
    let edit_end = if context.prefix.starts_with(['$', '@', '%']) {
        let rest = source.get(context.position..).unwrap_or_default();
        let mut extension = 0usize;
        for (offset, ch) in rest.char_indices() {
            let continues = if ch == '\'' {
                rest[offset + ch.len_utf8()..]
                    .chars()
                    .next()
                    .is_some_and(perl_lexer::is_perl_identifier_start)
            } else {
                perl_lexer::is_perl_identifier_continue(ch)
            };
            if !continues {
                break;
            }
            extension += ch.len_utf8();
        }
        context.position + extension
    } else {
        context.position
    };

    for (name, symbols) in &symbol_table.symbols {
        if !name.starts_with(prefix_without_sigil) {
            continue;
        }

        // Admission before candidate construction (#8941): sibling/child/
        // ended scopes and future declarations contribute nothing; shadowed
        // outers are dropped so one label resolves to exactly one binding.
        let selected = admitted_symbols(
            symbol_table,
            context.cursor_scope_id,
            context.position,
            symbols.iter().filter(|symbol| symbol.kind == kind),
        );

        for symbol in selected {
            let detail =
                format!("{} {}{}", symbol.declaration.as_deref().unwrap_or(""), sigil, name)
                    .trim()
                    .to_string();
            let mut item = variable_item(context, symbol_table, symbol, name, sigil, '1', detail);
            item.text_edit_range = Some((context.prefix_start, edit_end));
            completions.push(item);
        }
    }

    // In `$$ref{key}` or `@$list` only a scalar can be dereferenced.
    let dereferenced = source
        .get(..context.prefix_start)
        .is_some_and(|before| before.ends_with(['$', '@', '%', '&']));
    if context.prefix.starts_with('$') && !dereferenced {
        add_element_completions(completions, context, symbol_table, source, edit_end);
    }
}

/// Offer `$name` for the elements of a visible `@name` or `%name`.
///
/// Perl spells one element with the scalar sigil (`$config{path}`,
/// `$lines[0]`), so a container is as much a completion of `$co` as a scalar
/// is. Only the name is inserted: the subscript is still to be typed, or
/// already follows the cursor. A `[` or `{` that does follow decides which
/// container is meant, and then outranks a scalar of the same name.
fn add_element_completions(
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    symbol_table: &SymbolTable,
    source: &str,
    edit_end: usize,
) {
    let name_prefix = context.prefix.trim_start_matches('$');
    let following = source.get(edit_end..).and_then(|rest| rest.chars().next());

    for (kind, open, subscript) in
        [(SymbolKind::array(), '[', "[…]"), (SymbolKind::hash(), '{', "{…}")]
    {
        let sort_tier = match following {
            Some(next) if next == open => '0',
            Some('[' | '{') => continue,
            _ => '2',
        };
        let container_sigil = kind.sigil().unwrap_or("");

        for (name, description) in ELEMENT_SPECIAL_VARIABLES {
            if name.starts_with(container_sigil) && name[1..].starts_with(name_prefix) {
                completions.push(element_item(
                    context,
                    edit_end,
                    &name[1..],
                    name,
                    subscript,
                    // Listed with the other predefined variables unless meant.
                    format!("{}_{name}", if sort_tier == '0' { "0z" } else { "3" }),
                    Some(Cow::Borrowed(description)),
                ));
            }
        }

        for (name, symbols) in &symbol_table.symbols {
            if !name.starts_with(name_prefix) {
                continue;
            }
            let selected = admitted_symbols(
                symbol_table,
                context.cursor_scope_id,
                context.position,
                symbols.iter().filter(|symbol| symbol.kind == kind),
            );
            for symbol in selected {
                // `$name` alone already names a visible scalar; only a
                // following subscript proves that the container is meant.
                if sort_tier == '2'
                    && completions.iter().any(|item| item.label.strip_prefix('$') == Some(name))
                {
                    continue;
                }
                let scope_sort_key =
                    compute_scope_sort_key(symbol_table, context.cursor_scope_id, symbol.scope_id);
                completions.push(element_item(
                    context,
                    edit_end,
                    name,
                    &format!("{container_sigil}{name}"),
                    subscript,
                    format!("{sort_tier}{scope_sort_key}_{name}"),
                    symbol.documentation.clone().map(Cow::Owned),
                ));
            }
        }
    }
}

/// Predefined containers whose elements are everyday Perl.
const ELEMENT_SPECIAL_VARIABLES: &[(&str, &str)] = &[
    ("@ARGV", "Command-line arguments to the script"),
    ("%ENV", "Environment variables (read/write)"),
    ("%INC", "Map of loaded module file paths keyed by module name"),
    ("%SIG", "Signal handlers keyed by signal name"),
];

fn element_item(
    context: &CompletionContext,
    edit_end: usize,
    name: &str,
    container: &str,
    subscript: &str,
    sort_text: String,
    documentation: Option<Cow<'static, str>>,
) -> CompletionItem {
    let label = format!("${name}");
    CompletionItem {
        label: Cow::Owned(label.clone()),
        kind: super::items::CompletionItemKind::Variable,
        detail: Some(Cow::Owned(format!("element of {container}"))),
        documentation,
        insert_text: Some(Cow::Owned(label.clone())),
        sort_text: Some(Cow::Owned(sort_text)),
        filter_text: Some(Cow::Owned(label)),
        additional_edits: vec![],
        text_edit_range: Some((context.prefix_start, edit_end)),
        commit_characters: None,
        insert_text_format: InsertTextFormat::PlainText,
        label_details: Some(CompletionItemLabelDetails {
            detail: Some(subscript.to_string()),
            description: Some(container.to_string()),
        }),
    }
}

/// Add special Perl variables
///
/// Offers a curated set of Perl magic/special variables (from perlvar) as
/// completion items keyed by sigil. Each entry carries a one-line description
/// so editors can display a tooltip without requiring the user to consult
/// the documentation separately.
pub fn add_special_variables(
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    sigil: &str,
) {
    let special_vars: &[(&str, &str)] = match sigil {
        "$" => &[
            // Topic / default variable
            ("$_", "Default input and pattern-search space (topic variable)"),
            // I/O and formatting
            ("$.", "Current line number of the last filehandle read"),
            ("$,", "Output field separator for print"),
            ("$/", "Input record separator (undef to slurp)"),
            ("$\\", "Output record separator appended by print"),
            ("$|", "Output auto-flush: set to 1 to disable buffering"),
            ("$\"", "List separator for interpolated arrays (default: space)"),
            ("$;", "Subscript separator for multi-dimensional hashes"),
            // Error and status
            ("$!", "Errno / last OS error message (POSIX::strerror)"),
            ("$@", "Error from the last eval block or do-file"),
            ("$?", "Child process status (wait status from system/backtick)"),
            // Process info
            ("$$", "Process ID of the current Perl process"),
            ("$0", "Name of the running program (can be assigned)"),
            // Regex capture groups
            ("$1", "First regex capture group from last successful match"),
            ("$2", "Second regex capture group from last successful match"),
            ("$3", "Third regex capture group from last successful match"),
            ("$4", "Fourth regex capture group from last successful match"),
            ("$5", "Fifth regex capture group from last successful match"),
            ("$6", "Sixth regex capture group from last successful match"),
            ("$7", "Seventh regex capture group from last successful match"),
            ("$8", "Eighth regex capture group from last successful match"),
            ("$9", "Ninth regex capture group from last successful match"),
            // Regex match strings
            ("$&", "Entire string matched by the last successful regex"),
            ("$`", "String preceding the last successful regex match"),
            ("$'", "String following the last successful regex match"),
            ("$+", "Last bracket matched by the last successful regex"),
            // Control variables
            ("$^O", "Operating system name (e.g. 'linux', 'MSWin32')"),
            ("$^V", "Perl interpreter version as a v-string"),
            ("$^T", "Script start time in seconds since the epoch"),
            ("$^W", "Global warning flag (prefer 'use warnings' instead)"),
            ("$^A", "Accumulator variable for write/format output"),
            ("$^I", "In-place edit extension (e.g. '.bak' with -i flag)"),
            ("$^F", "Maximum system file descriptor (default: 2)"),
            ("$^X", "Path to the current Perl interpreter executable"),
            ("$^D", "Debugging flags (numeric, set by -D flag)"),
            ("$^P", "Internal debugger flag; true when under debugger"),
            ("$^S", "Current interpreter state: true inside eval"),
            ("$^E", "OS-specific extended error information"),
            ("$^H", "Compile-time hints bitmask (internal)"),
            ("$^M", "Emergency memory pool for out-of-memory handler"),
            ("$^N", "Most recently matched capture group in the current regex"),
            ("$^R", "Result of the last successful (?{...}) assertion"),
        ],
        "@" => &[
            ("@_", "Subroutine arguments (passed by reference)"),
            ("@+", "Offsets where regex capture groups ended in the last successful match"),
            ("@-", "Offsets where regex capture groups started in the last successful match"),
            ("@ARGV", "Command-line arguments to the script"),
            ("@INC", "Module search paths (@INC for use/require)"),
            ("@ISA", "List of base classes for the current package"),
            ("@EXPORT", "Symbols exported by default from an Exporter module"),
            ("@EXPORT_OK", "Symbols exported on request from an Exporter module"),
        ],
        "%" => &[
            ("%ENV", "Environment variables (read/write)"),
            ("%INC", "Map of loaded module file paths keyed by module name"),
            ("%SIG", "Signal handlers keyed by signal name"),
            ("%+", "Named capture buffers from the last successful regex"),
            ("%-", "All named capture buffers (multi-valued) from last regex"),
        ],
        _ => &[],
    };

    for (var, description) in special_vars {
        if var.starts_with(&context.prefix) {
            completions.push(CompletionItem {
                label: Cow::Owned(var.to_string()),
                kind: super::items::CompletionItemKind::Variable,
                detail: Some(Cow::Borrowed("special variable")),
                documentation: Some(Cow::Owned(description.to_string())),
                insert_text: Some(Cow::Owned(var.to_string())),
                // A bare sigil lists the document's own variables first (#11858);
                // the forty punctuation variables follow.
                sort_text: Some(Cow::Owned(format!("3_{}", var))),
                filter_text: Some(Cow::Owned(var.to_string())),
                additional_edits: vec![],
                text_edit_range: Some((context.prefix_start, context.suffix_end)),
                commit_characters: None,
                insert_text_format: InsertTextFormat::PlainText,
                label_details: None,
            });
        }
    }
}

/// Add all variables without sigils (for interpolation contexts)
///
/// Uses the same cursor-visibility admission as the sigil path (#8941) and
/// scope-distance ranking so closer variables sort before distant ones,
/// while keeping the `5x_` prefix to rank below sigil-prefixed completions.
pub fn add_all_variables(
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    symbol_table: &SymbolTable,
) {
    // Only add if the prefix doesn't already have a sigil
    if !context.prefix.starts_with(['$', '@', '%', '&']) {
        let selected = admitted_symbols(
            symbol_table,
            context.cursor_scope_id,
            context.position,
            symbol_table.symbols.iter().flat_map(|(name, symbols)| {
                symbols.iter().filter(move |symbol| {
                    symbol.kind.is_variable() && name.starts_with(&context.prefix)
                })
            }),
        );

        for symbol in selected {
            let name = symbol.name.as_str();
            let sigil = symbol.kind.sigil().unwrap_or("");
            let detail = format!("{} variable", symbol.declaration.as_deref().unwrap_or(""));
            completions.push(variable_item(
                context,
                symbol_table,
                symbol,
                name,
                sigil,
                '5',
                detail,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perl_parser_core::SourceLocation;
    use perl_semantic_analyzer::symbol::{Scope, ScopeKind};

    fn table() -> SymbolTable {
        let mut table = SymbolTable::new();
        for (id, parent, kind, start, end) in [
            (0usize, None, ScopeKind::Global, 0usize, 100usize),
            (1, Some(0), ScopeKind::Subroutine, 10, 90),
            (2, Some(1), ScopeKind::Block, 20, 50),
            (3, Some(1), ScopeKind::Block, 55, 80),
        ] {
            table.scopes.insert(
                id,
                Scope {
                    id,
                    parent,
                    kind,
                    location: SourceLocation { start, end },
                    symbols: std::collections::HashSet::new(),
                },
            );
        }
        table
    }

    fn symbol(
        name: &str,
        kind: SymbolKind,
        declaration: &str,
        scope_id: ScopeId,
        start: usize,
    ) -> Symbol {
        Symbol {
            name: name.to_string(),
            qualified_name: name.to_string(),
            kind,
            location: SourceLocation { start, end: start + 4 },
            scope_id,
            declaration: Some(declaration.to_string()),
            documentation: None,
            attributes: vec![],
        }
    }

    /// Items offered at `|` in `marked`, in display order.
    fn offered(marked: &str) -> Vec<CompletionItem> {
        let position = marked.find('|').unwrap_or(marked.len());
        let source = marked.replacen('|', "", 1);
        let ast = perl_tdd_support::must(perl_parser_core::Parser::new(&source).parse());
        crate::providers::completion::CompletionProvider::new_with_index_and_source(
            &ast, &source, None,
        )
        .get_completions(&source, position)
    }

    fn labels(items: &[CompletionItem]) -> Vec<&str> {
        items.iter().map(|item| item.label.as_ref()).collect()
    }

    #[test]
    fn elements_of_visible_containers_complete_with_the_scalar_sigil() {
        let declared = "my %config = (a => 1);\nmy @cones = (1);\n";
        for (typed, expected) in [
            ("print $co|;\n", vec!["$cones", "$config"]),
            ("print $co|{a};\n", vec!["$config"]),
            ("print $co|[0];\n", vec!["$cones"]),
            ("print \"$co|{a}\";\n", vec!["$config"]),
            ("print @co|;\n", vec!["@cones"]),
        ] {
            let items = offered(&format!("{declared}{typed}"));
            let mut found = labels(&items);
            found.sort_unstable();
            let mut expected = expected;
            expected.sort_unstable();
            assert_eq!(found, expected, "{typed}");
        }
    }

    #[test]
    fn element_completion_replaces_the_whole_name_and_keeps_the_subscript() {
        let marked = "my %config;\nprint $co|nf{a};\n";
        let items = offered(marked);
        assert_eq!(labels(&items), ["$config"]);
        let (start, end) = perl_tdd_support::must_some(items[0].text_edit_range);
        let source = marked.replacen('|', "", 1);
        assert_eq!(&source[start..end], "$conf");
        assert_eq!(items[0].insert_text.as_deref(), Some("$config"));
        let details = perl_tdd_support::must_some(items[0].label_details.clone());
        assert_eq!(details.detail.as_deref(), Some("{…}"));
        assert_eq!(details.description.as_deref(), Some("%config"));
    }

    #[test]
    fn a_scalar_of_the_same_name_is_listed_once_as_itself() {
        let items = offered("my $row = 1; my @row = (1);\nprint $ro|;\n");
        assert_eq!(labels(&items), ["$row"]);
        assert!(items[0].label_details.is_none(), "{:?}", items[0]);
        // With a subscript the same label means the container.
        let items = offered("my $row = 1; my @row = (1);\nprint $ro|[0];\n");
        assert_eq!(labels(&items), ["$row"]);
        assert_eq!(items[0].detail.as_deref(), Some("element of @row"));
    }

    #[test]
    fn a_dereferenced_name_completes_to_a_scalar_and_keeps_the_dereference() {
        for typed in ["@$co|", "%$co|", "$$co|{a}", "&$co|()", "@{$co|}"] {
            let marked = format!("my $code; my %config;\nf({typed});\n");
            let items = offered(&marked);
            let source = marked.replacen('|', "", 1);
            let item = &items[0];
            assert_eq!(item.label, "$code", "{typed}");
            let (start, _) = perl_tdd_support::must_some(item.text_edit_range);
            assert_eq!(source[start..].chars().next(), Some('$'), "{typed}");
            assert_eq!(source[start..].chars().nth(1), Some('c'), "{typed}");
            let elements_allowed = typed == "@{$co|}";
            assert_eq!(labels(&items).contains(&"$config"), elements_allowed, "{typed}");
        }
        assert!(labels(&offered("my $code;\nprint $$|;\n")).contains(&"$$"));
    }

    #[test]
    fn out_of_scope_and_later_containers_offer_no_elements() {
        assert!(offered("sub f { my %config; }\nprint $co|;\nmy @cones;\n").is_empty());
    }

    #[test]
    fn predefined_containers_offer_elements() {
        assert_eq!(labels(&offered("print $EN|{HOME};\n")), ["$ENV"]);
        assert_eq!(labels(&offered("print $ARG|;\n")), ["$ARGV"]);
        assert!(offered("print $EN|[0];\n").is_empty());
    }

    #[test]
    fn a_bare_sigil_lists_own_variables_before_punctuation() {
        let items = offered("my $total = 1; my %seen;\nprint $|;\n");
        assert_eq!(&labels(&items)[..2], ["$total", "$seen"]);
        assert!(labels(&items).contains(&"$!"));
    }

    #[test]
    fn a_function_is_offered_after_a_closed_package_block() {
        for declaration in ["package Foo;", "package Foo; use Moo;"] {
            let items = offered(&format!(
                "sub run_for {{ 1 }}\n{{\n    {declaration}\n    sub run_foo {{ 1 }}\n}}\n\
                 sub run_fast {{ 1 }}\nrun_f|\n"
            ));
            let labels = labels(&items);
            for name in ["run_for", "run_fast"] {
                assert!(labels.contains(&name), "{declaration} {labels:?}");
            }
            assert!(!labels.contains(&"run_foo"), "{declaration} {labels:?}");
        }
        // Still inside the block, the block's own package is current.
        let items = offered(
            "sub run_for { 1 }\n{\n    package Foo;\n    sub run_foo { 1 }\n    run_f|;\n}\n",
        );
        assert_eq!(labels(&items), ["run_foo"]);
    }

    /// Clients drop an item whose filter text doesn't match the text its edit
    /// replaces, so a qualified name must filter as a qualified name.
    #[test]
    fn qualified_members_filter_by_the_text_they_replace() {
        for (marked, inserted) in [
            (
                "package Foo; our $limit = 1; sub load { 1 }\npackage main;\nFoo::lo|;\n",
                "Foo::load",
            ),
            ("package Foo; our $limit = 1;\npackage main;\nprint $Foo::li|;\n", "$Foo::limit"),
            ("use Scalar::Util;\nScalar::Util::ble|;\n", "Scalar::Util::blessed"),
        ] {
            let items = offered(marked);
            let source = marked.replacen('|', "", 1);
            let cursor = marked.find('|').unwrap_or(0);
            let item = perl_tdd_support::must_some(
                items.iter().find(|item| item.insert_text.as_deref() == Some(inserted)),
            );
            let (start, _) = perl_tdd_support::must_some(item.text_edit_range);
            let filter = item.filter_text.as_deref().unwrap_or(&item.label);
            assert!(filter.starts_with(&source[start..cursor]), "{marked}: {filter:?}");
        }
    }

    #[test]
    fn elsif_variables_are_offered_only_inside_their_block() {
        let source = |second: &str, last: &str| {
            format!(
                "if (my $value0 = f()) {{ my $value1; }}\nelsif (1) {{ my $value2; }}\n\
                 elsif (2) {{ my $value3; {second} }}\nelse {{ my $value4; {last} }}\n"
            )
        };
        let second = offered(&source("$valu|;", ""));
        // `my` in the `if` condition stays visible in every later branch.
        assert_eq!(labels(&second), ["$value3", "$value0"]);
        let last = offered(&source("", "$valu|;"));
        assert_eq!(labels(&last), ["$value4", "$value0"]);
    }

    #[test]
    fn admitted_symbols_empty_iterator_is_empty() {
        let table = table();
        let selected = admitted_symbols(&table, 2, 30, std::iter::empty());
        assert!(selected.is_empty());
    }

    #[test]
    fn admitted_symbols_filter_drops_after_cursor_and_sibling_scope() {
        let table = table();
        let visible = symbol("ok", SymbolKind::scalar(), "my", 2, 21);
        let future = symbol("later", SymbolKind::scalar(), "my", 2, 40);
        // Pre-cursor so DeclaredAfterCursor cannot mask a sibling-scope miss.
        let sibling = symbol("only_a", SymbolKind::scalar(), "my", 3, 25);
        let selected = admitted_symbols(&table, 2, 30, [&visible, &future, &sibling]);
        assert_eq!(selected.len(), 1);
        assert!(std::ptr::eq(selected[0], &visible));
    }

    #[test]
    fn admitted_symbols_identity_keeps_innermost_and_distinct_kinds() {
        let table = table();
        let outer = symbol("value", SymbolKind::scalar(), "my", 1, 11);
        let inner = symbol("value", SymbolKind::scalar(), "my", 2, 21);
        let array = symbol("value", SymbolKind::array(), "my", 2, 22);
        let selected = admitted_symbols(&table, 2, 30, [&outer, &inner, &array]);
        assert_eq!(selected.len(), 2);
        assert!(std::ptr::eq(selected[0], &inner), "innermost scalar must survive");
        assert!(std::ptr::eq(selected[1], &array), "distinct kind must not shadow");
    }
}
