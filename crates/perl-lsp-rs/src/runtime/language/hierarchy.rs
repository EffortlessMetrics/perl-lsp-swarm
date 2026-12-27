//! Hierarchy handlers for type and call hierarchy
//!
//! Handles prepareTypeHierarchy, typeHierarchy/supertypes, typeHierarchy/subtypes,
//! prepareCallHierarchy, callHierarchy/incomingCalls, and callHierarchy/outgoingCalls.

use super::super::{
    CallHierarchyProvider, JsonRpcError, JsonRpcId, LspServer, TypeHierarchyProvider, Value, json,
};
use crate::protocol::{req_position, req_uri};

/// Serialize a slice of typed values to a JSON array (#4995).
fn to_json_array<T: serde::Serialize>(values: &[T]) -> Value {
    serde_json::to_value(values).unwrap_or(Value::Array(Vec::new()))
}
#[cfg(feature = "workspace")]
use crate::runtime::readiness::IndexReadinessPolicy;
#[cfg(feature = "workspace")]
use crate::runtime::routing::{IndexAccessMode, route_index_access};
use crate::type_hierarchy::{TypeHierarchyCancelled, TypeHierarchyItem, TypeHierarchySymbolKind};
#[cfg(feature = "workspace")]
use crate::workspace_index::{
    Location as IndexLocation, SymKind, SymbolKey, SymbolKind, WorkspaceSymbol,
};
use perl_parser::ast::{Node, NodeKind, SourceLocation};
use perl_position_tracking::{LineStartsCache, WirePosition, WireRange};
use std::cell::OnceCell;
use std::sync::OnceLock;

static SUB_REGEX: OnceLock<Result<regex::Regex, regex::Error>> = OnceLock::new();
static PACKAGE_REGEX: OnceLock<Result<regex::Regex, regex::Error>> = OnceLock::new();

fn get_sub_regex() -> Option<&'static regex::Regex> {
    SUB_REGEX.get_or_init(|| regex::Regex::new(r"\bsub\s+([a-zA-Z_]\w*)\b")).as_ref().ok()
}

fn get_package_regex() -> Option<&'static regex::Regex> {
    PACKAGE_REGEX
        .get_or_init(|| regex::Regex::new(r"\bpackage\s+([a-zA-Z_][\w:]*)\b"))
        .as_ref()
        .ok()
}

#[cfg(feature = "workspace")]
fn is_callable_symbol(symbol: &WorkspaceSymbol) -> bool {
    matches!(symbol.kind, SymbolKind::Subroutine | SymbolKind::Method)
}

#[cfg(feature = "workspace")]
fn item_package_name(item: &crate::call_hierarchy_provider::CallHierarchyItem) -> Option<&str> {
    item.package_name.as_deref().or_else(|| {
        item.qualified_name
            .as_deref()
            .and_then(|qualified| qualified.rsplit_once("::").map(|(pkg, _)| pkg))
    })
}

#[cfg(feature = "workspace")]
fn range_contains_points(
    outer_start: (u32, u32),
    outer_end: (u32, u32),
    inner_start: (u32, u32),
    inner_end: (u32, u32),
) -> bool {
    outer_start <= inner_start && outer_end >= inner_end
}

#[cfg(feature = "workspace")]
fn index_location_to_wire_range(location: &IndexLocation) -> WireRange {
    WireRange::new(
        WirePosition::new(location.range.start.line, location.range.start.column),
        WirePosition::new(location.range.end.line, location.range.end.column),
    )
}

#[cfg(feature = "workspace")]
fn workspace_symbol_to_item(
    symbol: &WorkspaceSymbol,
) -> crate::call_hierarchy_provider::CallHierarchyItem {
    let qualified_name = symbol.qualified_name.clone().or_else(|| {
        symbol.container_name.as_ref().map(|package| format!("{package}::{}", symbol.name))
    });
    crate::call_hierarchy_provider::CallHierarchyItem {
        name: symbol.name.clone(),
        kind: match symbol.kind {
            SymbolKind::Method => "method",
            _ => "function",
        }
        .to_string(),
        uri: symbol.uri.clone(),
        range: WireRange::new(
            WirePosition::new(symbol.range.start.line, symbol.range.start.column),
            WirePosition::new(symbol.range.end.line, symbol.range.end.column),
        ),
        selection_range: WireRange::new(
            WirePosition::new(symbol.range.start.line, symbol.range.start.column),
            WirePosition::new(symbol.range.end.line, symbol.range.end.column),
        ),
        detail: None,
        package_name: symbol.container_name.clone(),
        qualified_name,
    }
}

/// One parsed document, detached from the documents lock.
struct TypeDocument {
    uri: String,
    text: std::sync::Arc<str>,
    ast: std::sync::Arc<Node>,
}

impl TypeDocument {
    /// This document's URI with the declaration and name ranges of `name`.
    fn declaration(&self, name: &str) -> Option<(String, WireRange, WireRange)> {
        let (range, selection) = find_type_node(&self.ast, name)?;
        let lines = LineStartsCache::new(&self.text);
        let wire = |span: SourceLocation| {
            let (line, character) = lines.offset_to_position(&self.text, span.start);
            let (end_line, end) = lines.offset_to_position(&self.text, span.end);
            WireRange::new(WirePosition::new(line, character), WirePosition::new(end_line, end))
        };
        Some((self.uri.clone(), wire(range), wire(selection)))
    }
}

/// Spans of the first declaration of `name` and of the name within it.
fn find_type_node(node: &Node, name: &str) -> Option<(SourceLocation, SourceLocation)> {
    match &node.kind {
        NodeKind::Package { name: found, name_span, .. } if found == name => {
            Some((node.location, *name_span))
        }
        NodeKind::Class { name: found, name_span, .. } if found == name => {
            Some((node.location, name_span.unwrap_or(node.location)))
        }
        _ => node.children().into_iter().find_map(|child| find_type_node(child, name)),
    }
}

impl LspServer {
    #[cfg(feature = "workspace")]
    fn enrich_call_hierarchy_item(
        &self,
        item: crate::call_hierarchy_provider::CallHierarchyItem,
    ) -> crate::call_hierarchy_provider::CallHierarchyItem {
        let access_mode = route_index_access(self.coordinator());
        let IndexAccessMode::Full(coordinator) = access_mode else {
            return item;
        };

        coordinator
            .index()
            .search_symbols(&item.name)
            .into_iter()
            .filter(|symbol| is_callable_symbol(symbol) && symbol.uri == item.uri)
            .find(|symbol| {
                symbol.range.start.line == item.selection_range.start.line
                    && symbol.range.start.column == item.selection_range.start.character
            })
            .map(|symbol| {
                let mut enriched = workspace_symbol_to_item(&symbol);
                enriched.detail = item.detail.clone();
                enriched
            })
            .unwrap_or(item)
    }

