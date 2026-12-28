use color_eyre::eyre::{Context, Result, bail};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use syn::{Block, Expr, Item, Stmt, parse::Parser, visit::Visit};
use walkdir::WalkDir;

use crate::utils::project_root;

// `pub(crate)`: the working-tree `from_raw` check below (`collect_candidate_lines`,
// `WalkDir`-based) and the staged-tree commit-tier variant
// (`commit_checks::from_raw_staged`, issue #3786) share exactly one pattern
// and one "is this line a real violation" predicate — never two copies that
// can drift.
pub(crate) const FROM_RAW_PATTERN: &str = r"\b([A-Za-z_][A-Za-z0-9_:]*::)?ExitStatus::from_raw\(";
pub(crate) const ALLOWED_FROM_RAW_PATTERN: &str = r"::from_raw\(\s*raw[_ ]?exit\s*\(";
pub(crate) const SEARCH_ROOTS: &[&str] = &["crates", "xtask", "examples", "tests"];
const RETAINED_STATE_INVENTORY: &str = "docs/large-workspaces/RETAINED_STATE_INVENTORY.md";
const RETAINED_OWNER_PATTERN_LABELS: &[(&str, &str)] = &[
    ("Arc<Mutex<", "shared mutex state"),
    ("Arc<RwLock<", "shared rwlock state"),
    ("moka::Cache", "cache"),
    ("Cache::new", "cache"),
    ("DashMap", "concurrent map"),
    ("HashMap", "map"),
    ("BTreeMap", "map"),
    ("VecDeque", "queue"),
    ("JoinSet", "task set"),
    ("tokio::spawn", "spawned task"),
    ("mpsc::", "channel"),
    ("oneshot::", "channel"),
    ("broadcast::", "channel"),
    ("watch::", "channel"),
    ("Child", "child process handle"),
    ("tokio::process::Child", "child process handle"),
    ("std::process::Child", "child process handle"),
    ("Debouncer", "debouncer"),
    ("SessionManager", "session holder"),
    ("sessions:", "session holder"),
];
const MEMORY_SENSITIVE_RUST_PREFIXES: &[&str] = &[
    "crates/perl-lsp-rs/src/runtime/",
    "crates/perl-lsp-rs/src/runtime/language/",
    "crates/perl-workspace/src/workspace/",
    "crates/perl-lsp-perltidy/src/",
    "crates/perl-lsp-rs-core/src/tooling/",
    "crates/perl-dap/src/",
];

struct MemoryLifecycleInputs {
    text_sync: String,
    lifecycle: String,
    text_sync_tests: String,
    workspace: String,
    runtime_mod: String,
    streaming_tests: String,
    memory_status: String,
    retained_state_inventory: String,
    receipt_registry: String,
    memory_receipt_schema: String,
}

pub struct RetainedOwnerDriftConfig {
    pub base: String,
    pub report_only: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct RetainedOwnerFinding {
    path: String,
    line: String,
    pattern: &'static str,
    label: &'static str,
    sensitive_path: bool,
}

fn source_fragment(line: &str) -> &str {
    line.splitn(3, ':').nth(2).unwrap_or(line)
}

fn is_comment_line(fragment: &str) -> bool {
    let trimmed = fragment.trim_start();
    trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*')
}

fn match_inside_double_quotes(fragment: &str, match_start: usize) -> bool {
    let mut in_string = false;
    let mut escaped = false;

    for ch in fragment[..match_start].chars() {
        if escaped {
            escaped = false;
            continue;
        }

        match ch {
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            _ => {}
        }
    }

    in_string
}

pub(crate) fn is_disallowed_from_raw_line(
    line: &str,
    disallow_re: &Regex,
    allowed_re: &Regex,
) -> bool {
    let fragment = source_fragment(line);
    if is_comment_line(fragment) || allowed_re.is_match(fragment) {
        return false;
    }

    let Some(mat) = disallow_re.find(fragment) else {
        return false;
    };

    !match_inside_double_quotes(fragment, mat.start())
}

fn should_skip_dir(path: &Path) -> bool {
    path.file_name().is_some_and(|name| matches!(name.to_str(), Some("target" | "generated")))
}

fn collect_candidate_lines(root: &Path, disallow_re: &Regex) -> Result<Vec<String>> {
    let mut candidates = Vec::new();

    for relative_root in SEARCH_ROOTS {
        let search_root = root.join(relative_root);
        if !search_root.exists() {
            continue;
        }

        for entry in WalkDir::new(&search_root)
            .into_iter()
            .filter_entry(|entry| !(entry.file_type().is_dir() && should_skip_dir(entry.path())))
        {
            let entry =
                entry.with_context(|| format!("failed to walk {}", search_root.display()))?;
            if !entry.file_type().is_file()
                || entry.path().extension().is_none_or(|ext| ext != "rs")
            {
                continue;
            }

            let contents = fs::read_to_string(entry.path())
                .with_context(|| format!("failed to read {}", entry.path().display()))?;
            let relative_path = entry.path().strip_prefix(root).unwrap_or(entry.path());

            for (line_number, line) in contents.lines().enumerate() {
                if disallow_re.is_match(line) {
                    candidates.push(format!(
                        "{}:{}:{}",
                        relative_path.display(),
                        line_number + 1,
                        line
                    ));
                }
            }
        }
    }

    Ok(candidates)
}

pub fn check_from_raw() -> Result<()> {
    let root = project_root()?;
    let disallow_re = Regex::new(FROM_RAW_PATTERN)?;
    let allowed_re = Regex::new(ALLOWED_FROM_RAW_PATTERN)?;
    let candidates = collect_candidate_lines(&root, &disallow_re)?;

    let violations: Vec<_> = candidates
        .iter()
        .map(String::as_str)
        .filter(|line| is_disallowed_from_raw_line(line, &disallow_re, &allowed_re))
        .collect();

    if violations.is_empty() {
        println!("ExitStatus policy check passed");
        return Ok(());
    }

    for line in violations {
        eprintln!("::error::Disallowed direct from_raw(): {line}");
    }

    bail!("CI policy check found disallowed ExitStatus::from_raw() usage");
}

// Inspect inherent LspServer methods in their owning modules. A helper in
// another impl, a test module or a literal cannot stand in for the live handler.
fn server_method<'a>(file: &'a syn::File, name: &str) -> Option<&'a Block> {
    let mut bodies = file
        .items
        .iter()
        .filter_map(|item| {
            let Item::Impl(owner) = item else { return None };
            let syn::Type::Path(ty) = &*owner.self_ty else { return None };
            (owner.trait_.is_none() && ty.path.is_ident("LspServer") && unconditional(&owner.attrs))
                .then_some(&owner.items)
        })
        .flatten()
        .filter_map(|item| match item {
            syn::ImplItem::Fn(method)
                if method.sig.ident == name && unconditional(&method.attrs) =>
            {
                Some(&method.block)
            }
            _ => None,
        });
    let body = bodies.next()?;
    bodies.next().is_none().then_some(body)
}

