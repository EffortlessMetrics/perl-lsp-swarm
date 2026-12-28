//! Mojolicious route-to-controller resolution helpers.
//!
//! This module owns framework-specific parsing so the generic navigation
//! handler does not need to understand every supported route declaration shape.

use crate::ast::{Node, NodeKind};
use crate::protocol::JsonRpcError;
use crate::state::ParsedSnapshot;
use perl_parser_core::SourceRegionKind;
use perl_semantic_analyzer::analysis::mojo_base_activation::extract_mojo_base_activation_sites;
use perl_semantic_facts::framework_adapters::mojo_base::MojoBaseParentSelection;
use perl_semantic_facts::framework_adapters::mojolicious::MOJOLICIOUS_APPLICATION_PARENT;
use perl_semantic_facts::{FileId, SourceGeneration};
use std::sync::OnceLock;

static MOJO_STRING_ROUTE_RE: OnceLock<Result<regex::Regex, regex::Error>> = OnceLock::new();
static MOJO_KV_ROUTE_RE: OnceLock<Result<regex::Regex, regex::Error>> = OnceLock::new();
static MOJO_KV_ROUTE_RE_ACTION_FIRST: OnceLock<Result<regex::Regex, regex::Error>> =
    OnceLock::new();

fn get_mojo_string_route_regex() -> Result<&'static regex::Regex, JsonRpcError> {
    MOJO_STRING_ROUTE_RE
        .get_or_init(|| {
            regex::Regex::new(
                r##"->\s*to\s*\(\s*['"](?P<controller>[^'"#]+)#(?P<action>[^'"]+)['"]\s*\)"##,
            )
        })
        .as_ref()
        .map_err(|err| {
            crate::protocol::internal_error(&format!(
                "Failed to initialize Mojolicious route regex: {err}"
            ))
        })
}

fn get_mojo_kv_route_regex() -> Result<&'static regex::Regex, JsonRpcError> {
    MOJO_KV_ROUTE_RE
        .get_or_init(|| {
            regex::Regex::new(
                r#"->\s*to\s*\(\s*controller\s*=>\s*['"](?P<controller>[^'"]+)['"]\s*,\s*action\s*=>\s*['"](?P<action>[^'"]+)['"]\s*\)"#,
            )
        })
        .as_ref()
        .map_err(|err| {
            crate::protocol::internal_error(&format!(
                "Failed to initialize Mojolicious route regex: {err}"
            ))
        })
}

fn get_mojo_kv_route_regex_action_first() -> Result<&'static regex::Regex, JsonRpcError> {
    MOJO_KV_ROUTE_RE_ACTION_FIRST
        .get_or_init(|| {
            regex::Regex::new(
                r#"->\s*to\s*\(\s*action\s*=>\s*['"](?P<action>[^'"]+)['"]\s*,\s*controller\s*=>\s*['"](?P<controller>[^'"]+)['"]\s*\)"#,
            )
        })
        .as_ref()
        .map_err(|err| {
            crate::protocol::internal_error(&format!(
                "Failed to initialize Mojolicious route regex: {err}"
            ))
        })
}

fn mojolicious_app_root(current_package: &str) -> Option<String> {
    let package = current_package.trim();
    if package.is_empty() {
        return None;
    }

    Some(package.strip_suffix("::App").unwrap_or(package).to_string())
}

fn normalize_mojolicious_controller_name(raw: &str) -> Option<String> {
    let normalized = raw.trim().trim_matches('\'').trim_matches('"').trim();
    if normalized.is_empty() {
        return None;
    }

    let mut segments = Vec::new();
    for segment in
        normalized.split("::").flat_map(|part| part.split('/')).flat_map(|part| part.split('-'))
    {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let mut normalized_segment = String::new();
        let mut capitalize_next = true;
        for ch in segment.chars() {
            if ch == '_' {
                capitalize_next = true;
                continue;
            }

            if capitalize_next {
                normalized_segment.extend(ch.to_uppercase());
                capitalize_next = false;
            } else {
                normalized_segment.push(ch);
            }
        }

        if normalized_segment.is_empty() {
            continue;
        }
        segments.push(normalized_segment);
    }

    if segments.is_empty() { None } else { Some(segments.join("::")) }
}