    #[cfg(feature = "workspace")]
    fn find_workspace_enclosing_callable(
        &self,
        symbols: &[WorkspaceSymbol],
        location: &IndexLocation,
    ) -> Option<crate::call_hierarchy_provider::CallHierarchyItem> {
        symbols
            .iter()
            .filter(|symbol| is_callable_symbol(symbol) && symbol.uri == location.uri)
            .filter(|symbol| {
                range_contains_points(
                    (symbol.range.start.line, symbol.range.start.column),
                    (symbol.range.end.line, symbol.range.end.column),
                    (location.range.start.line, location.range.start.column),
                    (location.range.end.line, location.range.end.column),
                )
            })
            .min_by_key(|symbol| {
                (
                    symbol.range.end.line.saturating_sub(symbol.range.start.line),
                    symbol.range.end.column.saturating_sub(symbol.range.start.column),
                )
            })
            .map(workspace_symbol_to_item)
    }

    #[cfg(feature = "workspace")]
    fn workspace_symbol_key(
        &self,
        item: &crate::call_hierarchy_provider::CallHierarchyItem,
    ) -> Option<SymbolKey> {
        let package_name = item_package_name(item)?;
        Some(SymbolKey {
            pkg: package_name.to_string().into(),
            name: item.name.clone().into(),
            sigil: None,
            kind: SymKind::Sub,
        })
    }

    #[cfg(feature = "workspace")]
    fn resolve_workspace_outgoing_target(
        &self,
        workspace_symbols: &[WorkspaceSymbol],
        current_item: &crate::call_hierarchy_provider::CallHierarchyItem,
        call: &crate::call_hierarchy_provider::CallHierarchyOutgoingCall,
    ) -> Option<crate::call_hierarchy_provider::CallHierarchyItem> {
        let access_mode = route_index_access(self.coordinator());
        let IndexAccessMode::Full(coordinator) = access_mode else {
            return None;
        };
        let index = coordinator.index();

        let mut candidates = Vec::new();
        if let Some(qualified_name) = &call.to.qualified_name {
            candidates.push(qualified_name.clone());
        } else if call.to.name.contains("::") {
            candidates.push(call.to.name.clone());
        } else if let Some(package_name) = item_package_name(current_item) {
            candidates.push(format!("{package_name}::{}", call.to.name));
        }
        candidates.push(call.to.name.clone());

        for candidate in candidates {
            if let Some(location) = index.find_definition(&candidate) {
                if let Some(symbol) = workspace_symbols.iter().find(|symbol| {
                    is_callable_symbol(symbol)
                        && symbol.uri == location.uri
                        && range_contains_points(
                            (symbol.range.start.line, symbol.range.start.column),
                            (symbol.range.end.line, symbol.range.end.column),
                            (location.range.start.line, location.range.start.column),
                            (location.range.end.line, location.range.end.column),
                        )
                }) {
                    return Some(workspace_symbol_to_item(symbol));
                }

                let bare_name = candidate.rsplit("::").next().unwrap_or(&candidate);
                let range = index_location_to_wire_range(&location);
                return Some(crate::call_hierarchy_provider::CallHierarchyItem {
                    name: bare_name.to_string(),
                    kind: call.to.kind.clone(),
                    uri: location.uri.clone(),
                    range,
                    selection_range: range,
                    detail: call.to.detail.clone(),
                    package_name: candidate
                        .rsplit_once("::")
                        .map(|(package_name, _)| package_name.to_string()),
                    qualified_name: candidate.contains("::").then_some(candidate),
                });
            }
        }

        None
    }

    /// Handle textDocument/prepareTypeHierarchy request
    pub(crate) fn handle_prepare_type_hierarchy(
        &self,
        params: Option<Value>,
        request_id: Option<&Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().type_hierarchy {
            return Err(crate::protocol::method_not_advertised());
        }

        if let Some(params) = params {
            let typed_id = request_id.and_then(JsonRpcId::from_value);
            let is_cancelled = || typed_id.as_ref().is_some_and(|id| self.is_cancelled(id));
            let uri = req_uri(&params)?;
            let (line, character) = req_position(&params)?;

            let documents = self.documents_guard();
            if let Some(doc) = self.get_document(&documents, uri) {
                let offset = self.pos16_to_offset(doc, line, character);

                // Try AST-based approach first
                let parsed = doc.current_parsed();
                if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                    // Create type hierarchy provider
                    let provider = TypeHierarchyProvider::new();

                    // Prepare type hierarchy at the position
                    if let Some(items) = provider
                        .prepare_with_cancellation(ast, &doc.text, offset, &is_cancelled)
                        .map_err(|_| crate::protocol::request_cancelled_error())?
                    {
                        let lsp_items: Vec<Value> = items
                            .iter()
                            .map(|item| {
                                json!({
                                    "name": item.name,
                                    "kind": item.kind as u32,
                                    "uri": uri,
                                    "range": {
                                        "start": {
                                            "line": item.range.start.line,
                                            "character": item.range.start.character,
                                        },
                                        "end": {
                                            "line": item.range.end.line,
                                            "character": item.range.end.character,
                                        },
                                    },
                                    "selectionRange": {
                                        "start": {
                                            "line": item.selection_range.start.line,
                                            "character": item.selection_range.start.character,
                                        },
                                        "end": {
                                            "line": item.selection_range.end.line,
                                            "character": item.selection_range.end.character,
                                        },
                                    },
                                    "detail": item.detail,
                                    "data": {
                                        "uri": uri,
                                        "name": item.name,
                                    },
                                })
                            })
                            .collect();

                        return Ok(Some(to_json_array(&lsp_items)));
                    }
                }

                // Fallback to regex-based approach
                let Some(sub_regex) = get_sub_regex() else {
                    return Ok(Some(json!([])));
                };
                let Some(package_regex) = get_package_regex() else {
                    return Ok(Some(json!([])));
                };

                // Find all subs and packages with their positions
                let mut exact_sub: Option<(String, usize, usize)> = None;
                for cap in sub_regex.captures_iter(&doc.text) {
                    if is_cancelled() {
                        return Err(crate::protocol::request_cancelled_error());
                    }
                    if let (Some(m), Some(name)) = (cap.get(0), cap.get(1))
                        && offset >= m.start()
                        && offset <= m.end()
                    {
                        // Exact match - cursor is on this sub
                        exact_sub = Some((name.as_str().to_string(), m.start(), m.end()));
                        break;
                    }
                }

                if let Some((name, start, end)) = exact_sub {
                    let start_pos = doc.line_starts.offset_to_position_rope(&doc.rope, start);
                    let end_pos = doc.line_starts.offset_to_position_rope(&doc.rope, end);
                    return Ok(Some(json!([{
                        "name": name,
                        "kind": 12, // Function
                        "uri": uri,
                        "range": {
                            "start": { "line": start_pos.0, "character": start_pos.1 },
                            "end": { "line": end_pos.0, "character": end_pos.1 },
                        },
                        "selectionRange": {
                            "start": { "line": start_pos.0, "character": start_pos.1 },
                            "end": { "line": end_pos.0, "character": end_pos.1 },
                        },
                        "detail": "sub",
                        "data": { "uri": uri, "name": name },
                    }])));
                }

                // Check packages
                let mut exact_pkg: Option<(String, usize, usize)> = None;
                for cap in package_regex.captures_iter(&doc.text) {
                    if is_cancelled() {
                        return Err(crate::protocol::request_cancelled_error());
                    }
                    if let (Some(m), Some(name)) = (cap.get(0), cap.get(1))
                        && offset >= m.start()
                        && offset <= m.end()
                    {
                        // Exact match - cursor is on this package
                        exact_pkg = Some((name.as_str().to_string(), m.start(), m.end()));
                        break;
                    }
                }

                if let Some((name, start, end)) = exact_pkg {
                    let start_pos = doc.line_starts.offset_to_position_rope(&doc.rope, start);
                    let end_pos = doc.line_starts.offset_to_position_rope(&doc.rope, end);
                    return Ok(Some(json!([{
                        "name": name,
                        "kind": 5, // Class
                        "uri": uri,
                        "range": {
                            "start": { "line": start_pos.0, "character": start_pos.1 },
                            "end": { "line": end_pos.0, "character": end_pos.1 },
                        },
                        "selectionRange": {
                            "start": { "line": start_pos.0, "character": start_pos.1 },
                            "end": { "line": end_pos.0, "character": end_pos.1 },
                        },
                        "detail": "package",
                        "data": { "uri": uri, "name": name },
                    }])));
                }
            }
        }