fn unconditional(attrs: &[syn::Attribute]) -> bool {
    !attrs.iter().any(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
}

fn matches_rust<T: syn::parse::Parse + PartialEq>(actual: &T, expected: &str) -> bool {
    syn::parse_str::<T>(expected).is_ok_and(|parsed| parsed == *actual)
}

fn matches_pattern(actual: &syn::Pat, expected: &str) -> bool {
    syn::Pat::parse_single.parse_str(expected).is_ok_and(|parsed| parsed == *actual)
}

fn ungroup(expr: &Expr) -> &Expr {
    match expr {
        Expr::Group(e) => ungroup(&e.expr),
        Expr::Paren(e) => ungroup(&e.expr),
        _ => expr,
    }
}

// Negative policy is deliberately conservative. A closure can run immediately
// (for_each, map, etc.), and a qualified path can invoke the same method.
fn has_forbidden_call(block: &Block, names: &[&str]) -> bool {
    struct Calls<'a> {
        names: &'a [&'a str],
        found: bool,
    }
    impl<'ast> Visit<'ast> for Calls<'_> {
        fn visit_expr(&mut self, expr: &'ast Expr) {
            use syn::ext::IdentExt;
            let callee = match expr {
                Expr::MethodCall(call) => Some(&call.method),
                Expr::Call(call) => match ungroup(&call.func) {
                    Expr::Path(path) => path.path.segments.last().map(|segment| &segment.ident),
                    _ => None,
                },
                _ => None,
            };
            if callee.is_some_and(|id| self.names.iter().any(|name| id.unraw() == *name)) {
                self.found = true;
            } else if !self.found {
                syn::visit::visit_expr(self, expr);
            }
        }
    }
    let mut calls = Calls { names, found: false };
    calls.visit_block(block);
    calls.found
}

fn literal_condition(expr: &Expr) -> Option<bool> {
    match ungroup(expr) {
        Expr::Lit(syn::ExprLit { lit: syn::Lit::Bool(value), .. }) => Some(value.value),
        Expr::Unary(e) if matches!(e.op, syn::UnOp::Not(_)) => {
            literal_condition(&e.expr).map(|v| !v)
        }
        _ => None,
    }
}

#[derive(Default)]
struct LifecycleBody<'a> {
    expressions: Vec<&'a Expr>,
    locals: Vec<&'a syn::Local>,
    equalities: Vec<&'a syn::Macro>,
}