/// Use the parser's complete method suffix, never an excerpt around the
/// cursor. A quoted example of a call has no owning MethodCall.
fn route_suffix_at(node: &Node, offset: usize) -> Option<std::ops::Range<usize>> {
    // A plain $mailer->to(...) is not a routing call, even in an app.
    // Only the literal route-builder chain is supported by this fallback.
    let mut pending = vec![node];
    while let Some(current) = pending.pop() {
        if let NodeKind::MethodCall { object, method, .. } = &current.kind
            && method == "to"
            && object.location.end <= offset
            && let NodeKind::MethodCall { method: builder, .. } = &object.kind
            && matches!(
                builder.as_str(),
                "get"
                    | "post"
                    | "put"
                    | "delete"
                    | "patch"
                    | "query"
                    | "options"
                    | "any"
                    | "under"
                    | "websocket"
                    | "route"
            )
        {
            return Some(object.location.end..current.location.end);
        }
        current.for_each_child(|child| {
            if (child.location.start..child.location.end).contains(&offset) {
                pending.push(child);
            }
        });
    }
    None
}

/// Keep the legacy provider scoped to a literal Mojolicious application
/// import in this package. This is source evidence only, not version or
/// runtime activation evidence. Canonical route facts remain owned by #9703.
fn is_mojolicious_app(snapshot: &ParsedSnapshot, package: &str, arrow: usize) -> bool {
    let Some(ast) = snapshot.ast() else { return false };
    let hash = snapshot.content_hash();
    let sites = extract_mojo_base_activation_sites(
        ast,
        snapshot.source(),
        FileId(hash & 0xFFFF_FFFF),
        SourceGeneration::known(format!("lsp-doc:{hash:016x}")),
    );
    let mut local = sites.iter().filter(|site| site.anchor.package.as_deref() == Some(package));
    let Some(site) = local.next() else { return false };
    local.next().is_none()
        && site.anchor.span_end_byte as usize <= arrow
        && site.anchor.parent_range.is_some()
        && site.evidence.unmodeled_options.is_empty()
        && matches!(&site.evidence.parent, MojoBaseParentSelection::Literal(name)
            if name == MOJOLICIOUS_APPLICATION_PARENT)
}

