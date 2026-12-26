//! Package member completion for Perl
//!
//! Provides completion for package members using workspace index integration.

use super::{
    context::CompletionContext,
    items::{CompletionItem, CompletionItemKind, InsertTextFormat},
    workspace,
};
use perl_semantic_analyzer::symbol::{
    Symbol as LocalSymbol, SymbolKind as LocalSymbolKind, SymbolTable,
};
use perl_workspace::workspace_index::{
    SymbolKind as WsSymbolKind, WorkspaceIndex, WorkspaceSymbol,
};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

fn known_core_module_members(package_name: &str) -> &'static [(&'static str, &'static str)] {
    match package_name {
        "Cwd" => &[
            ("getcwd", "Return the current working directory."),
            ("abs_path", "Return the absolute path for a file or directory."),
            ("realpath", "Return the canonicalized path with symlinks resolved."),
        ],
        "Data::Dumper" => &[("Dumper", "Serialize Perl values into Perl source form.")],
        "Digest::MD5" => &[
            ("md5", "Compute the raw MD5 digest for the provided data."),
            ("md5_hex", "Compute the MD5 digest and return it as hexadecimal."),
            ("md5_base64", "Compute the MD5 digest and return it as base64."),
        ],
        "File::Basename" => &[
            ("basename", "Extract the filename portion from a path."),
            ("dirname", "Extract the directory portion from a path."),
            ("fileparse", "Split a pathname into filename, directory, and suffix."),
        ],
        "File::Spec" => &[
            ("catfile", "Join path parts into a platform-correct filename."),
            ("catdir", "Join path parts into a platform-correct directory."),
            ("splitpath", "Split a path into volume, directories, and file."),
            ("splitdir", "Split a directory path into its individual components."),
        ],
        "List::Util" => &[
            ("first", "Return the first value for which the block evaluates true."),
            ("max", "Return the largest value in a list."),
            ("min", "Return the smallest value in a list."),
            ("sum", "Return the numeric sum of the provided values."),
            ("reduce", "Fold a list into a single value using a block."),
            ("shuffle", "Return the list in randomized order."),
            ("uniq", "Return the unique values from the list in order."),
        ],
        "MIME::Base64" => &[
            ("encode_base64", "Encode binary data into base64 text."),
            ("decode_base64", "Decode base64 text into binary data."),
        ],
        "Scalar::Util" => &[
            ("blessed", "Return the package name if a reference is blessed."),
            ("looks_like_number", "Check whether a scalar behaves like a number."),
            ("reftype", "Return the underlying reference type."),
            ("weaken", "Turn a reference into a weak reference."),
        ],
        "Time::HiRes" => &[
            ("time", "Return the current time with sub-second resolution."),
            ("sleep", "Sleep for fractional seconds."),
            ("usleep", "Sleep for a number of microseconds."),
            ("gettimeofday", "Return the current time as seconds and microseconds."),
        ],
        // utf8:: is a core namespace for explicit UTF-8 encoding control on
        // scalars (perldoc utf8). See GitHub issue #3371.
        "utf8" => &[
            (
                "encode",
                "Encode SCALAR in place from Unicode to UTF-8 bytes; clears the UTF-8 flag.",
            ),
            (
                "decode",
                "Decode SCALAR in place from UTF-8 bytes to Unicode; sets the UTF-8 flag on success.",
            ),
            ("is_utf8", "Return true if the UTF-8 flag is set on SCALAR."),
            (
                "valid",
                "Return true if the internal UTF-8 state of SCALAR is consistent (valid UTF-8 with flag on, or raw bytes with flag off).",
            ),
            (
                "upgrade",
                "Convert SCALAR in place to Perl's internal UTF-8 form; sets the UTF-8 flag.",
            ),
            (
                "downgrade",
                "Convert SCALAR in place out of Perl's internal UTF-8 form; croaks unless FAIL_OK is true.",
            ),
            (
                "native_to_unicode",
                "Return the Unicode code point corresponding to a native-platform code point.",
            ),
            (
                "unicode_to_native",
                "Return the native-platform code point for a Unicode code point.",
            ),
        ],
        _ => &[],
    }
}

fn known_core_member_documentation(package_name: &str, member_name: &str, summary: &str) -> String {
    format!(
        "Exported function `{package_name}::{member_name}` from core module `{package_name}`.\n\n{summary}\n\nSee `perldoc {package_name}`."
    )
}