impl<'a> Visit<'a> for LifecycleBody<'a> {
    fn visit_item(&mut self, _: &'a Item) {}

    fn visit_expr_if(&mut self, branch: &'a syn::ExprIf) {
        match literal_condition(&branch.cond) {
            Some(true) => self.visit_block(&branch.then_branch),
            Some(false) => {
                if let Some((_, other)) = &branch.else_branch {
                    self.visit_expr(other);
                }
            }
            None => syn::visit::visit_expr_if(self, branch),
        }
    }

    fn visit_stmt_macro(&mut self, stmt: &'a syn::StmtMacro) {
        if unconditional(&stmt.attrs) && stmt.mac.path.is_ident("assert_eq") {
            self.equalities.push(&stmt.mac);
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        // A closure needs its own caller binding, in particular the two
        // background tasks. Never count a call in an unrelated closure.
        let attrs: &[syn::Attribute] = match expr {
            Expr::Closure(_) => return,
            Expr::Block(e) => &e.attrs,
            Expr::If(e) => &e.attrs,
            Expr::ForLoop(e) => &e.attrs,
            Expr::Match(e) => &e.attrs,
            Expr::MethodCall(e) => &e.attrs,
            _ => &[],
        };
        if attrs.iter().any(|attr| {
            attr.path().is_ident("cfg_attr")
                || (attr.path().is_ident("cfg")
                    && !matches_rust(&attr.meta, r#"cfg(feature = "workspace")"#))
        }) {
            return;
        }
        self.expressions.push(expr);
        syn::visit::visit_expr(self, expr);
    }

    fn visit_local(&mut self, local: &'a syn::Local) {
        if unconditional(&local.attrs) {
            self.locals.push(local);
            syn::visit::visit_local(self, local);
        }
    }
}

impl<'a> LifecycleBody<'a> {
    fn scan(block: &'a Block) -> Self {
        let mut body = Self::default();
        body.visit_block(block);
        body
    }

    fn contains(&self, source: &str) -> bool {
        syn::parse_str::<Expr>(source).is_ok_and(|expr| self.expressions.contains(&&expr))
    }

    fn calls(&self, method: &str) -> usize {
        self.expressions
            .iter()
            .filter(|e| matches!(e, Expr::MethodCall(call) if call.method == method))
            .count()
    }

    fn initializer(&self, name: &str) -> Option<&'a Expr> {
        let mut bindings = self.locals.iter().filter(
            |local| matches!(&local.pat, syn::Pat::Ident(binding) if binding.ident == name),
        );
        let init = bindings.next()?.init.as_ref()?;
        bindings.next().is_none().then_some(&init.expr)
    }
}

// Both paths reject stale input before doing index work and check the same
// document instance and generation again in the publication callback.
fn guarded_index(body: &LifecycleBody<'_>, open: bool) -> Option<()> {
    let Expr::Closure(task) = body.initializer("task")? else { return None };
    let Expr::Block(closure) = &*task.body else { return None };
    let task = LifecycleBody::scan(&closure.block);
    if !body.contains("handle.spawn_blocking(task)")
        || task.calls("index_live_file_with_guard") != 1
        || has_forbidden_call(&closure.block, &["index_live_file"])
    {
        return None;
    }
    let (call, source, identity) = if open {
        let Expr::If(guard) = task.initializer("committed")? else { return None };
        let [Stmt::Expr(call, None)] = guard.then_branch.stmts.as_slice() else { return None };
        let identity = [
            "&documents_for_task",
            "&normalized_uri_owned",
            "FIRST_ACCEPTED_DOCUMENT_GENERATION.get()",
            "&generation",
        ];
        if !body.contains("Arc::new(AtomicU32::new(FIRST_ACCEPTED_DOCUMENT_GENERATION.get()))")
            || !matches_rust(
                &*guard.cond,
                &format!("document_generation_still_current({},)", identity.join(", ")),
            )
            || !matches_rust(&*guard.else_branch.as_ref()?.1, "{ None }")
        {
            return None;
        }
        (call, "SourceCommit::new(FIRST_ACCEPTED_DOCUMENT_GENERATION)", identity)
    } else {
        let Expr::Match(guard) = task.initializer("indexed")? else { return None };
        let [stale, live, zero] = guard.arms.as_slice() else { return None };
        let identity = [
            "&documents_for_task",
            "&normalized_uri_owned",
            "expected_generation",
            "&document_instance",
        ];
        if !matches_rust(&*guard.expr, "NonZeroU32::new(expected_generation)")
            || !matches_rust(
                stale,
                &format!(
                    "Some(_) if !document_generation_still_current({},) => {{ None }}",
                    identity.join(", ")
                ),
            )
            || !unconditional(&live.attrs)
            || !matches_pattern(&live.pat, "Some(generation)")
            || !matches_pattern(&zero.pat, "None")
            || !body
                .initializer("expected_generation")
                .is_some_and(|e| matches_rust(e, "ticket.generation"))
            || !body
                .initializer("document_instance")
                .is_some_and(|e| matches_rust(e, "Arc::clone(&ticket.document_instance)"))
        {
            return None;
        }
        (&*live.body, "SourceCommit::new(generation)", identity)
    };
    let Expr::MethodCall(call) = call else { return None };
    let source_arg = call.args.iter().nth(2)?;
    let Expr::Closure(acquire) = call.args.last()? else { return None };
    let Expr::Block(acquire) = &*acquire.body else { return None };
    // Only test instrumentation may precede the lock. A branch returning
    // Some(transition) before the guarded tail would authorize a stale write.
    let mut steps = acquire.block.stmts.iter().rev();
    let Stmt::Expr(Expr::Call(commit), None) = steps.next()? else { return None };
    if !matches_rust(steps.next()?, "let transition = indexing_transition_lock.lock();")
        || !steps.all(|stmt| {
            matches!(stmt, Stmt::Expr(Expr::Call(call), Some(_))
            if call.attrs.iter().any(|attr| matches_rust(&attr.meta, "cfg(test)")))
        })
    {
        return None;
    }
    let Expr::Closure(callback) = commit.args.last()? else { return None };
    let held = match &*callback.body {
        Expr::Block(block) => {
            let Stmt::Expr(value, None) = block.block.stmts.last()? else { return None };
            value
        }
        expr => expr,
    };
    (call.method == "index_live_file_with_guard"
        && call.args.len() == 4
        && matches_rust(&*call.receiver, "workspace_index")
        && matches_rust(source_arg, source)
        && matches_rust(held, "transition")
        && matches_rust(&*commit.func, "commit_parse_effect_if_current")
        && commit.args.len() == identity.len() + 1
        && commit.args.iter().zip(identity).all(|(arg, expected)| matches_rust(arg, expected)))
    .then_some(())
}

fn markdown_section<'a>(contents: &'a str, heading: &str) -> Option<&'a str> {
    let section_start = contents.find(heading)?;
    let after_heading = section_start + heading.len();
    let section_end = contents[after_heading..]
        .find("\n## ")
        .map(|offset| after_heading + offset)
        .unwrap_or(contents.len());
    Some(&contents[after_heading..section_end])
}

fn retained_state_inventory_violations(inventory: &str) -> Vec<String> {
    let mut violations = Vec::new();

    if !inventory.contains("- pressure counter or retained-process signal") {
        violations.push(
            "retained-state inventory must require a pressure counter or retained-process signal"
                .to_string(),
        );
    }
    if !inventory.contains(
        "| Owner | State | Key type | Byte-risk | Bounds and cleanup | Pressure counter or signal | Regression test or receipt |",
    ) {
        violations.push(
            "retained-state inventory table must include a pressure counter or signal column"
                .to_string(),
        );
    }
    if !inventory.contains("Is there a pressure counter, retained-process signal, or receipt?") {
        violations.push(
            "retained-state review checklist must ask for a pressure counter or signal".to_string(),
        );
    }

    let Some(current_inventory) = markdown_section(inventory, "## Current Inventory") else {
        violations
            .push("retained-state inventory must keep a Current Inventory section".to_string());
        return violations;
    };

    for (line_index, line) in current_inventory.lines().enumerate() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|')
            || trimmed.contains("| Owner |")
            || trimmed.contains("|-------|")
        {
            continue;
        }

        let cells: Vec<_> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if cells.len() != 7 {
            violations.push(format!(
                "retained-state inventory row {} must have 7 cells including pressure signal",
                line_index + 1
            ));
            continue;
        }

        let pressure_signal = cells[5];
        if pressure_signal.is_empty()
            || matches!(
                pressure_signal.to_ascii_lowercase().as_str(),
                "n/a" | "none" | "todo" | "tbd"
            )
        {
            violations.push(format!(
                "retained-state inventory row for {} must name a concrete pressure signal",
                cells[1]
            ));
        }
    }

    violations
}