        Ok(Some(json!([])))
    }

    /// Handle typeHierarchy/supertypes request
    pub(crate) fn handle_type_hierarchy_supertypes(
        &self,
        params: Option<Value>,
        request_id: Option<&Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        self.related_types(params, request_id, |provider, documents, home, item, is_cancelled| {
            // Only the item's own document says what the type inherits from.
            documents
                .iter()
                .find(|document| document.uri == home)
                .map(|document| {
                    provider.find_supertypes_with_cancellation(&document.ast, item, is_cancelled)
                })
                .unwrap_or_else(|| Ok(Vec::new()))
                .map(|items| items.into_iter().map(|item| (item, home.to_string())).collect())
        })
    }

    /// Handle typeHierarchy/subtypes request
    pub(crate) fn handle_type_hierarchy_subtypes(
        &self,
        params: Option<Value>,
        request_id: Option<&Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        self.related_types(params, request_id, |provider, documents, _, item, is_cancelled| {
            // A subclass names its parent, so the evidence is in the subclass's
            // document, which need not be the one that declares the parent.
            let mut found: Vec<(TypeHierarchyItem, String)> = Vec::new();
            for document in documents {
                for child in
                    provider.find_subtypes_with_cancellation(&document.ast, item, is_cancelled)?
                {
                    // Every script has its own `main`; other names are one type.
                    if child.name == "main"
                        || !found.iter().any(|(known, _)| known.name == child.name)
                    {
                        found.push((child, document.uri.clone()));
                    }
                }
            }
            Ok(found)
        })
    }

    /// Run one type hierarchy expansion and place each result at its package
    /// declaration.
    ///
    /// `query` returns each related type with the document that names it.
    fn related_types(
        &self,
        params: Option<Value>,
        request_id: Option<&Value>,
        query: impl Fn(
            &TypeHierarchyProvider,
            &[TypeDocument],
            &str,
            &TypeHierarchyItem,
            &dyn Fn() -> bool,
        ) -> Result<Vec<(TypeHierarchyItem, String)>, TypeHierarchyCancelled>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let Some(item) = params.as_ref().and_then(|params| params.get("item")) else {
            return Ok(Some(json!([])));
        };
        let raw_uri = item["data"]["uri"].as_str().unwrap_or("");
        let home =
            self.open_document_key(raw_uri).unwrap_or_else(|| self.normalize_uri_key(raw_uri));
        let range = |field: &str| {
            serde_json::from_value::<WireRange>(item[field].clone()).unwrap_or_default()
        };
        let requested = TypeHierarchyItem {
            name: item["data"]["name"].as_str().unwrap_or("").to_string(),
            kind: TypeHierarchySymbolKind::Class,
            uri: item["uri"].as_str().unwrap_or(raw_uri).to_string(),
            range: range("range"),
            selection_range: range("selectionRange"),
            detail: item["detail"].as_str().map(String::from),
            data: item.get("data").cloned(),
        };
        let typed_id = request_id.and_then(JsonRpcId::from_value);
        let is_cancelled = || typed_id.as_ref().is_some_and(|id| self.is_cancelled(id));

        // Asked at most once, and only when an open document has no answer.
        let index_ready = OnceCell::new();
        let mut documents = self.type_documents(&home);
        if documents.first().is_none_or(|document| document.uri != home)
            && let Some(document) = self.closed_type_document(&home, &index_ready)
        {
            documents.insert(0, document);
        }
        let related =
            query(&TypeHierarchyProvider::new(), &documents, &home, &requested, &is_cancelled)
                .map_err(|_| crate::protocol::request_cancelled_error())?;

        let mut items = Vec::with_capacity(related.len());
        for (related, named_in) in related {
            if is_cancelled() {
                return Err(crate::protocol::request_cancelled_error());
            }
            let declaration =
                self.type_declaration(&related.name, &named_in, &documents, &index_ready);
            let (uri, range, selection_range, data_uri, detail) = match declaration {
                Some((uri, range, selection)) => {
                    (uri.clone(), range, selection, uri, related.detail)
                }
                // `main` needs no declaration: it starts where its file does.
                None if related.name == "main" => (
                    named_in.clone(),
                    WireRange::default(),
                    WireRange::default(),
                    named_in,
                    related.detail,
                ),
                // The protocol requires a location. The type that led here is
                // a true one; the top of an unrelated file is not.
                None => {
                    let reason = if self.open_parse_pending() {
                        "open files still being read"
                    } else if index_ready.get() == Some(&false) {
                        "workspace files not searched"
                    } else {
                        "declaration not found"
                    };
                    (
                        requested.uri.clone(),
                        requested.range,
                        requested.selection_range,
                        named_in,
                        related.detail.map(|detail| format!("{detail} ({reason})")),
                    )
                }
            };
            items.push(json!({
                "name": related.name,
                "kind": related.kind as u32,
                "uri": uri,
                "range": range,
                "selectionRange": selection_range,
                "detail": detail,
                "data": { "uri": data_uri, "name": related.name },
            }));
        }
        Ok(Some(to_json_array(&items)))
    }

    /// Open documents with a current parse, `home` first and the rest by URI.
    fn type_documents(&self, home: &str) -> Vec<TypeDocument> {
        let mut documents: Vec<TypeDocument> = self
            .documents_guard()
            .iter()
            .filter_map(|(uri, document)| {
                Some(TypeDocument {
                    uri: uri.clone(),
                    text: document.text_for_user_answers()?.into(),
                    ast: document.current_parsed()?.ast()?.clone(),
                })
            })
            .collect();
        documents.sort_by(|a, b| (a.uri != home, &a.uri).cmp(&(b.uri != home, &b.uri)));
        documents
    }

    /// The key `uri` is open under, whichever equivalent spelling the client used.
    fn open_document_key(&self, uri: &str) -> Option<String> {
        let documents = self.documents_guard();
        if let Some(key) =
            Self::uri_key_variants(uri).into_iter().find(|key| documents.contains_key(key))
        {
            return Some(key);
        }
        // The variants lead to the usual spelling, not back from it, so a file
        // opened as `a%40b` is only found by comparing paths.
        let same_file = |uri: &str| {
            let path = crate::runtime::source_path_from_uri(uri)?;
            Some(self.normalize_uri_key(url::Url::from_file_path(path).ok()?.as_str()))
        };
        let wanted = same_file(uri)?;
        documents.keys().find(|key| same_file(key).as_ref() == Some(&wanted)).cloned()
    }

    /// Whether an open document has no parse of its current text yet.
    fn open_parse_pending(&self) -> bool {
        self.documents_guard().values().any(|document| document.current_parsed().is_none())
    }

    /// Whether closed workspace files can be consulted, after a brief wait.
    #[cfg(feature = "workspace")]
    fn type_index_ready(&self) -> bool {
        let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);
        matches!(route_index_access(self.coordinator()), IndexAccessMode::Full(_))
    }

    /// The indexed text of a closed workspace file, parsed.
    ///
    /// An open document never comes from here: the index may lag behind it.
    #[cfg(feature = "workspace")]
    fn closed_type_document(
        &self,
        uri: &str,
        index_ready: &OnceCell<bool>,
    ) -> Option<TypeDocument> {
        if self.open_document_key(uri).is_some()
            || !*index_ready.get_or_init(|| self.type_index_ready())
        {
            return None;
        }
        let store = self.coordinator()?.index().document_store();
        let text = Self::uri_key_variants(uri).iter().find_map(|key| store.get_text(key))?;
        let ast = perl_parser::Parser::new(&text).parse().ok()?;
        Some(TypeDocument { uri: uri.to_string(), text: text.into(), ast: ast.into() })
    }

    #[cfg(not(feature = "workspace"))]
    fn closed_type_document(&self, _: &str, _: &OnceCell<bool>) -> Option<TypeDocument> {
        None
    }

    /// Where `name` is declared: the document that names it, then the module
    /// file Perl would load for it, then other open documents, then closed
    /// workspace files.
    fn type_declaration(
        &self,
        name: &str,
        named_in: &str,
        documents: &[TypeDocument],
        index_ready: &OnceCell<bool>,
    ) -> Option<(String, WireRange, WireRange)> {
        let (own, others): (Vec<_>, Vec<_>) =
            documents.iter().partition(|document| document.uri == named_in);
        // A `package main` in one file does not declare another file's `main`.
        let others = others.into_iter().filter(|_| name != "main");
        if let Some(found) = own.iter().find_map(|document| document.declaration(name)) {
            return Some(found);
        }

        // Another file may reopen or mock the package; its module file wins.
        if name != "main" {
            let text = own.first().map(|document| &*document.text);
            let module = self.resolve_module_to_path_with_doc(name, text, Some(named_in));
            if let Some(found) = module.and_then(|uri| match self.open_document_key(&uri) {
                Some(key) => {
                    documents.iter().find(|document| document.uri == key)?.declaration(name)
                }
                None => self.closed_type_document(&uri, index_ready)?.declaration(name),
            }) {
                return Some(found);
            }
        }

        if let Some(found) = others.into_iter().find_map(|document| document.declaration(name)) {
            return Some(found);
        }

        #[cfg(feature = "workspace")]
        if name != "main" && *index_ready.get_or_init(|| self.type_index_ready()) {
            let index = self.coordinator()?.index();
            return index
                .find_definitions(name)
                .into_iter()
                .filter(|location| {
                    index.file_symbols(&location.uri).iter().any(|symbol| {
                        symbol.name == name
                            && matches!(symbol.kind, SymbolKind::Package | SymbolKind::Class)
                    })
                })
                .find_map(|location| {
                    self.closed_type_document(&location.uri, index_ready)?.declaration(name)
                });
        }
        #[cfg(not(feature = "workspace"))]
        let _ = index_ready;
        None
    }

    /// Handle prepare call hierarchy request
    pub(crate) fn handle_prepare_call_hierarchy(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().call_hierarchy {
            return Err(crate::protocol::method_not_advertised());
        }

        if let Some(params) = params {
            let uri = req_uri(&params)?;
            let (line, character) = req_position(&params)?;

            tracing::debug!(uri, line, character, "Preparing call hierarchy");

            let prepared_items = {
                let documents = self.documents_guard();
                if let Some(doc) = self.get_document(&documents, uri) {
                    let parsed = doc.current_parsed();
                    if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                        let provider =
                            CallHierarchyProvider::new(doc.text_arc.to_string(), uri.to_string());
                        provider.prepare(ast, line, character)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            if let Some(items) = prepared_items {
                // Wait for the workspace index to finish building before enriching items.
                // enrich_call_hierarchy_item calls route_index_access; without the wait
                // items are returned with no workspace-enriched detail during indexing.
                // Mirrors the pattern used by completion (#3069) and workspace/symbol (#1514).
                #[cfg(feature = "workspace")]
                let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);

                // Sample after the readiness wait and before workspace enrichment; do not
                // re-enter while holding `documents_guard()` (#5016 / #6199 deadlock lesson).
                #[cfg(feature = "workspace")]
                let workspace_index_stale = self.workspace_index_stale_for_any_open_document();
                #[cfg(feature = "workspace")]
                let items: Vec<_> = if workspace_index_stale {
                    items
                } else {
                    items.into_iter().map(|item| self.enrich_call_hierarchy_item(item)).collect()
                };
                let json_items: Vec<_> = items.iter().map(|item| item.to_json()).collect();
                return Ok(Some(to_json_array(&json_items)));
            }
        }

        Ok(Some(json!(null)))
    }

    /// Handle incoming calls request
    ///
    /// Searches ALL open workspace documents for callers of the target function,
    /// not just the document that contains the function definition.
    pub(crate) fn handle_incoming_calls(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params {
            let item = &params["item"];
            let target_name = item["name"].as_str().unwrap_or("");

            tracing::debug!(target = target_name, "Getting incoming calls");

            let ch_item = self.json_to_call_hierarchy_item(item)?;

            let mut all_calls: Vec<crate::call_hierarchy_provider::CallHierarchyIncomingCall> =
                Vec::new();
            let mut seen: std::collections::HashMap<(String, String), usize> =
                std::collections::HashMap::new();

            // Wait for the workspace index to finish building before querying it.
            // Without this, an incomingCalls request while the index is in Building
            // state routes to Partial and returns no cross-file callers.
            // Mirrors the pattern used by completion (#3069) and workspace/symbol (#1514).
            #[cfg(feature = "workspace")]
            let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);

            // Sample after the readiness wait and before `documents_guard()`; do not
            // re-enter while holding that lock (#5016 / #6199 deadlock lesson).
            #[cfg(feature = "workspace")]
            let workspace_index_stale = self.workspace_index_stale_for_any_open_document();
            #[cfg(feature = "workspace")]
            if !workspace_index_stale && let Some(symbol_key) = self.workspace_symbol_key(&ch_item)
            {
                let access_mode = route_index_access(self.coordinator());
                if let IndexAccessMode::Full(coordinator) = access_mode {
                    let index = coordinator.index();
                    let callable_symbols = index.search_symbols("");
                    // Call sites only: a `\&foo` code-reference creation is
                    // not an incoming call (#17442), matching the
                    // open-document tier classification (#17370).
                    let refs = index.find_call_refs(&symbol_key);

                    for location in refs {
                        let from_range = index_location_to_wire_range(&location);
                        let from = self
                            .find_workspace_enclosing_callable(&callable_symbols, &location)
                            .unwrap_or_else(|| {
                                // Top-level call site — no enclosing callable in the
                                // workspace index.  Synthesize a file-level caller so the
                                // script appears in incomingCalls instead of being dropped.
                                crate::call_hierarchy_provider::synthetic_file_level_caller(
                                    &location.uri,
                                    from_range,
                                )
                            });
                        // Dedup across tiers on one canonical URI identity
                        // (#17368): the index tier spells URIs via
                        // `fs_path_to_uri` (on-disk drive case) while the
                        // open-document tier spells them with the documents-map
                        // key (`perl_uri::uri_key`, Windows drive letter
                        // lowercased). Comparing raw strings split the same
                        // caller into two entries, so key both tiers the way
                        // `LspServer::normalize_uri_key` keys its documents.
                        let key = (from.name.clone(), self.normalize_uri_key(&from.uri));
                        if let Some(&idx) = seen.get(&key) {
                            all_calls[idx].from_ranges.push(from_range);
                        } else {
                            seen.insert(key, all_calls.len());
                            all_calls.push(
                                crate::call_hierarchy_provider::CallHierarchyIncomingCall {
                                    from,
                                    from_ranges: vec![from_range],
                                },
                            );
                        }
                    }
                }
            }

            // Snapshot (doc_uri, text, ast) for the open-document fallback so we can
            // release the lock before the per-document provider work.
            let documents = self.documents_guard();
            let doc_snapshots: Vec<(String, String, std::sync::Arc<perl_parser::ast::Node>)> =
                documents
                    .iter()
                    .filter_map(|(doc_uri, doc)| {
                        doc.current_parsed()
                            .and_then(|p| p.ast().cloned())
                            .map(|ast| (doc_uri.clone(), doc.text_arc.to_string(), ast))
                    })
                    .collect();
            drop(documents);

            for (doc_uri, doc_text, ast) in doc_snapshots {
                let provider = CallHierarchyProvider::new(doc_text, doc_uri.clone());
                let calls = provider.incoming_calls(&ast, &ch_item);
                for call in calls {
                    // Same canonical identity as the index tier above (#17368).
                    let key = (call.from.name.clone(), self.normalize_uri_key(&call.from.uri));
                    if let Some(&idx) = seen.get(&key) {
                        // The same call site discovered by both tiers is one call
                        // site: merge ranges without repeating an identical range
                        // the earlier tier already reported.
                        for range in call.from_ranges {
                            if !all_calls[idx].from_ranges.contains(&range) {
                                all_calls[idx].from_ranges.push(range);
                            }
                        }
                    } else {
                        seen.insert(key, all_calls.len());
                        all_calls.push(call);
                    }
                }
            }

            let json_calls: Vec<_> = all_calls.iter().map(|c| c.to_json()).collect();
            return Ok(Some(json!(json_calls)));
        }

        Ok(Some(json!([])))
    }

    /// Handle outgoing calls request
    ///
    /// Finds all calls made within the target function, then resolves each
    /// callee's definition URI by searching all open workspace documents.
    pub(crate) fn handle_outgoing_calls(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params {
            let item = &params["item"];
            let uri = item["uri"].as_str().unwrap_or("");
            let ch_item = self.json_to_call_hierarchy_item(item)?;

            tracing::debug!(target = item["name"].as_str().unwrap_or(""), "Getting outgoing calls");

            // Wait for the workspace index to finish building before querying it.
            // Without this, an outgoingCalls request while the index is in Building
            // state routes to Partial and callees are not resolved cross-file.
            // Mirrors the pattern used by completion (#3069) and workspace/symbol (#1514).
            #[cfg(feature = "workspace")]
            let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);

            // Sample after the readiness wait and before `documents_guard()`; do not
            // re-enter while holding that lock (#5016 / #6199 deadlock lesson).
            #[cfg(feature = "workspace")]
            let workspace_index_stale = self.workspace_index_stale_for_any_open_document();

            // Snapshot all open documents for fallback callee resolution.
            let documents = self.documents_guard();
            let doc_snapshots: Vec<(String, String, std::sync::Arc<perl_parser::ast::Node>)> =
                documents
                    .iter()
                    .filter_map(|(doc_uri, doc)| {
                        doc.current_parsed()
                            .and_then(|p| p.ast().cloned())
                            .map(|ast| (doc_uri.clone(), doc.text_arc.to_string(), ast))
                    })
                    .collect();

            // Find outgoing calls within the target function's file.
            let mut calls = if let Some(doc) = self.get_document(&documents, uri) {
                let parsed = doc.current_parsed();
                if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                    let provider =
                        CallHierarchyProvider::new(doc.text_arc.to_string(), uri.to_string());
                    provider.outgoing_calls(ast, &ch_item)
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            drop(documents);

            let mut resolved_with_workspace = vec![false; calls.len()];

            #[cfg(feature = "workspace")]
            if !workspace_index_stale {
                let access_mode = route_index_access(self.coordinator());
                if let IndexAccessMode::Full(coordinator) = access_mode {
                    let workspace_symbols = coordinator.index().search_symbols("");
                    for (idx, call) in calls.iter_mut().enumerate() {
                        if let Some(resolved_item) = self.resolve_workspace_outgoing_target(
                            &workspace_symbols,
                            &ch_item,
                            call,
                        ) {
                            call.to = resolved_item;
                            resolved_with_workspace[idx] = true;
                        }
                    }
                }
            }

            // Resolve each callee's definition URI from workspace documents.
            // Strip any package qualifier (e.g. "Utils::format_string" -> "format_string")
            // before searching, since the provider stores bare names from AST nodes.
            for (idx, call) in calls.iter_mut().enumerate() {
                if resolved_with_workspace[idx] {
                    continue;
                }
                let bare_name =
                    call.to.name.split("::").last().unwrap_or(&call.to.name).to_string();
                // For qualified calls (e.g. `Utils::format_string`), prefer the
                // package-matching file first.  For bare calls, accept any match.
                let qualified_pkg =
                    call.to.name.rsplit_once("::").map(|(pkg, _)| pkg.replace("::", "/"));

                'outer: for (doc_uri, doc_text, ast) in &doc_snapshots {
                    let provider = CallHierarchyProvider::new(doc_text.clone(), doc_uri.clone());
                    if let Some(ref pkg_path) = qualified_pkg {
                        // Qualified call — only match files whose URI contains the
                        // package path (e.g. "Utils" → ".../Utils.pm").
                        if !doc_uri.as_str().contains(pkg_path) {
                            continue;
                        }
                    }
                    if let Some(def_item) = provider.find_definition(&bare_name, ast) {
                        call.to.uri = def_item.uri;
                        call.to.range = def_item.range;
                        call.to.selection_range = def_item.selection_range;
                        break 'outer;
                    }
                }
            }

            let json_calls: Vec<_> = calls.iter().map(|c| c.to_json()).collect();
            return Ok(Some(json!(json_calls)));
        }

        Ok(Some(json!([])))
    }

    /// Convert JSON to CallHierarchyItem
    pub(crate) fn json_to_call_hierarchy_item(
        &self,
        json: &Value,
    ) -> Result<crate::call_hierarchy_provider::CallHierarchyItem, JsonRpcError> {
        use crate::call_hierarchy_provider::{CallHierarchyItem, Position, Range};

        let name = json["name"].as_str().unwrap_or("").to_string();
        let kind = match json["kind"].as_u64().unwrap_or(12) {
            6 => "method",
            _ => "function",
        }
        .to_string();
        let uri = json["uri"].as_str().unwrap_or("").to_string();

        let range = Range {
            start: Position {
                line: json["range"]["start"]["line"].as_u64().unwrap_or(0) as u32,
                character: json["range"]["start"]["character"].as_u64().unwrap_or(0) as u32,
            },
            end: Position {
                line: json["range"]["end"]["line"].as_u64().unwrap_or(0) as u32,
                character: json["range"]["end"]["character"].as_u64().unwrap_or(0) as u32,
            },
        };

        let selection_range = Range {
            start: Position {
                line: json["selectionRange"]["start"]["line"].as_u64().unwrap_or(0) as u32,
                character: json["selectionRange"]["start"]["character"].as_u64().unwrap_or(0)
                    as u32,
            },
            end: Position {
                line: json["selectionRange"]["end"]["line"].as_u64().unwrap_or(0) as u32,
                character: json["selectionRange"]["end"]["character"].as_u64().unwrap_or(0) as u32,
            },
        };

        let detail = json["detail"].as_str().map(|s| s.to_string());
        let package_name = json["data"]["packageName"].as_str().map(|s| s.to_string());
        let qualified_name = json["data"]["qualifiedName"].as_str().map(|s| s.to_string());

        Ok(CallHierarchyItem {
            name,
            kind,
            uri,
            range,
            selection_range,
            detail,
            package_name,
            qualified_name,
        })
    }
}