fn fallback_member_documentation(package_name: &str, symbol: &WorkspaceSymbol) -> String {
    let qualified_name = qualified_member_name(package_name, symbol);

    match symbol.kind {
        WsSymbolKind::Export => {
            format!("Exported function `{qualified_name}` from package `{package_name}`.")
        }
        WsSymbolKind::Subroutine => {
            format!("Subroutine `{qualified_name}` defined in package `{package_name}`.")
        }
        WsSymbolKind::Method => {
            format!("Method `{qualified_name}` defined in package `{package_name}`.")
        }
        WsSymbolKind::Variable(_) => {
            format!("Package variable `{qualified_name}` declared in `{package_name}`.")
        }
        WsSymbolKind::Constant => {
            format!("Constant `{qualified_name}` declared in `{package_name}`.")
        }
        _ => format!("Package member `{qualified_name}` from `{package_name}`."),
    }
}

fn package_member_documentation(package_name: &str, symbol: &WorkspaceSymbol) -> Option<String> {
    symbol
        .documentation
        .clone()
        .or_else(|| Some(fallback_member_documentation(package_name, symbol)))
}

fn split_sigil(name: &str) -> (Option<char>, &str) {
    let mut chars = name.chars();
    match chars.next() {
        Some(sigil @ ('$' | '@' | '%')) => (Some(sigil), &name[sigil.len_utf8()..]),
        _ => (None, name),
    }
}

fn symbol_member_name(symbol: &WorkspaceSymbol) -> &str {
    match symbol.kind {
        WsSymbolKind::Variable(_) => split_sigil(&symbol.name).1,
        _ => &symbol.name,
    }
}

fn symbol_sigil(symbol: &WorkspaceSymbol) -> Option<char> {
    match symbol.kind {
        WsSymbolKind::Variable(_) => split_sigil(&symbol.name).0,
        _ => None,
    }
}

fn qualified_member_name(package_name: &str, symbol: &WorkspaceSymbol) -> String {
    match symbol.kind {
        WsSymbolKind::Variable(_) => {
            let (sigil, bare_name) = split_sigil(&symbol.name);
            format!("{}{package_name}::{bare_name}", sigil.unwrap_or('$'))
        }
        _ => symbol
            .qualified_name
            .clone()
            .unwrap_or_else(|| format!("{package_name}::{}", symbol.name)),
    }
}

fn add_known_core_module_completions(
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    package_name: &str,
    member_prefix: &str,
) {
    let mut seen_labels: HashSet<String> =
        completions.iter().map(|item| item.label.to_string()).collect();

    for (member_name, summary) in known_core_module_members(package_name) {
        if !member_name.starts_with(member_prefix)
            || !seen_labels.insert((*member_name).to_string())
        {
            continue;
        }

        completions.push(CompletionItem {
            label: Cow::Owned((*member_name).to_string()),
            kind: CompletionItemKind::Function,
            detail: Some(Cow::Owned(package_name.to_string())),
            documentation: Some(Cow::Owned(known_core_member_documentation(
                package_name,
                member_name,
                summary,
            ))),
            // The range starts before the package qualifier, matching the
            // other package producers' fully qualified insertion contract.
            insert_text: Some(Cow::Owned(format!("{package_name}::{member_name}"))),
            sort_text: Some(Cow::Owned(format!("2_{member_name}"))),
            // Clients match this against the whole range, qualifier included.
            filter_text: Some(Cow::Owned(format!("{package_name}::{member_name}"))),
            additional_edits: vec![],
            text_edit_range: Some((context.prefix_start, context.suffix_end)),
            commit_characters: None,
            insert_text_format: InsertTextFormat::PlainText,
            label_details: None,
        });
    }
}

fn local_symbol_kind(symbol: &LocalSymbol) -> Option<CompletionItemKind> {
    match symbol.kind {
        LocalSymbolKind::Subroutine | LocalSymbolKind::Method => Some(CompletionItemKind::Function),
        LocalSymbolKind::Variable(_) => Some(CompletionItemKind::Variable),
        LocalSymbolKind::Constant => Some(CompletionItemKind::Constant),
        _ => None,
    }
}

fn local_symbol_sigil(symbol: &LocalSymbol) -> Option<char> {
    symbol.kind.sigil().and_then(|sigil| sigil.chars().next())
}