// Accepted edits can publish inline or through the installed parse worker.
fn publishes_change(policy: &LifecycleBody<'_>, runtime: &syn::File) -> bool {
    let inline = policy.expressions.iter().any(|expr| {
        let Expr::MethodCall(call) = expr else { return false };
        let Some(Expr::Struct(ticket)) = call.args.first() else { return false };
        call.method == "run_post_parse_side_effects"
            && matches_rust(&*call.receiver, "self")
            && matches_rust(&ticket.path, "parse_worker::PublishedParseTicket")
            && ticket.fields.iter().any(|field| matches_rust(field, "generation: next_gen"))
            && ticket
                .fields
                .iter()
                .any(|field| matches_rust(field, "document_instance: generation_for_index_task"))
    });
    let worker = server_method(runtime, "install_default_parse_worker")
        .map(LifecycleBody::scan)
        .unwrap_or_default();
    inline
        && worker.contains(
            "Arc::new(move |ticket: parse_worker::PublishedParseTicket| {
            if let Some(server) = cb_server.upgrade() {
                server.run_post_parse_side_effects(ticket);
            }
        })",
        )
        && worker.contains(
            "parse_worker::ParseWorker::spawn_with_pending_count_hooks(
            Arc::clone(&self.documents), on_published, on_activated, on_settled,
        )",
        )
}