pub(super) fn mojolicious_route_target(
    snapshot: &ParsedSnapshot,
    offset: usize,
) -> Option<(String, &str)> {
    let regions = snapshot.source_region_index();
    if regions.classify_offset(offset).proven_kind() != Some(SourceRegionKind::StringLiteral) {
        return None;
    }
    let ast = snapshot.ast()?;
    let suffix = route_suffix_at(ast, offset)?;
    let source = snapshot.source();
    let call = source.get(suffix.clone())?.trim_start();
    let arrow = suffix.end.checked_sub(call.len())?;
    if regions.classify_offset(arrow).proven_kind() != Some(SourceRegionKind::Code) {
        return None;
    }
    let cursor = offset.checked_sub(arrow)?;
    for regex in [
        get_mojo_string_route_regex().ok()?,
        get_mojo_kv_route_regex().ok()?,
        get_mojo_kv_route_regex_action_first().ok()?,
    ] {
        let Some(captures) = regex.captures(call) else { continue };
        if captures.get(0)?.range() != (0..call.len()) {
            continue;
        }
        let controller = captures.name("controller")?;
        let action = captures.name("action")?;
        if controller.range().contains(&cursor) || action.range().contains(&cursor) {
            let current_package = crate::declaration::current_package_at(ast, offset);
            if !is_mojolicious_app(snapshot, current_package, arrow) {
                return None;
            }
            let app_root = mojolicious_app_root(current_package)?;
            let controller_name = normalize_mojolicious_controller_name(controller.as_str())?;
            let package_name = format!("{app_root}::Controller::{controller_name}");
            return Some((package_name, action.as_str()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn snapshot(source: &str) -> Result<ParsedSnapshot, String> {
        let mut parser = perl_parser::Parser::new(source);
        let root = parser.parse().map_err(|error| format!("{error:?}"))?;
        Ok(ParsedSnapshot::from_parse_result(
            1,
            source,
            Some(Arc::new(root)),
            parser.errors().to_vec(),
        ))
    }

    #[test]
    fn route_suffix_at_excludes_the_builder_and_unrelated_receivers() -> Result<(), String> {
        let source = "$r->query('/search')->to('user#list'); $mailer->to('user#notify');";
        let parsed = snapshot(source)?;
        let root = parsed.ast().ok_or("missing AST")?;
        let action = source.find("list").ok_or("missing action")?;
        let path = source.find("search").ok_or("missing path")?;
        let mail = source.find("notify").ok_or("missing mail recipient")?;
        let start = source.find("->to").ok_or("missing method")?;
        let end = source.find(';').ok_or("missing terminator")?;
        assert_eq!(route_suffix_at(root, action), Some(start..end));
        assert_eq!(&source[start..end], "->to('user#list')");
        assert_eq!(route_suffix_at(root, path), None);
        assert_eq!(route_suffix_at(root, mail), None);
        Ok(())
    }

    #[test]
    fn is_mojolicious_app_requires_one_prior_activation_in_the_same_package() -> Result<(), String>
    {
        let source = "package Demo::App; use Mojo::Base 'Mojolicious'; 1;";
        let parsed = snapshot(source)?;
        assert!(is_mojolicious_app(&parsed, "Demo::App", source.len()));
        assert!(!is_mojolicious_app(&parsed, "Demo::App", 0));
        assert!(!is_mojolicious_app(&parsed, "Other::App", source.len()));
        let missing = ParsedSnapshot::from_parse_result(1, source, None, vec![]);
        assert!(!is_mojolicious_app(&missing, "Demo::App", source.len()));
        let duplicate = format!("{source} use Mojo::Base 'Mojolicious';");
        let parsed_twice = snapshot(&duplicate)?;
        assert!(!is_mojolicious_app(&parsed_twice, "Demo::App", duplicate.len()));
        Ok(())
    }

    #[test]
    fn mojolicious_route_target_selects_only_controller_and_action_operands() -> Result<(), String>
    {
        for target in [
            "'admin-user#show'",
            "controller => 'admin-user', action => 'show'",
            "action => 'show', controller => 'admin-user'",
        ] {
            let source = format!(
                "package Demo::App; use Mojo::Base 'Mojolicious'; $r->get('/path')->to({target});"
            );
            let parsed = snapshot(&source)?;
            for needle in ["admin-user", "show"] {
                let offset = source.find(needle).ok_or("missing operand")?;
                assert_eq!(
                    mojolicious_route_target(&parsed, offset),
                    Some(("Demo::Controller::Admin::User".to_owned(), "show")),
                    "{source} at {needle}"
                );
            }
            for needle in ["path", "->to"] {
                let offset = source.find(needle).ok_or("missing non-operand")?;
                assert_eq!(mojolicious_route_target(&parsed, offset), None);
            }
        }
        let other = "package Demo::App; $r->get('/')->to('admin-user#show');";
        let cursor = other.find("show").ok_or("missing action")?;
        let unrelated = snapshot(other)?;
        assert_eq!(mojolicious_route_target(&unrelated, cursor), None);
        Ok(())
    }

    #[test]
    fn mojolicious_route_target_needs_a_tree_and_a_named_controller() -> Result<(), String> {
        let source =
            "package Demo::App; use Mojo::Base 'Mojolicious'; $r->get('/')->to('user#show');";
        let cursor = source.find("show").ok_or("missing action")?;
        let missing = ParsedSnapshot::from_parse_result(1, source, None, vec![]);
        let parsed = snapshot(source)?;
        assert!(missing.ast().is_none());
        assert!(parsed.ast().is_some());
        assert_eq!(mojolicious_route_target(&missing, cursor), None);
        assert_eq!(
            mojolicious_route_target(&parsed, cursor),
            Some(("Demo::Controller::User".to_owned(), "show"))
        );
        let malformed = source.replace("user#show", "----#show");
        let unnamed = snapshot(&malformed)?;
        assert_eq!(mojolicious_route_target(&unnamed, cursor), None);
        assert_eq!(mojolicious_app_root("  "), None);
        assert_eq!(mojolicious_app_root("Demo::App").as_deref(), Some("Demo"));
        assert_eq!(normalize_mojolicious_controller_name("----"), None);
        assert_eq!(
            normalize_mojolicious_controller_name("admin-user").as_deref(),
            Some("Admin::User")
        );
        Ok(())
    }

    #[test]
    fn route_patterns_reject_incomplete_targets() {
        use perl_tdd_support::must;

        assert!(!must(get_mojo_string_route_regex()).is_match("->to('user#')"));
        assert!(!must(get_mojo_kv_route_regex()).is_match("->to(controller => 'user')"));
        assert!(!must(get_mojo_kv_route_regex_action_first()).is_match("->to(action => 'show')"));
    }

    #[test]
    fn action_first_captures_do_not_reverse_the_operands() -> Result<(), String> {
        let pattern = perl_tdd_support::must(get_mojo_kv_route_regex_action_first());
        let call = "->to(action => 'show', controller => 'user')";
        let captures = pattern.captures(call).ok_or("missing route")?;
        assert_eq!(captures.name("controller").map(|value| value.as_str()), Some("user"));
        assert_eq!(captures.name("action").map(|value| value.as_str()), Some("show"));
        Ok(())
    }
}