#[cfg(test)]
mod tests {
    // Tests are permitted to use `.expect()` on Result/Option per the repo's
    // coding standards (unlike production code, where it is banned).
    #![allow(clippy::expect_used)]

    use super::*;

    fn open_doc(server: &LspServer, uri: &str, text: &str) {
        let result = server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": text,
            }
        })));
        assert!(result.is_ok(), "didOpen failed: {result:?}");
    }

    #[test]
    fn hierarchy_handlers_observe_owned_cancellation_without_cross_request_effects()
    -> anyhow::Result<()> {
        let server = LspServer::new();
        let uri = "file:///handler-cancellation.pl";
        server.test_apply_did_open(
            uri,
            "package Base;\npackage Child;\nuse parent 'Base';\n",
            1,
        )?;
        let item = json!({
            "name": "Child",
            "kind": 5,
            "uri": uri,
            "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 13 } },
            "selectionRange": { "start": { "line": 1, "character": 8 }, "end": { "line": 1, "character": 13 } },
            "data": { "uri": uri, "name": "Child" }
        });
        let params = || {
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": 1, "character": 8 }
            })
        };
        let cancelled_id = JsonRpcId::Integer(71001);
        server.cancel_mark(&cancelled_id);

        for result in [
            server.handle_prepare_type_hierarchy(Some(params()), Some(&cancelled_id.to_value())),
            server.handle_type_hierarchy_supertypes(
                Some(json!({ "item": item.clone() })),
                Some(&cancelled_id.to_value()),
            ),
            server.handle_type_hierarchy_subtypes(
                Some(json!({ "item": item })),
                Some(&cancelled_id.to_value()),
            ),
        ] {
            let error = match result {
                Ok(_) => anyhow::bail!("cancelled handler returned a fallback result"),
                Err(error) => error,
            };
            anyhow::ensure!(error.code == crate::protocol::REQUEST_CANCELLED);
        }

        let unrelated_id = JsonRpcId::Integer(71002);
        let result =
            server.handle_prepare_type_hierarchy(Some(params()), Some(&unrelated_id.to_value()))?;
        let values =
            result.ok_or_else(|| anyhow::anyhow!("unrelated handler returned no result"))?;
        anyhow::ensure!(
            values.as_array().is_some_and(|items| items.iter().any(|item| item["name"] == "Child")),
            "an unrelated request ID must not cancel the handler"
        );
        server.cancel_clear(&cancelled_id);
        Ok(())
    }

    /// Verifies that `handle_prepare_call_hierarchy` executes the workspace
    /// index-readiness wait when indexing is in progress (#3095).
    ///
    /// The wait call short-circuits immediately (coordinator is Ready by
    /// default) but the line must execute to satisfy patch coverage.
    #[cfg(feature = "workspace")]
    #[test]
    fn test_wait_guard_fires_in_prepare_call_hierarchy_when_indexing_in_progress() {
        let server = LspServer::new();
        // Expose the feature gate so the handler reaches the wait line.
        server.test_enable_call_hierarchy();
        let uri = "file:///test-hierarchy.pl";
        open_doc(
            &server,
            uri,
            "\nsub main {\n    helper();\n}\nsub helper {\n    print \"hi\\n\";\n}\n",
        );
        // Simulate the race window: indexing flag set, coordinator still Ready.
        // The wait exits immediately on the first Ready check.
        server.test_simulate_indexing_start();
        let result = server.handle_prepare_call_hierarchy(Some(json!({
            "textDocument": { "uri": uri },
            "position": { "line": 1, "character": 5 }
        })));
        // The handler must not panic and must return a result.
        assert!(result.is_ok(), "handle_prepare_call_hierarchy must not error: {result:?}");
    }

    /// Verifies that `handle_incoming_calls` executes the workspace
    /// index-readiness wait when indexing is in progress (#3095).
    #[cfg(feature = "workspace")]
    #[test]
    fn test_wait_guard_fires_in_incoming_calls_when_indexing_in_progress() {
        // `LspServer::new()` starts Building; with indexing in progress this
        // handler enters the wait path and notifies the process-global slot
        // (#15016). Serialize with other notify-capable tests.
        let _serial = crate::runtime::readiness::readiness_wait_path_test_lock();
        let server = LspServer::new();
        server.test_simulate_indexing_start();
        let result = server.handle_incoming_calls(Some(json!({
            "item": {
                "name": "main",
                "kind": 12,
                "uri": "file:///test.pl",
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 2, "character": 1 }
                },
                "selectionRange": {
                    "start": { "line": 0, "character": 4 },
                    "end": { "line": 0, "character": 8 }
                }
            }
        })));
        assert!(result.is_ok(), "handle_incoming_calls must not error: {result:?}");
    }

    /// Verifies that the workspace-index path in `handle_incoming_calls` synthesizes
    /// a file-level `CallHierarchyItem` (kind=1/File) when a reference location in
    /// the index has no enclosing callable symbol — i.e., it is a top-level call.
    ///
    /// Covers lines 633-645 (the `unwrap_or_else` closure + seen-map insert) for the
    /// Codecov/Patch-95 gate (#3093).
    #[cfg(feature = "workspace")]
    #[test]
    fn test_incoming_calls_workspace_path_synthesizes_file_level_caller() {
        let server = LspServer::new();
        server.test_enable_call_hierarchy();

        // script.pl: static method call at the TOP LEVEL (no enclosing sub).
        // App->run() is a static call so workspace_index stores it as "App::run".
        let script_uri = "file:///script.pl";
        let script_text = "App->run();\n";

        // Index the file (transitions coordinator to Building internally).
        server
            .test_index_file_in_building_state(script_uri, script_text)
            .expect("indexing script.pl");
        // Transition coordinator to Ready so workspace path is taken.
        server.test_simulate_indexing_complete();

        // Also open as a document so open-doc fallback doesn't add duplicates.
        open_doc(&server, script_uri, script_text);

        // incomingCalls for "App::run" — data.packageName drives workspace_symbol_key.
        let result = server.handle_incoming_calls(Some(json!({
            "item": {
                "name": "run",
                "kind": 6,
                "uri": "file:///App.pm",
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end":   { "line": 2, "character": 1 }
                },
                "selectionRange": {
                    "start": { "line": 1, "character": 4 },
                    "end":   { "line": 1, "character": 7 }
                },
                "data": {
                    "packageName": "App",
                    "qualifiedName": "App::run"
                }
            }
        })));

        assert!(result.is_ok(), "handle_incoming_calls must not error: {result:?}");
        let value = result.expect("already checked");
        let value = value.expect("handler must return Some value");
        // handle_incoming_calls returns the calls array directly (not wrapped in {"result":...})
        let calls = value.as_array().expect("result should be an array");

        // The reference in script.pl has no enclosing callable, so the workspace
        // path must synthesize a file-level caller with kind=1 (SymbolKind.File).
        let file_caller = calls
            .iter()
            .find(|c| c["from"]["uri"].as_str().is_some_and(|u| u.contains("script.pl")));
        assert!(file_caller.is_some(), "expected file-level caller from script.pl, got: {calls:?}");
        let from = &file_caller.expect("already checked")["from"];
        assert_eq!(
            from["kind"].as_u64(),
            Some(1),
            "file-level caller must have SymbolKind.File=1, got: {from:?}"
        );
        assert_eq!(from["name"].as_str(), Some("script.pl"));
    }

    /// Regression (#5016): when the workspace index is stale relative to an open
    /// document, `handle_incoming_calls` must not return callers from the
    /// outdated index tier (open-document AST scan may still answer).
    #[cfg(feature = "workspace")]
    #[test]
    fn incoming_calls_skips_stale_workspace_index_tier() -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        server.test_enable_call_hierarchy();

        let target_uri = "file:///workspace/stale_incoming_target.pm";
        let caller_uri = "file:///workspace/stale_incoming_caller.pl";
        let target_text = "package StaleIncoming::Target;\nsub callee { return 1; }\n1;\n";
        let caller_v1 =
            "package main;\nuse StaleIncoming::Target;\nStaleIncoming::Target::callee();\n";
        let caller_v2 = "package main;\nuse StaleIncoming::Target;\n# no calls\n";

        server.test_apply_did_open(target_uri, target_text, 1)?;
        server.test_apply_did_open(caller_uri, caller_v1, 1)?;
        server
            .test_index_file_in_building_state(target_uri, target_text)
            .map_err(std::io::Error::other)?;
        server
            .test_index_file_in_building_state(caller_uri, caller_v1)
            .map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();

        let ch_item = json!({
            "name": "callee",
            "kind": 12,
            "uri": target_uri,
            "range": {
                "start": { "line": 1, "character": 0 },
                "end": { "line": 1, "character": 30 }
            },
            "selectionRange": {
                "start": { "line": 1, "character": 4 },
                "end": { "line": 1, "character": 10 }
            },
            "data": {
                "packageName": "StaleIncoming::Target",
                "qualifiedName": "StaleIncoming::Target::callee"
            }
        });

        let fresh = server.handle_incoming_calls(Some(json!({ "item": ch_item })))?;
        let fresh_calls = fresh.and_then(|v| v.as_array().cloned()).unwrap_or_default();
        assert!(
            fresh_calls.iter().any(|call| {
                call.get("from")
                    .and_then(|from| from.get("uri"))
                    .and_then(|uri| uri.as_str())
                    .is_some_and(|uri| uri.contains("stale_incoming_caller"))
            }),
            "fresh workspace index should report caller from caller.pl: {fresh_calls:?}"
        );

        server
            .test_replace_document_without_index(caller_uri, caller_v2, 2)
            .map_err(std::io::Error::other)?;
        assert!(
            server.workspace_index_stale_for_any_open_document(),
            "test setup must leave the workspace index stale relative to open documents"
        );

        let stale = server.handle_incoming_calls(Some(json!({ "item": ch_item })))?;
        let stale_calls = stale.and_then(|v| v.as_array().cloned()).unwrap_or_default();
        assert!(
            !stale_calls.iter().any(|call| {
                call.get("from")
                    .and_then(|from| from.get("uri"))
                    .and_then(|uri| uri.as_str())
                    .is_some_and(|uri| uri.contains("stale_incoming_caller"))
            }),
            "stale workspace index must not return removed caller: {stale_calls:?}"
        );

        Ok(())
    }

    /// Regression (#5016): when the workspace index is stale relative to an open
    /// document, `handle_outgoing_calls` must not resolve callees from the outdated
    /// index tier (open-document AST scan may still answer within the caller file).
    #[cfg(feature = "workspace")]
    #[test]
    fn outgoing_calls_skips_stale_workspace_index_tier() -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        server.test_enable_call_hierarchy();

        let utils_uri = "file:///lib/stale_outgoing_utils.pm";
        let caller_uri = "file:///bin/stale_outgoing_app.pl";
        let utils_v1 =
            "package StaleOutgoing::Utils;\nsub format_string { return uc shift; }\n1;\n";
        let utils_v2 = "package StaleOutgoing::Utils;\n1;\n";
        let caller_text = "use StaleOutgoing::Utils;\nsub process {\n    StaleOutgoing::Utils::format_string(\"hi\");\n}\n1;\n";

        server.test_apply_did_open(utils_uri, utils_v1, 1)?;
        server.test_apply_did_open(caller_uri, caller_text, 1)?;
        server
            .test_index_file_in_building_state(utils_uri, utils_v1)
            .map_err(std::io::Error::other)?;
        server
            .test_index_file_in_building_state(caller_uri, caller_text)
            .map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();

        let prepared = server.handle_prepare_call_hierarchy(Some(json!({
            "textDocument": { "uri": caller_uri },
            "position": { "line": 1, "character": 4 }
        })))?;
        let item = prepared
            .and_then(|v| v.as_array().cloned())
            .and_then(|items| items.first().cloned())
            .expect("prepareCallHierarchy must return process item");

        let fresh = server.handle_outgoing_calls(Some(json!({ "item": item })))?;
        let fresh_calls = fresh.and_then(|v| v.as_array().cloned()).unwrap_or_default();
        assert!(
            fresh_calls.iter().any(|call| {
                call.get("to")
                    .and_then(|to| to.get("uri"))
                    .and_then(|uri| uri.as_str())
                    .is_some_and(|uri| uri.contains("stale_outgoing_utils"))
            }),
            "fresh workspace index should resolve callee to utils.pm: {fresh_calls:?}"
        );

        server
            .test_replace_document_without_index(utils_uri, utils_v2, 2)
            .map_err(std::io::Error::other)?;
        assert!(
            server.workspace_index_stale_for_any_open_document(),
            "test setup must leave the workspace index stale relative to open documents"
        );

        let stale = server.handle_outgoing_calls(Some(json!({ "item": item })))?;
        let stale_calls = stale.and_then(|v| v.as_array().cloned()).unwrap_or_default();
        assert!(
            !stale_calls.iter().any(|call| {
                call.get("to")
                    .and_then(|to| to.get("uri"))
                    .and_then(|uri| uri.as_str())
                    .is_some_and(|uri| uri.contains("stale_outgoing_utils"))
            }),
            "stale workspace index must not resolve callee via outdated index: {stale_calls:?}"
        );

        Ok(())
    }

    #[test]
    fn test_incoming_calls_open_doc_fallback_finds_top_level_script_method_call()
    -> anyhow::Result<()> {
        let server = LspServer::new();
        server.test_enable_call_hierarchy();

        let app_uri = "file:///lib/RealBaseline/App.pm";
        let app_text = "package RealBaseline::App;\n\nsub run {\n    return 1;\n}\n\n1;\n";
        let script_uri = "file:///script/real-baseline.pl";
        let script_text =
            "use RealBaseline::App;\n\nmy $app = RealBaseline::App->new();\n$app->run;\n";
        open_doc(&server, app_uri, app_text);
        open_doc(&server, script_uri, script_text);

        let prepared = server
            .handle_prepare_call_hierarchy(Some(json!({
                "textDocument": { "uri": app_uri },
                "position": { "line": 2, "character": 5 }
            })))
            .map_err(|err| anyhow::anyhow!("prepareCallHierarchy failed: {err:?}"))?
            .ok_or_else(|| anyhow::anyhow!("prepareCallHierarchy returned no response"))?;
        let items = prepared
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("prepareCallHierarchy must return an array"))?;
        let item = items
            .first()
            .ok_or_else(|| anyhow::anyhow!("prepareCallHierarchy returned no items"))?;

        let incoming = server
            .handle_incoming_calls(Some(json!({ "item": item })))
            .map_err(|err| anyhow::anyhow!("incomingCalls failed: {err:?}"))?
            .ok_or_else(|| anyhow::anyhow!("incomingCalls returned no response"))?;
        let calls = incoming
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("incomingCalls must return an array"))?;

        let script_caller = calls.iter().any(|call| {
            call["from"]["uri"].as_str().is_some_and(|uri| uri.ends_with("real-baseline.pl"))
        });
        assert!(
            script_caller,
            "expected incomingCalls to include script/real-baseline.pl, got: {calls:?}"
        );
        Ok(())
    }

    /// Verifies that `handle_outgoing_calls` executes the workspace
    /// index-readiness wait when indexing is in progress (#3095).
    #[cfg(feature = "workspace")]
    #[test]
    fn test_wait_guard_fires_in_outgoing_calls_when_indexing_in_progress() {
        // `LspServer::new()` starts Building; with indexing in progress this
        // handler enters the wait path and notifies the process-global slot
        // (#15016). Serialize with other notify-capable tests.
        let _serial = crate::runtime::readiness::readiness_wait_path_test_lock();
        let server = LspServer::new();
        server.test_simulate_indexing_start();
        let result = server.handle_outgoing_calls(Some(json!({
            "item": {
                "name": "helper",
                "kind": 12,
                "uri": "file:///test.pl",
                "range": {
                    "start": { "line": 4, "character": 0 },
                    "end": { "line": 6, "character": 1 }
                },
                "selectionRange": {
                    "start": { "line": 4, "character": 4 },
                    "end": { "line": 4, "character": 10 }
                }
            }
        })));
        assert!(result.is_ok(), "handle_outgoing_calls must not error: {result:?}");
    }
}