fn memory_source_violations(inputs: &MemoryLifecycleInputs) -> Result<Vec<String>> {
    let mut violations = Vec::new();
    let runtime = syn::parse_file(&inputs.runtime_mod).context("runtime/mod.rs")?;
    let sync = syn::parse_file(&inputs.text_sync).context("text_sync.rs")?;
    let lifecycle = syn::parse_file(&inputs.lifecycle).context("text_sync/lifecycle.rs")?;
    let tests = syn::parse_file(&inputs.text_sync_tests).context("text_sync/tests.rs")?;
    let workspace = syn::parse_file(&inputs.workspace).context("workspace.rs")?;

    for (owner, declaration) in [
        (&runtime, "mod text_sync;"),
        (&runtime, "mod workspace;"),
        (&sync, "mod lifecycle;"),
        (&sync, "#[cfg(test)] mod tests;"),
    ] {
        if !owner.items.contains(&syn::parse_str::<Item>(declaration)?) {
            violations
                .push(format!("memory lifecycle requires module registration: {declaration}"));
        }
    }

    let method = |name| server_method(&sync, name).map(LifecycleBody::scan).unwrap_or_default();
    let close = server_method(&lifecycle, "handle_did_close");
    if !close.is_some_and(|b| {
        LifecycleBody::scan(b).contains("self.evict_open_document_session_state(uri)")
    }) {
        violations
            .push("textDocument/didClose must call evict_open_document_session_state(uri)".into());
    }
    if close.is_some_and(|b| has_forbidden_call(b, &["evict_deleted_file_state"])) {
        violations.push("textDocument/didClose must not call deleted-file eviction".into());
    }

    let change = method("handle_did_change_with_cancellation");
    let policy = method("handle_did_change_with_version_policy");
    let admission = method("prepare_did_change_admission");
    let sweep = server_method(&sync, "cancel_document_streams_for_change");
    if !change.contains("self.handle_did_change_with_version_policy(params, cancellation_token, false)")
        || !policy.contains("self.prepare_did_change_admission(Some(&params))")
        || !policy.contains("self.cancel_document_streams_for_change(uri, incoming_version_i64, allow_same_version)")
        || !admission.contains(r#"self.cancel_document_streams_for_change(
            uri, params.pointer("/textDocument/version").and_then(Value::as_i64), false,
        )"#)
        || !sweep.is_some_and(|body| matches_rust(body, "{
            for key in Self::uri_key_variants(uri) {
                if let Some(version) = version.filter(|_| !allow_same_version) {
                    self.stream_sessions().cancel_for_uri_version(&key, version);
                } else {
                    self.stream_sessions().cancel_for_uri(&key);
                }
            }
        }")) {
        violations.push("didChange stream-session cancellation must sweep URI variants".into());
    }
    if [
        "handle_did_change_with_cancellation",
        "handle_did_change_with_version_policy",
        "prepare_did_change_admission",
    ]
    .into_iter()
    .filter_map(|name| server_method(&sync, name))
    .any(|body| has_forbidden_call(body, &["cancel_for_uri", "cancel_for_uri_version"]))
    {
        violations.push("didChange must not bypass the variant sweep with a raw URI".into());
    }

    let current = sync.items.iter().any(|item| matches!(item, Item::Fn(f)
        if f.sig.ident == "document_generation_still_current" && unconditional(&f.attrs)
        && matches_rust(&*f.block, "{
            let docs = documents.lock();
            docs.get(normalized_uri).is_some_and(|doc| {
                Arc::ptr_eq(&doc.generation, generation_handle) && doc.current_generation() == generation
            })
        }")));
    let commit = sync.items.iter().any(|item| matches!(item, Item::Fn(f)
        if f.sig.ident == "commit_parse_effect_if_current" && unconditional(&f.attrs)
        && matches_rust(&*f.block, "{
            if document_generation_still_current(documents, normalized_uri, generation, generation_handle) {
                Some(commit())
            } else { None }
        }")));
    if !current || !commit {
        violations.push("background index stale-generation guards must bind document instance and generation at commit".into());
    }
    if !method("handle_did_open_with_cancellation")
        .contains("self.handle_did_open_with_cancellation_inner(params, cancellation_token)")
        || guarded_index(&method("handle_did_open_with_cancellation_inner"), true).is_none()
    {
        violations.push(
            "didOpen background index task must validate the document generation before indexing"
                .into(),
        );
    }
    if !publishes_change(&policy, &runtime)
        || guarded_index(&method("run_post_parse_side_effects"), false).is_none()
    {
        violations.push("didChange background index task must validate the expected document generation before indexing".into());
    }

    if !tests.items.iter().any(|item| {
        let Item::Fn(f) = item else { return false };
        if f.sig.ident != "test_did_close_after_change_storm_drains_background_index_tasks" {
            return false;
        }
        let body = LifecycleBody::scan(&f.block);
        unconditional(&f.attrs)
            && f.attrs.iter().any(|attr| attr.path().is_ident("test"))
            && !f.attrs.iter().any(|attr| attr.path().is_ident("ignore"))
            && body.calls("handle_did_change") > 0
            && body.calls("handle_did_close") > 0
            && body
                .initializer("after")
                .is_some_and(|expr| matches_rust(expr, "server.memory_state_snapshot()"))
            && body.equalities.iter().any(|mac| {
                let args = mac.parse_body_with(
                    syn::punctuated::Punctuated::<Expr, syn::Token![,]>::parse_terminated,
                );
                args.is_ok_and(|args| {
                    let mut args = args.iter();
                    args.next().is_some_and(|e| matches_rust(e, "after.pending_index_tasks"))
                        && args.next().is_some_and(|e| matches_rust(e, "0"))
                })
            })
    }) {
        violations.push(
            "close-after-change-storm background index regression must stay present and active"
                .into(),
        );
    }

    let watched = server_method(&workspace, "handle_did_change_watched_files")
        .map(LifecycleBody::scan)
        .unwrap_or_default();
    let deletion = watched.expressions.iter().find_map(|expr| {
        let Expr::Match(event) = expr else { return None };
        if !matches_rust(&*event.expr, "change_type") {
            return None;
        }
        event.arms.iter().find(|arm| {
            unconditional(&arm.attrs) && matches_pattern(&arm.pat, "FileChangeType::DELETED")
        })
    });
    if deletion.is_none() {
        violations.push("watched-file delete branch must stay explicit".into());
    }
    if !deletion.is_some_and(|arm| {
        matches!(&*arm.body, Expr::Block(block)
        if LifecycleBody::scan(&block.block).contains("self.evict_deleted_file_state(&uri)"))
    }) || !server_method(&workspace, "handle_did_delete_files").is_some_and(|block| {
        LifecycleBody::scan(block).contains("self.evict_deleted_file_state(uri)")
    }) {
        violations
            .push("watched-file and explicit delete paths must use deleted-file eviction".into());
    }
    Ok(violations)
}

fn memory_lifecycle_violations(inputs: &MemoryLifecycleInputs) -> Vec<String> {
    let mut violations = memory_source_violations(inputs)
        .unwrap_or_else(|error| vec![format!("cannot verify memory lifecycle source: {error:#}")]);

    for field in ["stream_sessions", "pending_index_tasks", "parse_cancel_flags"] {
        if !inputs.runtime_mod.contains(&format!("pub {field}: usize")) {
            violations.push(format!("MemoryStateSnapshot must retain {field} counter"));
        }
    }
    for field in [
        "file_watcher_pending_uris",
        "diagnostic_debounce_pending_uris",
        "pending_workspace_configuration_requests",
        "refresh_debounce_active",
        "active_stream_sessions",
    ] {
        if !inputs.runtime_mod.contains(&format!("pub {field}: usize")) {
            violations.push(format!("RuntimePressureSnapshot must retain {field} counter"));
        }
    }

    if !inputs.streaming_tests.contains("completion_stream_cancel_storm_keeps_one_live_session") {
        violations.push(
            "streaming completion cancel-storm memory regression must stay present".to_string(),
        );
    }

    for rule in [
        "Close-only churn may retain workspace-index entries",
        "Close+delete churn must remove file-backed workspace-index entries",
        "tail growth and median tail slope",
    ] {
        if !inputs.memory_status.contains(rule) {
            violations.push(format!("memory plateau status must document rule: {rule}"));
        }
    }

    violations.extend(retained_state_inventory_violations(&inputs.retained_state_inventory));

    if !inputs.receipt_registry.contains("check = \"memory-plateau\"")
        || !inputs
            .receipt_registry
            .contains("schema = \".ci/receipts/schemas/memory-plateau.schema.json\"")
    {
        violations.push("memory plateau receipt must stay registered".to_string());
    }

    for field in [
        "\"check\"",
        "\"scenario\"",
        "\"files\"",
        "\"changes_per_file\"",
        "\"tail_growth_kb\"",
        "\"median_tail_slope_kb_per_file\"",
        "\"passed\"",
    ] {
        if !inputs.memory_receipt_schema.contains(field) {
            violations.push(format!("memory plateau receipt schema must require {field}"));
        }
    }
    if !inputs.memory_receipt_schema.contains("\"check\": { \"const\": \"memory-plateau\" }") {
        violations.push("memory plateau schema must constrain check to memory-plateau".to_string());
    }

    violations
}

fn memory_lifecycle_inputs(root: &Path) -> Result<MemoryLifecycleInputs> {
    let read = |relative: &str| -> Result<String> {
        fs::read_to_string(root.join(relative))
            .with_context(|| format!("failed to read {relative}"))
    };

    Ok(MemoryLifecycleInputs {
        text_sync: read("crates/perl-lsp-rs/src/runtime/text_sync.rs")?,
        lifecycle: read("crates/perl-lsp-rs/src/runtime/text_sync/lifecycle.rs")?,
        text_sync_tests: read("crates/perl-lsp-rs/src/runtime/text_sync/tests.rs")?,
        workspace: read("crates/perl-lsp-rs/src/runtime/workspace.rs")?,
        runtime_mod: read("crates/perl-lsp-rs/src/runtime/mod.rs")?,
        streaming_tests: read("crates/perl-lsp-rs/tests/lsp_streaming_completion_tests.rs")?,
        memory_status: read("docs/project/status/memory_plateau.md")?,
        retained_state_inventory: read("docs/large-workspaces/RETAINED_STATE_INVENTORY.md")?,
        receipt_registry: read(".ci/receipts/registry.toml")?,
        memory_receipt_schema: read(".ci/receipts/schemas/memory-plateau.schema.json")?,
    })
}

pub fn check_memory_lifecycle() -> Result<()> {
    let inputs = memory_lifecycle_inputs(&project_root()?)?;
    let violations = memory_lifecycle_violations(&inputs);
    if violations.is_empty() {
        println!("Memory lifecycle policy check passed");
        return Ok(());
    }

    for violation in violations {
        eprintln!("::error::{violation}");
    }

    bail!("memory lifecycle policy check failed");
}

fn resolve_diff_base(root: &Path, requested_base: &str) -> Result<String> {
    for candidate in [requested_base, "origin/master", "origin/main", "master", "main", "HEAD~1"] {
        let output = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "--verify", candidate])
            .output()
            .with_context(|| format!("failed to resolve git ref {candidate}"))?;
        if output.status.success() {
            return Ok(candidate.to_string());
        }
    }

    bail!("could not resolve a diff base for retained-owner drift check");
}

fn diff_name_only(root: &Path, base: &str) -> Result<Vec<String>> {
    let output = Command::new("git")
        .current_dir(root)
        .args(["diff", "--name-only", &format!("{base}...HEAD")])
        .output()
        .context("failed to run git diff --name-only for retained-owner drift check")?;

    if !output.status.success() {
        bail!("git diff --name-only failed for retained-owner drift check");
    }

    let stdout = String::from_utf8(output.stdout).context("git diff output was not UTF-8")?;
    Ok(stdout.lines().map(str::to_string).filter(|line| !line.is_empty()).collect())
}

fn diff_added_lines(root: &Path, base: &str) -> Result<BTreeMap<String, Vec<String>>> {
    let output = Command::new("git")
        .current_dir(root)
        .args(["diff", "--unified=0", &format!("{base}...HEAD"), "--", "*.rs"])
        .output()
        .context("failed to run git diff for retained-owner drift check")?;

    if !output.status.success() {
        bail!("git diff failed for retained-owner drift check");
    }

    let stdout = String::from_utf8(output.stdout).context("git diff output was not UTF-8")?;
    Ok(parse_added_lines_by_file(&stdout))
}

fn parse_added_lines_by_file(diff: &str) -> BTreeMap<String, Vec<String>> {
    let mut current_file: Option<String> = None;
    let mut added_by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            current_file = Some(path.to_string());
            continue;
        }

        if line.starts_with("+++") || !line.starts_with('+') {
            continue;
        }

        let Some(path) = current_file.as_ref() else {
            continue;
        };
        added_by_file.entry(path.clone()).or_default().push(line[1..].to_string());
    }

    added_by_file
}