fn is_source_backed_local_package_member(symbol: &LocalSymbol) -> bool {
    let generated_declaration = matches!(
        symbol.declaration.as_deref(),
        Some(
            "has"
                | "requires"
                | "before"
                | "after"
                | "around"
                | "override"
                | "augment"
                | "mk_accessors"
                | "mk_ro_accessors"
                | "mk_rw_accessors"
                | "mk_wo_accessors"
        )
    );
    let generated_attribute = symbol.attributes.iter().any(|attribute| {
        attribute.starts_with("framework=")
            || attribute.starts_with("modifier=")
            || attribute == "requires=true"
    });
    if generated_declaration || generated_attribute {
        return false;
    }

    match symbol.kind {
        LocalSymbolKind::Subroutine | LocalSymbolKind::Method => symbol.declaration.is_none(),
        LocalSymbolKind::Variable(_) => symbol.declaration.as_deref() == Some("our"),
        LocalSymbolKind::Constant => {
            matches!(symbol.declaration.as_deref(), Some("constant" | "const" | "readonly"))
        }
        _ => false,
    }
}

fn add_local_package_completions(
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    symbol_table: &SymbolTable,
    package_name: &str,
    member_prefix: &str,
    requested_sigil: Option<char>,
) -> usize {
    let mut seen_labels: HashSet<String> =
        completions.iter().map(|item| item.label.to_string()).collect();
    let qualified_prefix = format!("{package_name}::");
    let mut added = 0;

    let mut symbols: Vec<&LocalSymbol> =
        symbol_table.symbols.values().flat_map(|items| items.iter()).collect();
    symbols.sort_by_key(|symbol| symbol.location.start);

    for symbol in symbols {
        let Some(item_kind) = local_symbol_kind(symbol) else {
            continue;
        };
        if !is_source_backed_local_package_member(symbol) {
            continue;
        }
        if requested_sigil.is_some() && local_symbol_sigil(symbol) != requested_sigil {
            continue;
        }
        let Some(member_name) = symbol.qualified_name.strip_prefix(&qualified_prefix) else {
            continue;
        };
        if member_name.contains("::")
            || !member_name.starts_with(member_prefix)
            || !seen_labels.insert(symbol.name.clone())
        {
            continue;
        }

        // The range covers a typed sigil too, so the insertion restores it.
        let qualified_name = match local_symbol_sigil(symbol) {
            Some(sigil) => format!("{sigil}{}", symbol.qualified_name),
            None => symbol.qualified_name.clone(),
        };
        completions.push(CompletionItem {
            label: Cow::Owned(symbol.name.clone()),
            kind: item_kind,
            detail: Some(Cow::Owned(package_name.to_string())),
            documentation: Some(Cow::Owned(format!(
                "Source-backed package member `{}` from current document.",
                symbol.qualified_name
            ))),
            insert_text: Some(Cow::Owned(qualified_name.clone())),
            sort_text: Some(Cow::Owned(format!("0_{}", symbol.name))),
            // Clients match this against the whole range, qualifier included.
            filter_text: Some(Cow::Owned(qualified_name)),
            additional_edits: vec![],
            text_edit_range: Some((context.prefix_start, context.suffix_end)),
            commit_characters: None,
            insert_text_format: InsertTextFormat::PlainText,
            label_details: None,
        });
        added += 1;
    }

    added
}