fn line_contains_retained_owner_pattern(line: &str) -> Option<(&'static str, &'static str)> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with("///") || trimmed.starts_with("//!") {
        return None;
    }

    RETAINED_OWNER_PATTERN_LABELS
        .iter()
        .find_map(|(pattern, label)| line.contains(pattern).then_some((*pattern, *label)))
}

fn is_memory_sensitive_path(path: &str) -> bool {
    MEMORY_SENSITIVE_RUST_PREFIXES.iter().any(|prefix| path.starts_with(prefix))
}

fn retained_owner_findings(
    changed_files: &[String],
    added_lines: &BTreeMap<String, Vec<String>>,
) -> Vec<RetainedOwnerFinding> {
    let changed: BTreeSet<_> = changed_files.iter().collect();
    added_lines
        .iter()
        .filter(|(path, _)| changed.contains(path) && is_memory_sensitive_path(path))
        .flat_map(|(path, lines)| {
            lines.iter().filter_map(move |line| {
                let (pattern, label) = line_contains_retained_owner_pattern(line)?;
                Some(RetainedOwnerFinding {
                    path: path.clone(),
                    line: line.trim().to_string(),
                    pattern,
                    label,
                    sensitive_path: is_memory_sensitive_path(path),
                })
            })
        })
        .collect()
}

fn inventory_was_changed(changed_files: &[String]) -> bool {
    changed_files.iter().any(|path| path == RETAINED_STATE_INVENTORY)
}

pub fn check_memory_retained_owner_drift(config: RetainedOwnerDriftConfig) -> Result<()> {
    let root = project_root()?;
    let base = resolve_diff_base(&root, &config.base)?;
    let changed_files = diff_name_only(&root, &base)?;
    let added_lines = diff_added_lines(&root, &base)?;
    let findings = retained_owner_findings(&changed_files, &added_lines);

    if findings.is_empty() {
        println!(
            "Memory retained-owner drift check passed: no new retained-owner patterns found in memory-sensitive Rust paths"
        );
        return Ok(());
    }

    if inventory_was_changed(&changed_files) {
        println!(
            "Memory retained-owner drift check passed: retained-owner patterns found and {RETAINED_STATE_INVENTORY} changed"
        );
        for finding in findings {
            println!(
                "::notice file={}::new {} pattern `{}` is covered by retained-state inventory changes",
                finding.path, finding.label, finding.pattern
            );
        }
        return Ok(());
    }

    for finding in &findings {
        let annotation = if finding.sensitive_path { "warning" } else { "notice" };
        println!(
            "::{annotation} file={}::new {} pattern `{}` without {RETAINED_STATE_INVENTORY}: {}",
            finding.path, finding.label, finding.pattern, finding.line
        );
    }

    let sensitive_count = findings.iter().filter(|finding| finding.sensitive_path).count();
    if !config.report_only && sensitive_count > 0 {
        bail!(
            "retained-owner drift check found {sensitive_count} memory-sensitive additions without {RETAINED_STATE_INVENTORY}"
        );
    }

    if config.report_only {
        println!(
            "Memory retained-owner drift check completed in report-only mode; update {RETAINED_STATE_INVENTORY} when the new storage/task owner is long-lived"
        );
    } else {
        println!(
            "Memory retained-owner drift check passed: only non-sensitive retained-owner patterns were added without {RETAINED_STATE_INVENTORY}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_doc_comment_mentions() {
        let disallow_re = Regex::new(FROM_RAW_PATTERN).expect("valid regex");
        let allowed_re = Regex::new(ALLOWED_FROM_RAW_PATTERN).expect("valid regex");
        let line = "xtask/src/main.rs:371:    /// Check for disallowed direct `ExitStatus::from_raw()` usage.";

        assert!(!is_disallowed_from_raw_line(line, &disallow_re, &allowed_re));
    }

    #[test]
    fn ignores_string_literal_mentions() {
        let disallow_re = Regex::new(FROM_RAW_PATTERN).expect("valid regex");
        let allowed_re = Regex::new(ALLOWED_FROM_RAW_PATTERN).expect("valid regex");
        let line = "xtask/src/tasks/ci_policy.rs:56:    bail!(\"CI policy check found disallowed ExitStatus::from_raw() usage\");";

        assert!(!is_disallowed_from_raw_line(line, &disallow_re, &allowed_re));
    }

    #[test]
    fn flags_real_from_raw_usage() {
        let disallow_re = Regex::new(FROM_RAW_PATTERN).expect("valid regex");
        let allowed_re = Regex::new(ALLOWED_FROM_RAW_PATTERN).expect("valid regex");
        let line = "src/lib.rs:10:    let status = std::process::ExitStatus::from_raw(raw_status);";

        assert!(is_disallowed_from_raw_line(line, &disallow_re, &allowed_re));
    }

    #[test]
    fn allows_raw_exit_adapter_usage() {
        let disallow_re = Regex::new(FROM_RAW_PATTERN).expect("valid regex");
        let allowed_re = Regex::new(ALLOWED_FROM_RAW_PATTERN).expect("valid regex");
        let line =
            "src/lib.rs:10:    let status = std::process::ExitStatus::from_raw(raw_exit(signal));";

        assert!(!is_disallowed_from_raw_line(line, &disallow_re, &allowed_re));
    }

    #[test]
    fn memory_lifecycle_policy_accepts_current_shape() -> Result<()> {
        let inputs = memory_lifecycle_inputs(&project_root()?)?;
        let issues = memory_lifecycle_violations(&inputs);
        color_eyre::eyre::ensure!(issues.is_empty(), "{issues:?}");
        Ok(())
    }

    // Mutate one real owner at a time. Require the intended refusal, never
    // credit a syntax error or a missing unrelated receipt as a detection.
    fn reject_lifecycle_change(
        source: fn(&mut MemoryLifecycleInputs) -> &mut String,
        original: &str,
        changed: &str,
        expected: &str,
    ) -> Result<()> {
        let mut inputs = memory_lifecycle_inputs(&project_root()?)?;
        let file = source(&mut inputs);
        color_eyre::eyre::ensure!(file.contains(original), "missing fixture anchor: {original}");
        *file = file.replacen(original, changed, 1);
        let issues = memory_source_violations(&inputs)?;
        color_eyre::eyre::ensure!(
            issues.iter().any(|issue| issue.contains(expected)),
            "expected {expected} after changing {original}, got {issues:?}"
        );
        Ok(())
    }

    #[test]
    fn memory_lifecycle_policy_flags_close_delete_conflation() -> Result<()> {
        let close = "self.evict_open_document_session_state(uri);";
        reject_lifecycle_change(
            |s| &mut s.lifecycle,
            close,
            "self.evict_open_document_session_state(uri); self.evict_deleted_file_state(uri);",
            "didClose must not call",
        )?;
        reject_lifecycle_change(
            |s| &mut s.lifecycle,
            close,
            r#"let _ = "self.evict_open_document_session_state(uri)";"#,
            "didClose must call",
        )?;
        for call in ["self.evict_deleted_file_state(&uri);", "self.evict_deleted_file_state(uri);"]
        {
            reject_lifecycle_change(
                |s| &mut s.workspace,
                call,
                &format!("// {call}"),
                "delete paths must use deleted-file eviction",
            )?;
        }
        Ok(())
    }

    #[test]
    fn memory_lifecycle_policy_follows_change_cancellation() -> Result<()> {
        for (original, changed) in [
            ("self.handle_did_change_with_version_policy(params,", "self.another_policy(params,"),
            (
                "self.cancel_document_streams_for_change(uri, incoming_version_i64, allow_same_version);",
                "fn decoy() { self.cancel_document_streams_for_change(uri, incoming_version_i64, allow_same_version); }",
            ),
            ("for key in Self::uri_key_variants(uri)", "for key in [uri]"),
            ("cancel_for_uri_version(&key, version)", "cancel_for_uri_version(uri, version)"),
            ("self.stream_sessions().cancel_for_uri(&key);", ""),
        ] {
            reject_lifecycle_change(|s| &mut s.text_sync, original, changed, "sweep URI variants")?;
        }
        reject_lifecycle_change(
            |s| &mut s.text_sync,
            "self.prepare_did_change_admission(Some(&params))?;",
            "self.prepare_did_change_admission(Some(&params))?; self.stream_sessions().cancel_for_uri(uri);",
            "raw URI",
        )
    }

    #[test]
    fn memory_lifecycle_policy_flags_missing_background_index_generation_guard() -> Result<()> {
        for (original, changed, expected) in [
            (
                "let transition = indexing_transition_lock.lock();",
                "let transition = ();",
                "didOpen background",
            ),
            (
                "Arc::new(AtomicU32::new(FIRST_ACCEPTED_DOCUMENT_GENERATION.get()))",
                "Arc::new(AtomicU32::new(0))",
                "didOpen background",
            ),
            (
                "let committed = if document_generation_still_current(",
                "let committed = if !document_generation_still_current(",
                "didOpen background",
            ),
            (
                "SourceCommit::new(FIRST_ACCEPTED_DOCUMENT_GENERATION)",
                "SourceCommit::new(other)",
                "didOpen background",
            ),
            (
                "if !document_generation_still_current(",
                "if document_generation_still_current(",
                "didChange background",
            ),
            (
                "let expected_generation = ticket.generation;",
                "let expected_generation = 0;",
                "didChange background",
            ),
            (
                "self.run_post_parse_side_effects(parse_worker::",
                "self.unrelated(parse_worker::",
                "didChange background",
            ),
            ("Arc::ptr_eq(&doc.generation, generation_handle) &&", "", "stale-generation guards"),
            ("doc.current_generation() == generation", "true", "stale-generation guards"),
        ] {
            reject_lifecycle_change(|s| &mut s.text_sync, original, changed, expected)?;
        }
        reject_lifecycle_change(
            |s| &mut s.runtime_mod,
            "server.run_post_parse_side_effects(ticket);",
            "// server.run_post_parse_side_effects(ticket);",
            "didChange background",
        )
    }

    #[test]
    fn memory_lifecycle_policy_requires_live_modules_and_storm_test() -> Result<()> {
        for declaration in ["mod lifecycle;", "mod tests;"] {
            reject_lifecycle_change(
                |s| &mut s.text_sync,
                declaration,
                "mod unrelated;",
                "module registration",
            )?;
        }
        let test = "fn test_did_close_after_change_storm_drains_background_index_tasks";
        reject_lifecycle_change(
            |s| &mut s.text_sync_tests,
            &format!("#[test]\n{test}"),
            test,
            "change-storm background index regression",
        )?;
        for changed in ["fn different_test", &format!("#[ignore = \"fixture (#19779)\"] {test}")] {
            reject_lifecycle_change(
                |s| &mut s.text_sync_tests,
                test,
                changed,
                "change-storm background index regression",
            )?;
        }
        Ok(())
    }

    #[test]
    fn memory_lifecycle_policy_rejects_nested_delete_calls() -> Result<()> {
        let close = "self.evict_open_document_session_state(uri);";
        for deletion in [
            "std::iter::once(uri).for_each(|key| self.evict_deleted_file_state(key));",
            "Self::evict_deleted_file_state(self, uri);",
        ] {
            reject_lifecycle_change(
                |s| &mut s.lifecycle,
                close,
                &format!("{close} {deletion}"),
                "didClose must not call",
            )?;
        }
        Ok(())
    }

    #[test]
    fn memory_lifecycle_policy_rejects_nested_raw_cancellation() -> Result<()> {
        let sweep = "self.cancel_document_streams_for_change(uri, incoming_version_i64, allow_same_version);";
        for raw in [
            "std::iter::once(uri).for_each(|key| self.stream_sessions().cancel_for_uri(key));",
            "crate::runtime::stream_session::StreamSessionManager::cancel_for_uri_version(self.stream_sessions(), uri, 0);",
        ] {
            reject_lifecycle_change(
                |s| &mut s.text_sync,
                sweep,
                &format!("{sweep} {raw}"),
                "raw URI",
            )?;
        }
        Ok(())
    }

    #[test]
    fn memory_lifecycle_policy_rejects_guarded_delete_branch() -> Result<()> {
        reject_lifecycle_change(
            |s| &mut s.workspace,
            "FileChangeType::DELETED => {",
            "FileChangeType::DELETED if false => {",
            "watched-file delete branch",
        )
    }

    #[test]
    fn memory_lifecycle_policy_rejects_unreachable_calls() -> Result<()> {
        let close = "self.evict_open_document_session_state(uri);";
        for dead in [
            format!("if false {{ {close} }}"),
            format!("let _unused = || {{ {close} }};"),
            format!("if true {{}} else {{ {close} }}"),
        ] {
            reject_lifecycle_change(|s| &mut s.lifecycle, close, &dead, "didClose must call")?;
        }
        let sweep = "self.cancel_document_streams_for_change(uri, incoming_version_i64, allow_same_version);";
        reject_lifecycle_change(
            |s| &mut s.text_sync,
            sweep,
            &format!("if false {{ {sweep} }}"),
            "sweep URI variants",
        )
    }

    #[test]
    fn memory_lifecycle_policy_rejects_worker_guard_bypass() -> Result<()> {
        let mut inputs = memory_lifecycle_inputs(&project_root()?)?;
        // didOpen takes the same lock. Mutate only the published parse worker.
        let worker = "fn run_post_parse_side_effects(";
        let (prefix, publication) = inputs
            .text_sync
            .split_once(worker)
            .ok_or_else(|| color_eyre::eyre::eyre!("missing post-parse owner"))?;
        let lock = "let transition = indexing_transition_lock.lock();";
        let bypass = format!("{lock} if settle_notified_by_worker {{ return Some(transition); }}");
        inputs.text_sync = format!("{prefix}{worker}{}", publication.replacen(lock, &bypass, 1));
        let issues = memory_source_violations(&inputs)?;
        color_eyre::eyre::ensure!(
            matches!(issues.as_slice(), [only] if only.starts_with("didChange background")),
            "expected only didChange worker guard failure, got {issues:?}"
        );
        Ok(())
    }

    #[test]
    fn memory_lifecycle_policy_requires_storm_drain_assertion() -> Result<()> {
        let check =
            r#"assert_eq!(after.pending_index_tasks, 0, "background indexing tasks must drain");"#;
        for replacement in ["", &format!("if false {{ {check} }}")] {
            reject_lifecycle_change(
                |s| &mut s.text_sync_tests,
                check,
                replacement,
                "change-storm background index regression",
            )?;
        }
        Ok(())
    }

    #[test]
    fn memory_lifecycle_policy_flags_missing_inventory_pressure_signal() {
        let inventory = r#"
            ## Current Inventory

            | Owner | State | Key type | Byte-risk | Bounds and cleanup | Regression test or receipt |
            |-------|-------|----------|-----------|--------------------|----------------------------|
            | `LspServer` | Open documents | URI | Source text | Close/delete cleanup | close/delete test |

            ## Review Checklist

            - Is there a regression test?
        "#;

        let violations = retained_state_inventory_violations(inventory);
        assert!(
            violations.iter().any(|v| v.contains("pressure counter or retained-process signal")),
            "expected missing pressure-signal requirement violation, got {violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.contains("pressure counter or signal column")),
            "expected missing pressure-signal column violation, got {violations:?}"
        );
    }

    #[test]
    fn retained_owner_drift_detects_added_storage_patterns() {
        let diff = r#"
diff --git a/crates/perl-lsp-rs/src/runtime/example.rs b/crates/perl-lsp-rs/src/runtime/example.rs
index 0000000..1111111 100644
--- a/crates/perl-lsp-rs/src/runtime/example.rs
+++ b/crates/perl-lsp-rs/src/runtime/example.rs
@@ -1,0 +1,4 @@
+use std::collections::HashMap;
+let cache = Arc<Mutex<HashMap<String, String>>>;
+// HashMap in comments should not be counted after parsing added lines
+tokio::spawn(async move {});
"#;
        let changed_files = vec!["crates/perl-lsp-rs/src/runtime/example.rs".to_string()];
        let added_lines = parse_added_lines_by_file(diff);
        let findings = retained_owner_findings(&changed_files, &added_lines);

        assert!(
            findings.iter().any(|finding| finding.pattern == "HashMap"),
            "expected HashMap finding, got {findings:?}"
        );
        assert!(
            findings.iter().any(|finding| finding.pattern == "Arc<Mutex<"),
            "expected Arc<Mutex< finding, got {findings:?}"
        );
        assert!(
            findings.iter().any(|finding| finding.pattern == "tokio::spawn"),
            "expected tokio::spawn finding, got {findings:?}"
        );
        assert!(
            findings.iter().all(|finding| finding.sensitive_path),
            "runtime findings should be memory-sensitive: {findings:?}"
        );
        assert_eq!(
            findings.iter().filter(|finding| finding.line.contains("comments")).count(),
            0,
            "comment-only retained-owner mentions should not be findings"
        );
    }

    #[test]
    fn retained_owner_drift_notes_inventory_updates() {
        let changed_files = vec![
            "crates/perl-dap/src/session.rs".to_string(),
            RETAINED_STATE_INVENTORY.to_string(),
        ];

        assert!(inventory_was_changed(&changed_files));
        assert!(is_memory_sensitive_path("crates/perl-dap/src/session.rs"));
        assert!(!is_memory_sensitive_path("docs/large-workspaces/example.md"));
    }
}