/// Add package member completions
pub fn add_package_completions(
    completions: &mut Vec<CompletionItem>,
    context: &CompletionContext,
    symbol_table: &SymbolTable,
    workspace_index: &Option<Arc<WorkspaceIndex>>,
) {
    // Split the prefix into package name and member prefix
    let (requested_sigil, prefix_body) = split_sigil(&context.prefix);
    let mut parts: Vec<&str> = prefix_body.split("::").collect();
    if parts.len() < 2 {
        return;
    }
    let member_prefix = parts.pop().unwrap_or("");
    let package_name = parts.join("::");

    let local_member_count = add_local_package_completions(
        completions,
        context,
        symbol_table,
        &package_name,
        member_prefix,
        requested_sigil,
    );
    let mut seen_labels: HashSet<String> =
        completions.iter().map(|item| item.label.to_string()).collect();

    // Query workspace index for members of the package (if available)
    let mut workspace_member_count = 0;
    if let Some(index) = workspace_index {
        // Phase 1: collect subroutines and methods from the full @ISA chain so that
        // inherited methods appear (e.g. Child:: shows methods from Parent).
        // `collect_all_package_members` intentionally filters to callable kinds; it
        // does NOT return Constants or Variables.
        let method_members = workspace::collect_all_package_members(index, &package_name);

        // Phase 2: collect direct (own-package) non-callable members — Constants,
        // Variables, and Exports — that are not traversed by the BFS above.
        // Direct membership only (#17160): a same-root descendant namespace is
        // not this package, so its members must not be offered here. Sub-local
        // `my`/`state` lexicals are skipped outright (#17162): they have no
        // package-qualified name, so `Animal::$self` is never valid Perl.
        // We intentionally do NOT inherit constants/variables through @ISA
        // (that would be surprising UX).
        let direct_members: Vec<WorkspaceSymbol> = index
            .get_direct_package_members(&package_name)
            .into_iter()
            .filter(|symbol| !symbol.is_lexical)
            .collect();

        let all_members = method_members.into_iter().chain(direct_members);

        for symbol in all_members {
            let item_kind = match symbol.kind {
                WsSymbolKind::Export | WsSymbolKind::Subroutine | WsSymbolKind::Method => {
                    CompletionItemKind::Function
                }
                WsSymbolKind::Variable(_) => CompletionItemKind::Variable,
                WsSymbolKind::Constant => CompletionItemKind::Constant,
                // Nested packages (`Animal::` very often continues to
                // `Animal::Dog`) rank at tier `2n` — after own-package
                // members (`2_`), before inherited members (`3_`) — instead
                // of relying on the name-only runtime fallback tier (#17162).
                // Label, filter text, and insertion carry the full nested
                // name so the completed text stays valid regardless of how
                // the client applies the prefix edit range. Sigil-qualified
                // requests (`$Animal::`) ask for a package variable, so a
                // package name must never answer them: skip before the
                // push rather than relying on the sigil guard below.
                WsSymbolKind::Package => {
                    let nested_prefix = format!("{package_name}::");
                    if requested_sigil.is_none()
                        && let Some(bare_name) = symbol.name.strip_prefix(&nested_prefix)
                        && !bare_name.is_empty()
                        && bare_name.starts_with(member_prefix)
                        && seen_labels.insert(symbol.name.clone())
                    {
                        completions.push(CompletionItem {
                            label: Cow::Owned(symbol.name.clone()),
                            kind: CompletionItemKind::Module,
                            detail: Some(Cow::Owned(format!("nested package of {package_name}"))),
                            documentation: Some(Cow::Owned(format!(
                                "Nested package `{}` declared in the workspace.",
                                symbol.name
                            ))),
                            insert_text: Some(Cow::Owned(symbol.name.clone())),
                            sort_text: Some(Cow::Owned(format!("2n_{bare_name}"))),
                            filter_text: Some(Cow::Owned(symbol.name.clone())),
                            additional_edits: vec![],
                            text_edit_range: Some((context.prefix_start, context.suffix_end)),
                            commit_characters: None,
                            insert_text_format: InsertTextFormat::PlainText,
                            label_details: None,
                        });
                    }
                    continue;
                }
                _ => continue,
            };
            if requested_sigil.is_some() && symbol_sigil(&symbol) != requested_sigil {
                continue;
            }

            let member_name = symbol_member_name(&symbol);
            if member_name.starts_with(member_prefix) && seen_labels.insert(symbol.name.clone()) {
                workspace_member_count += 1;

                // Determine ranking: own-package methods rank higher than inherited
                // Use tier 2 for own methods, tier 3 for inherited (consistent with method completion)
                let defining_pkg =
                    symbol.container_name.as_deref().unwrap_or(package_name.as_str());
                let tier = if defining_pkg == package_name { "2" } else { "3" };

                completions.push(CompletionItem {
                    label: Cow::Owned(symbol.name.clone()),
                    kind: item_kind,
                    detail: if defining_pkg == package_name {
                        Some(Cow::Owned(package_name.clone()))
                    } else {
                        Some(Cow::Owned(format!("{package_name} (from {defining_pkg})")))
                    },
                    documentation: package_member_documentation(&package_name, &symbol)
                        .map(Cow::Owned),
                    insert_text: Some(Cow::Owned(qualified_member_name(&package_name, &symbol))),
                    sort_text: Some(Cow::Owned(format!("{}_{}", tier, symbol.name))),
                    // Clients match this against the whole range, qualifier included.
                    filter_text: Some(Cow::Owned(qualified_member_name(&package_name, &symbol))),
                    // The insertion is fully qualified, so it remains valid
                    // without an import. Import edits are withdrawn (#11158).
                    additional_edits: vec![],
                    text_edit_range: Some((context.prefix_start, context.suffix_end)),
                    commit_characters: None,
                    insert_text_format: InsertTextFormat::PlainText,
                    label_details: None,
                });
            }
        }
    }

    // Only add core module completions if workspace didn't provide any
    if local_member_count == 0 && workspace_member_count == 0 {
        add_known_core_module_completions(completions, context, &package_name, member_prefix);
    }
}
