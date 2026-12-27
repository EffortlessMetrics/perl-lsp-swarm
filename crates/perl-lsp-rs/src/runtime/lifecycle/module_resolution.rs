//! Module path resolution
//!
//! Handles resolution of Perl module names to file paths.

#[cfg(test)]
use super::super::*;
use super::super::{LspServer, MessageType, md5, normalize_package_separator};
use perl_module::{
    ModuleUriResolution, build_effective_inc_roots,
    collect_module_uri_candidates_with_effective_inc,
    resolve_module_path as resolve_workspace_module_path, resolve_module_uri_with_effective_inc,
};
use perl_module::{UseLibPath, resolve_use_lib_paths_from_source};
use perl_parser_core::hir::{IncRootAction, lower_ast};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const MODULE_AMBIGUITY_IDENTITY_CAP: usize = 128;
const MODULE_RESOLUTION_NEGATIVE_CACHE_CAP: usize = 4096;

#[cfg(test)]
thread_local! {
    static RESOLVE_URI_PROOF_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RESOLVE_URI_PROOF_RESULTS: std::cell::RefCell<std::collections::VecDeque<ModuleUriResolution>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

#[cfg(test)]
pub(crate) fn reset_resolve_uri_proof_calls() {
    RESOLVE_URI_PROOF_CALLS.with(|calls| calls.set(0));
}

#[cfg(test)]
pub(crate) fn resolve_uri_proof_calls() -> usize {
    RESOLVE_URI_PROOF_CALLS.with(std::cell::Cell::get)
}

/// Session-local negative cache for unresolvable module names (#18776).
///
/// Records `(module, effective-@INC fingerprint)` pairs after a completed
/// `NotFound` miss so repeated consumers (diagnostics, hover, navigation) do
/// not re-pay filesystem traversal for the same absent import. Budget-exhausted
/// `TimedOut` results are not cached so a later attempt can succeed.
#[derive(Default)]
pub(crate) struct ModuleResolutionNegativeCache {
    entries: parking_lot::Mutex<HashSet<ModuleResolutionNegativeCacheKey>>,
    timeout_logged: parking_lot::Mutex<HashSet<String>>,
}

#[derive(Hash, PartialEq, Eq)]
struct ModuleResolutionNegativeCacheKey {
    module: String,
    inc_fingerprint: u64,
}

impl ModuleResolutionNegativeCache {
    pub(crate) fn is_absent(&self, module_name: &str, inc_fingerprint: u64) -> bool {
        let key = ModuleResolutionNegativeCacheKey {
            module: canonical_module_cache_name(module_name),
            inc_fingerprint,
        };
        self.entries.lock().contains(&key)
    }

    pub(crate) fn record_absent(&self, module_name: &str, inc_fingerprint: u64) {
        let key = ModuleResolutionNegativeCacheKey {
            module: canonical_module_cache_name(module_name),
            inc_fingerprint,
        };
        let mut entries = self.entries.lock();
        if entries.len() >= MODULE_RESOLUTION_NEGATIVE_CACHE_CAP && !entries.contains(&key) {
            entries.clear();
        }
        entries.insert(key);
    }

    pub(crate) fn should_log_timeout(&self, module_name: &str) -> bool {
        let canonical = canonical_module_cache_name(module_name);
        let mut logged = self.timeout_logged.lock();
        if logged.contains(&canonical) {
            false
        } else {
            logged.insert(canonical);
            true
        }
    }

    pub(crate) fn clear(&self) {
        self.entries.lock().clear();
    }
}

pub(crate) fn uri_may_affect_module_resolution(uri: &str) -> bool {
    uri.rsplit_once('.').is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("pm"))
}

fn open_document_uri_matches_module_relative_path(uri: &str, relative_path: &str) -> bool {
    if relative_path.is_empty() {
        return false;
    }

    let normalized_uri = uri.replace('\\', "/");
    let normalized_relative_path = relative_path.replace('\\', "/");
    normalized_uri
        .strip_suffix(&normalized_relative_path)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
}

fn open_documents_can_satisfy_module(module_name: &str, open_document_uris: &[String]) -> bool {
    let relative_path = perl_module::module_name_to_path(module_name);
    open_document_uris
        .iter()
        .any(|uri| open_document_uri_matches_module_relative_path(uri, &relative_path))
}

fn canonical_module_cache_name(module_name: &str) -> String {
    let relative_path = perl_module::module_name_to_path(module_name);
    perl_module::module_path_to_name(&relative_path)
}

/// Spell a module found outside the caller's folder under whichever other
/// workspace folder holds it, as the client opened that folder (#19930).
///
/// Only an absolute include root leads out of the caller's folder. The first one
/// that has the module is the same with every folder in view, so asking again
/// names the same file and changes its spelling only.
fn spelled_under_any_folder(
    module_name: &str,
    uri: String,
    own_folder_uri: &str,
    workspace_folder_uris: &[String],
    effective_roots: &[perl_module::IncRoot],
    timeout: Duration,
) -> String {
    let path = crate::runtime::source_path_from_uri(&uri);
    let own_folder = crate::runtime::source_path_from_uri(own_folder_uri);
    let in_own_folder =
        path.zip(own_folder).is_some_and(|(path, own_folder)| path.starts_with(own_folder));
    if in_own_folder || workspace_folder_uris.iter().all(|folder| folder == own_folder_uri) {
        return uri;
    }
    let absolute_roots: Vec<_> =
        effective_roots.iter().filter(|root| root.path.is_absolute()).cloned().collect();
    match resolve_module_uri_with_effective_inc(
        module_name,
        &[],
        workspace_folder_uris,
        &absolute_roots,
        timeout,
    ) {
        ModuleUriResolution::Resolved(spelled) => spelled,
        ModuleUriResolution::NotFound | ModuleUriResolution::TimedOut => uri,
    }
}

/// Resolve `module_name` as Perl would for a document in `own_folder_uri`,
/// then widen to the rest of the editor session (#19838).
///
/// Perl walks one `@INC`: relative roots belong to the caller's own folder, and
/// an open editor tab changes nothing. Only when that finds no file do open
/// documents (such as an unsaved new module) and the other workspace folders
/// get a say.
fn resolve_module_uri_for_folder(
    module_name: &str,
    own_folder_uri: &str,
    open_document_uris: &[String],
    workspace_folder_uris: &[String],
    effective_roots: &[perl_module::IncRoot],
    timeout: Duration,
) -> ModuleUriResolution {
    let has_open_match = open_documents_can_satisfy_module(module_name, open_document_uris);
    let own_folder = [own_folder_uri.to_string()];
    let own = resolve_module_uri_with_effective_inc(
        module_name,
        &[],
        &own_folder,
        effective_roots,
        timeout,
    );
    match own {
        ModuleUriResolution::Resolved(uri) => {
            let uri = spelled_under_any_folder(
                module_name,
                uri,
                own_folder_uri,
                workspace_folder_uris,
                effective_roots,
                timeout,
            );
            // Keep the client's spelling when it already has this file open, also
            // when the project was opened through a symlink. Only documents named
            // like the module touch the filesystem.
            let real_path = |uri: &str| {
                let path = crate::runtime::source_path_from_uri(uri)?;
                Some(std::fs::canonicalize(&path).unwrap_or(path))
            };
            // The file can be open under both spellings, and then the resolved one stands.
            if open_document_uris.contains(&uri) {
                return ModuleUriResolution::Resolved(uri);
            }
            let relative_path = perl_module::module_name_to_path(module_name);
            let resolved_path = has_open_match.then(|| real_path(&uri)).flatten();
            let open = open_document_uris.iter().find(|open| {
                open_document_uri_matches_module_relative_path(open, &relative_path)
                    && resolved_path.is_some()
                    && real_path(open) == resolved_path
            });
            return ModuleUriResolution::Resolved(open.cloned().unwrap_or(uri));
        }
        // Matching an open document needs no filesystem budget.
        ModuleUriResolution::TimedOut if !has_open_match => return ModuleUriResolution::TimedOut,
        ModuleUriResolution::TimedOut | ModuleUriResolution::NotFound => {}
    }
    if !has_open_match && workspace_folder_uris.iter().all(|folder| folder == own_folder_uri) {
        return ModuleUriResolution::NotFound;
    }
    resolve_module_uri_with_effective_inc(
        module_name,
        open_document_uris,
        workspace_folder_uris,
        effective_roots,
        timeout,
    )
}

fn resolve_module_uri_with_negative_cache_proof(
    module_name: &str,
    own_folder_uri: &str,
    open_document_uris: &[String],
    workspace_folder_uris: &[String],
    effective_roots: &[perl_module::IncRoot],
    timeout: Duration,
) -> ModuleUriResolution {
    #[cfg(test)]
    {
        RESOLVE_URI_PROOF_CALLS.with(|calls| calls.set(calls.get() + 1));
        if let Some(result) =
            RESOLVE_URI_PROOF_RESULTS.with(|results| results.borrow_mut().pop_front())
        {
            return result;
        }
    }
    resolve_module_uri_for_folder(
        module_name,
        own_folder_uri,
        open_document_uris,
        workspace_folder_uris,
        effective_roots,
        timeout,
    )
}

const MODULE_AMBIGUITY_NAME_MAX_BYTES: usize = 256;
const MODULE_AMBIGUITY_WORKER_CAP: usize = 4;
const MODULE_AMBIGUITY_PROCESS_WORKER_CAP: usize = 16;
static MODULE_AMBIGUITY_PROCESS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

fn try_acquire_worker_slot(in_flight: &AtomicUsize, cap: usize) -> bool {
    let mut current = in_flight.load(Ordering::Relaxed);
    loop {
        if current >= cap {
            return false;
        }
        match in_flight.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

/// Bounded, session-local observation state. Entries are pending or notified;
/// a scan that cannot make a completed ambiguity claim releases its entry.
#[derive(Default)]
pub(crate) struct ModuleAmbiguityNoticeState {
    identities: parking_lot::Mutex<HashSet<String>>,
    in_flight: AtomicUsize,
}

struct ModuleAmbiguityReservation {
    state: Arc<ModuleAmbiguityNoticeState>,
    retained_name: String,
    notified: bool,
}

impl ModuleAmbiguityNoticeState {
    fn reserve(self: &Arc<Self>, name: &str) -> Option<ModuleAmbiguityReservation> {
        if name.len() > MODULE_AMBIGUITY_NAME_MAX_BYTES
            || !try_acquire_worker_slot(
                &MODULE_AMBIGUITY_PROCESS_IN_FLIGHT,
                MODULE_AMBIGUITY_PROCESS_WORKER_CAP,
            )
        {
            return None;
        }
        if !try_acquire_worker_slot(&self.in_flight, MODULE_AMBIGUITY_WORKER_CAP) {
            MODULE_AMBIGUITY_PROCESS_IN_FLIGHT.fetch_sub(1, Ordering::Release);
            return None;
        }
        let mut identities = self.identities.lock();
        if identities.contains(name) || identities.len() >= MODULE_AMBIGUITY_IDENTITY_CAP {
            self.in_flight.fetch_sub(1, Ordering::Release);
            MODULE_AMBIGUITY_PROCESS_IN_FLIGHT.fetch_sub(1, Ordering::Release);
            return None;
        }
        let retained_name = name.to_string();
        identities.insert(retained_name.clone());
        Some(ModuleAmbiguityReservation { state: Arc::clone(self), retained_name, notified: false })
    }
}

impl Drop for ModuleAmbiguityReservation {
    fn drop(&mut self) {
        if !self.notified {
            self.state.identities.lock().remove(&self.retained_name);
        }
        self.state.in_flight.fetch_sub(1, Ordering::Release);
        MODULE_AMBIGUITY_PROCESS_IN_FLIGHT.fetch_sub(1, Ordering::Release);
    }
}

#[derive(Hash, PartialEq, Eq)]
enum ReportedFileIdentity {
    Physical(PathBuf),
    Uri(String),
}

fn distinct_report_uris(report: &perl_module::ModuleUriCandidateReport) -> Vec<String> {
    let mut seen = HashSet::new();
    report
        .candidates
        .iter()
        .filter_map(|candidate| {
            let identity = url::Url::parse(&candidate.uri)
                .ok()
                .filter(|url| url.scheme() == "file")
                .and_then(|url| url.to_file_path().ok())
                .and_then(|path| std::fs::canonicalize(path).ok())
                .map_or_else(
                    || ReportedFileIdentity::Uri(candidate.uri.clone()),
                    ReportedFileIdentity::Physical,
                );
            seen.insert(identity).then(|| candidate.uri.clone())
        })
        .collect()
}

struct ModuleAmbiguityObservation {
    module_name: String,
    selected: String,
    open_document_uris: Vec<String>,
    workspace_folder_uris: Vec<String>,
    effective_roots: Vec<perl_module::IncRoot>,
    timeout: Duration,
    outbound: crate::runtime::outbound::WeakOutboundSender,
    reservation: ModuleAmbiguityReservation,
    #[cfg(test)]
    probe_gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}

impl ModuleAmbiguityObservation {
    fn run(mut self) {
        #[cfg(test)]
        if let Some((entered, resume)) = self.probe_gate.take() {
            let _ = entered.send(());
            let _ = resume.recv();
        }
        let mut report = collect_module_uri_candidates_with_effective_inc(
            &self.module_name,
            &self.open_document_uris,
            &self.workspace_folder_uris,
            &self.effective_roots,
            self.timeout,
        );
        // The selection follows the caller's folder first, so it need not lead
        // this session-wide report. It must still be one of the candidates.
        if report.timed_out {
            return;
        }
        let Some(selected) =
            report.candidates.iter().position(|candidate| candidate.uri == self.selected)
        else {
            return;
        };
        report.candidates[..=selected].rotate_right(1);
        let distinct = distinct_report_uris(&report);
        if distinct.len() < 2 {
            return;
        }
        let shadowed = distinct.iter().skip(1).map(String::as_str).collect::<Vec<_>>().join(", ");
        let message = format!(
            "Module '{}' has multiple definition targets. Selected: {}; shadowed: {}",
            report.module_name, self.selected, shadowed
        );
        let params = serde_json::json!({"type": MessageType::Info as i32, "message": message});
        match self.outbound.send_notification("window/logMessage", params) {
            Ok(()) => self.reservation.notified = true,
            Err(error) => tracing::debug!(%error, "Module ambiguity notice unavailable"),
        }
    }
}

/// Runtime-owned cache for compiler-backed `use lib` recovery paths.
///
/// There is one active entry per document scope. Replacing the entry on a
/// generation, content, workspace-root, or document-directory change keeps
/// memory bounded while ensuring edits and `FindBin` contexts cannot reuse a
/// stale path set.
#[derive(Default)]
pub(crate) struct UseLibHirCache {
    entries: HashMap<Option<String>, UseLibHirCacheEntry>,
}

#[derive(PartialEq, Eq)]
struct UseLibHirCacheFingerprint {
    generation: Option<u32>,
    text_digest: [u8; 16],
    workspace_root: PathBuf,
    file_dir: Option<PathBuf>,
}

struct UseLibHirCacheEntry {
    fingerprint: UseLibHirCacheFingerprint,
    facts: Vec<UseLibHirFact>,
}

#[derive(Clone)]
struct UseLibHirFact {
    path: UseLibPath,
    action: IncRootAction,
    offset: usize,
}

/// A single resolution scope representing a workspace folder's search context.
///
/// Each workspace folder contributes its own include paths and system @INC
/// configuration to module resolution.
#[derive(Debug, Clone)]
pub struct ResolutionScope {
    /// The URI of workspace folder for this scope
    pub folder_uri: String,
    /// Include paths configured for this folder
    pub include_paths: Vec<String>,
    /// Whether to search system @INC for this scope
    pub use_system_inc: bool,
}

/// Unified resolution context for module resolution operations.
///
/// Provides ordered search scopes for consistent module resolution across
/// all LSP features (navigation, hover, completion, etc.).
#[derive(Debug, Clone)]
pub struct ResolutionContext {
    /// The document URI being resolved (if any)
    pub doc_uri: Option<String>,
    /// Ordered search scopes (current folder first, then others)
    pub search_scopes: Vec<ResolutionScope>,
}

/// Prepend `use lib` paths extracted from `doc_text` to `include_paths`.
///
/// The extra paths are scoped to this resolution pass only and are searched
/// ahead of the configured workspace paths.
/// Paths are scoped to this call only — `workspace_config.include_paths` is never mutated.
fn prepend_use_lib_paths(
    server: &LspServer,
    include_paths: &mut Vec<String>,
    doc_text: &str,
    workspace_root: &std::path::Path,
    file_dir: Option<&std::path::Path>,
    doc_uri: Option<&str>,
) {
    let mut dynamic = resolve_use_lib_paths_from_source(doc_text, workspace_root, file_dir);
    // The source extractor covers ordinary static `use lib`/`no lib` syntax
    // without reparsing the document. Fall back to HIR only for recovery forms
    // that the source scanner could not recover; this keeps the legacy resolver
    // cheap while retaining compiler-backed roots where they add information.
    if dynamic.is_empty() {
        dynamic =
            server.cached_hir_use_lib_paths(doc_uri, doc_text, workspace_root, file_dir, None);
    }

    // Keep the resolver's precedence and deduplication policy in one place.
    // Source-derived paths preserve compatibility for recovery-only and FindBin
    // forms, while HIR remains the fallback for syntax the scanner cannot see.
    if !dynamic.is_empty() {
        let roots = build_effective_inc_roots(include_paths, &[], false, &dynamic, &[]);
        include_paths.clear();
        include_paths
            .extend(roots.into_iter().map(|root| root.path.to_string_lossy().into_owned()));
    }

    // Keep configured/system include paths untouched in this legacy method:
    // without a request offset, a later `no lib` must not cancel a root while
    // resolving an earlier use/import in the same document.
}

impl LspServer {
    pub(crate) fn evict_use_lib_hir_cache(&self, uri: &str) {
        let mut cache = self.use_lib_hir_cache.lock();
        cache.entries.remove(&Some(self.normalize_uri_key(uri)));
    }

    pub(crate) fn cached_hir_use_lib_paths(
        &self,
        doc_uri: Option<&str>,
        doc_text: &str,
        workspace_root: &Path,
        file_dir: Option<&Path>,
        doc_offset: Option<usize>,
    ) -> Vec<String> {
        self.cached_hir_use_lib_paths_and_cancelled(
            doc_uri,
            doc_text,
            workspace_root,
            file_dir,
            doc_offset,
        )
        .0
    }

    pub(crate) fn cached_hir_use_lib_paths_and_cancelled(
        &self,
        doc_uri: Option<&str>,
        doc_text: &str,
        workspace_root: &Path,
        file_dir: Option<&Path>,
        doc_offset: Option<usize>,
    ) -> (Vec<String>, HashSet<String>) {
        let scope = doc_uri.map(|uri| self.normalize_uri_key(uri));
        let fingerprint = UseLibHirCacheFingerprint {
            generation: doc_uri.and_then(|uri| self.document_generation(uri)),
            text_digest: md5::compute(doc_text).0,
            workspace_root: workspace_root.to_path_buf(),
            file_dir: file_dir.map(Path::to_path_buf),
        };

        {
            let cache = self.use_lib_hir_cache.lock();
            if let Some(entry) = cache.entries.get(&scope)
                && entry.fingerprint == fingerprint
            {
                return resolve_hir_use_lib_paths_and_cancelled(
                    &entry.facts,
                    workspace_root,
                    file_dir,
                    doc_offset,
                );
            }
        }

        let facts = hir_use_lib_facts(doc_text);
        let mut cache = self.use_lib_hir_cache.lock();
        cache.entries.insert(scope, UseLibHirCacheEntry { fingerprint, facts: facts.clone() });
        resolve_hir_use_lib_paths_and_cancelled(&facts, workspace_root, file_dir, doc_offset)
    }
}

#[cfg(test)]
fn hir_use_lib_paths(
    doc_text: &str,
    workspace_root: &std::path::Path,
    file_dir: Option<&std::path::Path>,
) -> Vec<String> {
    let facts = hir_use_lib_facts(doc_text);
    resolve_hir_use_lib_paths_and_cancelled(&facts, workspace_root, file_dir, None).0
}

fn hir_use_lib_facts(doc_text: &str) -> Vec<UseLibHirFact> {
    let mut parser = perl_parser_core::Parser::new(doc_text);
    let output = parser.parse_with_recovery();
    let hir = lower_ast(&output.ast);
    let mut facts = Vec::new();

    for fact in hir.compile_environment.inc_roots {
        if fact.kind != perl_parser_core::hir::IncRootKind::UseLib {
            continue;
        }
        let Some(use_lib_path) = hir_use_lib_path(fact.path) else {
            continue;
        };
        facts.push(UseLibHirFact {
            path: use_lib_path,
            action: fact.action,
            offset: fact.range.start,
        });
    }

    facts
}

fn resolve_hir_use_lib_paths_and_cancelled(
    facts: &[UseLibHirFact],
    workspace_root: &Path,
    file_dir: Option<&Path>,
    doc_offset: Option<usize>,
) -> (Vec<String>, HashSet<String>) {
    let mut paths = Vec::new();
    let mut cancelled_paths = HashSet::new();

    for fact in facts {
        if doc_offset.is_some_and(|offset| fact.offset > offset) {
            continue;
        }

        let resolved = perl_module::resolve_use_lib_paths(
            std::slice::from_ref(&fact.path),
            workspace_root,
            file_dir,
        );
        if fact.action == IncRootAction::Remove
            && doc_offset.is_none_or(|offset| fact.offset < offset)
        {
            cancelled_paths.extend(resolved.iter().cloned());
        }

        match fact.action {
            IncRootAction::Add => {
                for path in resolved.into_iter().rev() {
                    paths.retain(|existing| existing != &path);
                    paths.insert(0, path);
                }
            }
            IncRootAction::Remove => {
                for path in resolved {
                    paths.retain(|existing| existing != &path);
                }
            }
            _ => {}
        }
    }

    (paths, cancelled_paths)
}

fn hir_use_lib_path(path: String) -> Option<UseLibPath> {
    let path = decode_hir_quote_like_path(&path)?;
    const FINDBIN_PREFIXES: [&str; 8] = [
        "$FindBin::Bin",
        "$FindBin::RealBin",
        "${FindBin::Bin}",
        "${FindBin::RealBin}",
        "$Bin",
        "$RealBin",
        "${Bin}",
        "${RealBin}",
    ];

    for prefix in FINDBIN_PREFIXES {
        if let Some(rest) = path.strip_prefix(prefix) {
            if rest
                .chars()
                .next()
                .is_some_and(|character| character.is_alphanumeric() || character == '_')
            {
                continue;
            }
            return Some(UseLibPath {
                path: rest.strip_prefix('/').unwrap_or(rest).to_string(),
                from_findbin: true,
            });
        }
    }

    if path.is_empty() || path.chars().any(|character| matches!(character, '$' | '@' | '%')) {
        return None;
    }

    Some(UseLibPath { path, from_findbin: false })
}

fn decode_hir_quote_like_path(path: &str) -> Option<String> {
    let Some(rest) = path.strip_prefix("qq").or_else(|| path.strip_prefix('q')) else {
        return Some(path.to_string());
    };

    let delimiter = rest.chars().next()?;
    if delimiter.is_alphanumeric() || delimiter.is_whitespace() {
        return Some(path.to_string());
    }
    let closing = match delimiter {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        delimiter => delimiter,
    };
    let body = &rest[delimiter.len_utf8()..];
    let paired = delimiter != closing;
    let mut depth = usize::from(paired);
    let mut escaped = false;
    let mut end = None;
    for (index, character) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if paired && character == delimiter {
            depth += 1;
        } else if character == closing {
            if !paired {
                end = Some(index);
                break;
            }
            depth -= 1;
            if depth == 0 {
                end = Some(index);
                break;
            }
        }
    }
    let end = end?;
    let suffix = &body[end + closing.len_utf8()..];
    if !suffix.is_empty() {
        return None;
    }
    Some(unescape_hir_quote_like_body(&body[..end], delimiter, closing))
}

fn unescape_hir_quote_like_body(body: &str, delimiter: char, closing: char) -> String {
    let mut decoded = String::with_capacity(body.len());
    let mut escaped = false;
    for character in body.chars() {
        if escaped {
            if character != '\\' && character != delimiter && character != closing {
                decoded.push('\\');
            }
            decoded.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else {
            decoded.push(character);
        }
    }
    if escaped {
        decoded.push('\\');
    }
    decoded
}

fn workspace_root_for_doc(workspace_folders: &[String], doc_uri: Option<&str>) -> Option<PathBuf> {
    let doc_path = doc_uri.and_then(super::super::source_path_from_uri);

    if let Some(doc_path) = doc_path {
        let mut best_match: Option<(PathBuf, usize)> = None;
        for folder in workspace_folders {
            let Some(candidate) = super::super::source_path_from_uri(folder) else {
                continue;
            };
            if doc_path.starts_with(&candidate) {
                let depth = candidate.components().count();
                match &best_match {
                    Some((_, best_depth)) if *best_depth >= depth => {}
                    _ => best_match = Some((candidate, depth)),
                }
            }
        }
        if let Some((best, _)) = best_match {
            return Some(best);
        }
    }

    workspace_folders.first().and_then(|u| super::super::source_path_from_uri(u))
}

fn workspace_config_for_doc(
    server: &LspServer,
    doc_uri: Option<&str>,
) -> perl_lsp_rs_core::config::WorkspaceConfig {
    if let Some(uri) = doc_uri
        && let Some(config) = server.config_for_doc(uri)
    {
        return config;
    }
    server.workspace_config.lock().clone()
}

fn resolution_root(server: &LspServer, doc_uri: Option<&str>) -> Option<PathBuf> {
    let workspace_folders = server.workspace_folders.lock().clone();
    let workspace_folder_uris: Vec<String> =
        workspace_folders.iter().map(|f| f.uri.clone()).collect();
    workspace_root_for_doc(&workspace_folder_uris, doc_uri)
        .or_else(|| server.root_path.lock().clone())
}

fn append_system_inc_paths(
    config: &mut perl_lsp_rs_core::config::WorkspaceConfig,
    include_paths: &mut Vec<String>,
) {
    if !config.use_system_inc {
        return;
    }

    append_system_inc_paths_from(config.get_system_inc(), include_paths);
}

fn append_system_inc_paths_from(system_paths: &[PathBuf], include_paths: &mut Vec<String>) {
    let mut seen: HashSet<String> = include_paths
        .iter()
        .map(|existing| normalized_inc_key(std::path::Path::new(existing)))
        .collect();

    for path in system_paths {
        let normalized = normalized_inc_key(path);
        if normalized == "." {
            continue;
        }

        if seen.insert(normalized) {
            include_paths.push(path.to_string_lossy().to_string());
        }
    }
}

fn normalized_inc_key(path: &std::path::Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    // Preserve the trailing separator on root forms: POSIX "/" and Windows
    // drive roots ("C:/") keep theirs, so a drive root never collapses into
    // the drive-RELATIVE path ("C:" — the drive's current directory, a
    // different location entirely). Trimming it made the two dedupe as one
    // include path (#11840 review).
    let is_root_form = normalized == "/"
        || (normalized.len() == 3 && normalized.as_bytes()[1] == b':' && normalized.ends_with('/'));
    if is_root_form { normalized } else { normalized.trim_end_matches('/').to_string() }
}

impl LspServer {
    /// Enhanced module path resolver using workspace configuration and optional document text.
    ///
    /// When `doc_text` is provided, `use lib` paths extracted from it are prepended to the
    /// include path list for this call only (no global state mutation).
    ///
    /// Use `resolve_module_path_with_uri` when a document URI is available so that
    /// `FindBin`-relative paths are resolved against the document's directory.
    #[allow(dead_code)] // Used by tests and available for callers without a document URI
    pub(crate) fn resolve_module_path(
        &self,
        module: &str,
        doc_text: Option<&str>,
    ) -> Option<PathBuf> {
        let root = match resolution_root(self, None) {
            Some(r) => r,
            None => {
                if !self.root_undetected_shown.fetch_or(true, Ordering::SeqCst) {
                    self.show_message_or_log(
                        MessageType::Warning,
                        "Perl LSP: workspace root not detected — module resolution disabled. \
                         To enable: open the project folder in your editor (File > Open Folder) \
                         rather than individual files. This warning appears once per server session.",
                    );
                }
                return None;
            }
        };

        let mut config = workspace_config_for_doc(self, None);
        let perl5lib_paths = std::env::var("PERL5LIB")
            .map(|v| perl_lsp_rs_core::config::WorkspaceConfig::parse_perl5lib(&v))
            .unwrap_or_default();
        let mut include_paths = config.effective_include_paths(&perl5lib_paths);
        append_system_inc_paths(&mut config, &mut include_paths);

        if let Some(text) = doc_text {
            prepend_use_lib_paths(self, &mut include_paths, text, &root, None, None);
        }

        resolve_workspace_module_path(&root, module, &include_paths)
    }

    /// Resolve module path with document URI for FindBin support.
    ///
    /// Like `resolve_module_path` but also accepts the document URI so that
    /// `$FindBin::Bin`-relative paths are resolved against the document's directory.
    pub(crate) fn resolve_module_path_with_uri(
        &self,
        module: &str,
        doc_text: Option<&str>,
        doc_uri: Option<&str>,
    ) -> Option<PathBuf> {
        let root = match resolution_root(self, doc_uri) {
            Some(r) => r,
            None => {
                if !self.root_undetected_shown.fetch_or(true, Ordering::SeqCst) {
                    self.show_message_or_log(
                        MessageType::Warning,
                        "Perl LSP: workspace root not detected — module resolution disabled. \
                         To enable: open the project folder in your editor (File > Open Folder) \
                         rather than individual files. This warning appears once per server session.",
                    );
                }
                return None;
            }
        };

        let mut config = workspace_config_for_doc(self, doc_uri);
        let perl5lib_paths = std::env::var("PERL5LIB")
            .map(|v| perl_lsp_rs_core::config::WorkspaceConfig::parse_perl5lib(&v))
            .unwrap_or_default();
        let mut include_paths = config.effective_include_paths(&perl5lib_paths);
        append_system_inc_paths(&mut config, &mut include_paths);

        if let Some(text) = doc_text {
            let file_dir = doc_uri
                .and_then(super::super::source_path_from_uri)
                .and_then(|p| p.parent().map(|d| d.to_path_buf()));
            if file_dir.is_none() && doc_uri.is_some() {
                tracing::trace!("Module URI resolution failed for doc_uri: {:?}", doc_uri);
            }
            prepend_use_lib_paths(
                self,
                &mut include_paths,
                text,
                &root,
                file_dir.as_deref(),
                doc_uri,
            );
        }

        resolve_workspace_module_path(&root, module, &include_paths)
    }

    /// Resolve an XS bootstrap target to the most likely `.xs` source path.
    ///
    /// XS distributions commonly place native sources either next to the Perl
    /// module file (`lib/Foo/Bar.xs`) or at the dist root as a leaf file
    /// (`Bar.xs`). This helper covers those two high-signal layouts.
    pub(crate) fn resolve_xs_bootstrap_path_with_uri(
        &self,
        module: &str,
        doc_text: Option<&str>,
        doc_uri: Option<&str>,
    ) -> Option<PathBuf> {
        let normalized = normalize_package_separator(module);
        let leaf = normalized.rsplit("::").next()?;

        if let Some(pm_path) = self.resolve_module_path_with_uri(module, doc_text, doc_uri)
            && let Some(parent) = pm_path.parent()
        {
            let sibling = parent.join(format!("{leaf}.xs"));
            if sibling.is_file() {
                return Some(sibling);
            }
        }

        let root = self.root_path.lock().clone()?;
        let root_candidate = root.join(format!("{leaf}.xs"));
        if root_candidate.is_file() {
            return Some(root_candidate);
        }

        None
    }

    /// Resolve a module name with no calling document.
    ///
    /// Production callers know their document and must pass it, because the
    /// caller's workspace folder decides which copy of a module wins (#19838).
    #[cfg(test)]
    pub(crate) fn resolve_module_to_path(&self, module_name: &str) -> Option<String> {
        self.resolve_module_to_path_with_doc(module_name, None, None)
    }

    /// Resolve a module name to a file path URI, with optional document context for `use lib` wiring.
    ///
    /// `doc_text` is scanned for `use lib` statements; matched paths are prepended to
    /// the include list for this call only. `doc_uri` selects the caller's workspace
    /// folder and enables FindBin resolution against the document's directory.
    ///
    /// ## Resolution Precedence Order (deterministic)
    ///
    /// 1. **The caller's own workspace folder**
    ///    - Searched along all effective include roots, ignoring open documents
    ///    - Without a `doc_uri` in a workspace folder, the first folder is used
    ///
    /// 2. **Open Documents**
    ///    - Only when step 1 finds no file, such as for an unsaved new module
    ///
    /// 3. **Workspace Folders** (in initialization order)
    ///    - Relative include paths are resolved against each workspace folder
    ///
    /// The effective include roots are the configured include paths, `PERL5LIB`,
    /// lexical `use lib` paths and, opt-in only, interpreter startup `@INC`:
    /// - Startup `@INC` is disabled by default (network filesystem concern)
    /// - Enable via `workspace.useSystemInc: true` in settings
    /// - Filtered to exclude `.` (current directory) for security
    /// - Distinct from `PERL5LIB`, which is governed by
    ///   `workspace.usePerl5lib` and merged with `includePaths` (see #8493).
    ///
    /// ## Performance Characteristics
    /// - Timeout: Configurable (default 50ms) per pass to prevent blocking
    /// - Returns None on timeout, allowing graceful degradation
    pub(crate) fn resolve_module_to_path_with_doc(
        &self,
        module_name: &str,
        doc_text: Option<&str>,
        doc_uri: Option<&str>,
    ) -> Option<String> {
        self.resolve_module_to_path_with_doc_at_offset(module_name, doc_text, doc_uri, None)
    }

    /// Resolve a module name to a file path URI with optional position-aware lexical context.
    pub(crate) fn resolve_module_to_path_with_doc_at_offset(
        &self,
        module_name: &str,
        doc_text: Option<&str>,
        doc_uri: Option<&str>,
        doc_offset: Option<usize>,
    ) -> Option<String> {
        self.resolve_module_to_path_with_doc_at_offset_for(
            module_name,
            doc_text,
            doc_uri,
            doc_offset,
            false,
        )
    }

    /// Navigation inspects the completed ordered report so a shadowed module
    /// can be announced without changing the first candidate selected by @INC.
    pub(crate) fn resolve_module_for_definition(
        &self,
        module_name: &str,
        doc_text: Option<&str>,
        doc_uri: Option<&str>,
        doc_offset: Option<usize>,
    ) -> Option<String> {
        self.resolve_module_to_path_with_doc_at_offset_for(
            module_name,
            doc_text,
            doc_uri,
            doc_offset,
            true,
        )
    }

    fn resolve_module_to_path_with_doc_at_offset_for(
        &self,
        module_name: &str,
        doc_text: Option<&str>,
        doc_uri: Option<&str>,
        doc_offset: Option<usize>,
        for_definition: bool,
    ) -> Option<String> {
        let workspace_folders = self.workspace_folders.lock().clone();
        let workspace_folder_uris: Vec<String> =
            workspace_folders.iter().map(|f| f.uri.clone()).collect();
        let context = match self.effective_inc_context_for_doc(doc_uri, doc_text, doc_offset) {
            Some(context) => context,
            None => {
                if !self.root_undetected_shown.fetch_or(true, Ordering::SeqCst) {
                    self.show_message_or_log(
                        MessageType::Warning,
                        "Perl LSP: workspace root not detected — module resolution disabled. \
                         To enable: open the project folder in your editor (File > Open Folder) \
                         rather than individual files. This warning appears once per server session.",
                    );
                }
                return None;
            }
        };
        let timeout = Duration::from_millis(context.resolution_timeout_ms);
        let inc_fingerprint = context.negative_cache_fingerprint();
        let own_folder_uri = context.folder_uri.clone().unwrap_or_else(|| {
            url::Url::from_directory_path(&context.root)
                .map_or_else(|()| context.root.to_string_lossy().into_owned(), String::from)
        });

        let open_document_uris: Vec<String> = {
            let documents = self.documents.lock();
            documents
                .keys()
                .filter(|uri| doc_offset.is_none() || context.symbol_uri_reachable(uri))
                .cloned()
                .collect()
        };

        if !open_documents_can_satisfy_module(module_name, &open_document_uris)
            && self.module_resolution_negative_cache.is_absent(module_name, inc_fingerprint)
        {
            return None;
        }

        if for_definition {
            // The request keeps the original first-hit path. Later roots may
            // block inside filesystem metadata beyond the configured timeout.
            let selected = match resolve_module_uri_with_negative_cache_proof(
                module_name,
                &own_folder_uri,
                &open_document_uris,
                &workspace_folder_uris,
                &context.effective_roots,
                timeout,
            ) {
                ModuleUriResolution::Resolved(uri) => uri,
                ModuleUriResolution::TimedOut => {
                    if self.module_resolution_negative_cache.should_log_timeout(module_name) {
                        tracing::warn!("Module resolution timeout for: {}", module_name);
                    }
                    return None;
                }
                ModuleUriResolution::NotFound => {
                    self.module_resolution_negative_cache
                        .record_absent(module_name, inc_fingerprint);
                    return None;
                }
            };

            let canonical_name =
                perl_module::module_path_to_name(&perl_module::module_name_to_path(module_name));
            if let Some(reservation) = self.module_ambiguity_notices.reserve(&canonical_name) {
                let observation = ModuleAmbiguityObservation {
                    module_name: module_name.to_string(),
                    selected: selected.clone(),
                    open_document_uris,
                    workspace_folder_uris,
                    effective_roots: context.effective_roots,
                    timeout,
                    outbound: self.outbound.downgrade(),
                    reservation,
                    #[cfg(test)]
                    probe_gate: self.module_ambiguity_probe_gate.lock().take(),
                };
                let spawn = std::thread::Builder::new()
                    .name("module-ambiguity-observer".to_string())
                    .spawn(move || observation.run());
                if let Err(error) = spawn {
                    tracing::debug!(%error, "Module ambiguity observer unavailable");
                }
            }
            return Some(selected);
        }

        match resolve_module_uri_with_negative_cache_proof(
            module_name,
            &own_folder_uri,
            &open_document_uris,
            &workspace_folder_uris,
            &context.effective_roots,
            timeout,
        ) {
            ModuleUriResolution::Resolved(uri) => Some(uri),
            ModuleUriResolution::TimedOut => {
                if self.module_resolution_negative_cache.should_log_timeout(module_name) {
                    tracing::warn!("Module resolution timeout for: {}", module_name);
                }
                None
            }
            ModuleUriResolution::NotFound => {
                self.module_resolution_negative_cache.record_absent(module_name, inc_fingerprint);
                None
            }
        }
    }

    pub(crate) fn clear_module_resolution_negative_cache(&self) {
        self.module_resolution_negative_cache.clear();
    }

    pub(crate) fn invalidate_module_resolution_negative_cache_for_uri(&self, uri: &str) {
        if uri_may_affect_module_resolution(uri) {
            self.clear_module_resolution_negative_cache();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::workspace_folder::WorkspaceFolderState;
    use crate::state::DocumentState;
    use perl_module::IncRootKind;
    use perl_module::build_effective_inc_roots;
    use std::fs;

    #[test]
    fn definition_returns_before_observation_and_drop_does_not_wait_for_probe() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("lib").join("Delayed.pm");
        std::fs::create_dir_all(module_file.parent().ok_or("missing module parent")?)?;
        std::fs::write(&module_file, "package Delayed; 1;\n")?;
        let workspace_uri =
            url::Url::from_file_path(&workspace).map_err(|_| "failed to create workspace URI")?;
        // The temp root may be a Windows 8.3 alias or sit behind a symlink.
        // The answer keeps the workspace's spelling either way (#19930).
        let expected_uri = perl_uri::fs_path_to_uri(&module_file)?;
        let server = Arc::new(LspServer::new());
        *server.workspace_folders.lock() =
            vec![WorkspaceFolderState::new(workspace_uri.to_string()).with_path(workspace.clone())];
        server.workspace_config.lock().include_paths = vec!["lib".to_string()];

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        *server.module_ambiguity_probe_gate.lock() = Some((entered_tx, resume_rx));
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let request_server = Arc::clone(&server);
        let request = std::thread::spawn(move || {
            let result = request_server.resolve_module_for_definition("Delayed", None, None, None);
            let _ = result_tx.send(result);
        });

        let selected = result_rx.recv_timeout(Duration::from_secs(2));
        let probe_entered = entered_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        if selected.is_err() || !probe_entered {
            let _ = resume_tx.send(());
        }
        let _ = request.join();
        let actual_uri = selected.as_ref().ok().and_then(|outcome| outcome.as_deref());
        if actual_uri != Some(expected_uri.as_str()) || !probe_entered {
            let _ = resume_tx.send(());
            return Err(format!(
                "definition must return {expected_uri} while the observer is blocked. Got {selected:?} with probe_entered={probe_entered}"
            )
            .into());
        }

        let state = Arc::clone(&server.module_ambiguity_notices);
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let dropper = std::thread::spawn(move || {
            drop(server);
            let _ = dropped_tx.send(());
        });
        let dropped_before_probe_resumed = dropped_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let _ = resume_tx.send(());
        let _ = dropper.join();
        if !dropped_before_probe_resumed {
            return Err("server drop waited for blocked ambiguity observer".into());
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while state.in_flight.load(Ordering::Acquire) != 0 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        if state.in_flight.load(Ordering::Acquire) != 0 {
            return Err("ambiguity observer did not release its in-flight slot".into());
        }
        Ok(())
    }

    #[test]
    fn ambiguity_notice_state_is_bounded_and_saturation_omits_observation() -> TestResult {
        let state = Arc::new(ModuleAmbiguityNoticeState::default());
        for index in 0..MODULE_AMBIGUITY_IDENTITY_CAP {
            let name = format!("Module{index}");
            let mut reservation = state.reserve(&name).ok_or("failed to reserve module")?;
            reservation.notified = true;
        }
        if state.identities.lock().len() != MODULE_AMBIGUITY_IDENTITY_CAP {
            return Err("retained module identities exceeded or missed the cap".into());
        }
        if state.reserve("Overflow").is_some()
            || state.identities.lock().len() != MODULE_AMBIGUITY_IDENTITY_CAP
            || state.in_flight.load(Ordering::Acquire) != 0
        {
            return Err("a saturated table must reject observation without changing state".into());
        }
        let long_name = "X".repeat(MODULE_AMBIGUITY_NAME_MAX_BYTES + 1);
        let empty_state = Arc::new(ModuleAmbiguityNoticeState::default());
        if empty_state.reserve(&long_name).is_some()
            || !empty_state.identities.lock().is_empty()
            || empty_state.in_flight.load(Ordering::Acquire) != 0
        {
            return Err("an oversized module name must not enter observation state".into());
        }
        Ok(())
    }

    #[test]
    fn worker_slot_acquisition_stops_at_cap() -> TestResult {
        let slots = AtomicUsize::new(0);
        for _ in 0..MODULE_AMBIGUITY_PROCESS_WORKER_CAP {
            if !try_acquire_worker_slot(&slots, MODULE_AMBIGUITY_PROCESS_WORKER_CAP) {
                return Err("worker cap rejected an available slot".into());
            }
        }
        if try_acquire_worker_slot(&slots, MODULE_AMBIGUITY_PROCESS_WORKER_CAP)
            || slots.load(Ordering::Acquire) != MODULE_AMBIGUITY_PROCESS_WORKER_CAP
        {
            return Err("worker cap admitted an extra slot".into());
        }
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn reporting_collapses_symlink_alias_without_changing_selected_uri() -> TestResult {
        let temp = tempfile::tempdir()?;
        let real_root = temp.path().join("real");
        let linked_root = temp.path().join("linked");
        std::fs::create_dir_all(&real_root)?;
        std::fs::write(real_root.join("Alias.pm"), "package Alias; 1;\n")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_root, &linked_root)?;
        #[cfg(windows)]
        if let Err(error) = std::os::windows::fs::symlink_dir(&real_root, &linked_root) {
            eprintln!("SKIP: directory symlink unavailable on this Windows host: {error}");
            return Ok(());
        }
        let alias_uri = url::Url::from_file_path(linked_root.join("Alias.pm"))
            .map_err(|_| "failed alias URI")?
            .to_string();
        let report = collect_module_uri_candidates_with_effective_inc(
            "Alias",
            std::slice::from_ref(&alias_uri),
            &[],
            &[perl_module::IncRoot {
                kind: IncRootKind::ExternalAbsolute,
                path: real_root,
                precedence: 0,
                source: "real".to_string(),
            }],
            Duration::from_secs(1),
        );
        if report.candidates.len() != 2 {
            return Err("fixture must expose two URI aliases".into());
        }
        if distinct_report_uris(&report) != vec![alias_uri] {
            return Err("reporting did not collapse the physical file alias".into());
        }
        Ok(())
    }
    // --- workspace root detection warning tests ---

    /// When root_path is None, resolve_module_path must return None without panicking.
    ///
    /// NOTE: We do not capture tracing output here because tracing-test adds a
    /// non-trivial test dependency and the WARN_ONCE static is process-global —
    /// capturing reliably across parallel tests would require test isolation at the
    /// process level. The behavioral contract (None return, no panic) is verified
    /// instead. The once-per-session warning is exercised manually via the LSP server
    /// under normal operation.
    #[test]
    fn resolve_module_path_returns_none_when_root_path_unset() {
        let server = LspServer::new();
        // root_path is None by default — do not set it
        let result = server.resolve_module_path("Some::Module", None);
        assert!(
            result.is_none(),
            "resolve_module_path must return None when workspace root is not detected"
        );
    }

    #[test]
    fn resolve_module_path_with_uri_returns_none_when_root_path_unset() {
        let server = LspServer::new();
        // root_path is None by default — do not set it
        let result = server.resolve_module_path_with_uri("Some::Module", None, None);
        assert!(
            result.is_none(),
            "resolve_module_path_with_uri must return None when workspace root is not detected"
        );
    }

    /// Calling the same code path multiple times must not panic or cause issues.
    /// The WARN_ONCE guarantees the warning fires only once, but subsequent calls
    /// still return None (behavioral invariant).
    #[test]
    fn resolve_module_path_returns_none_repeatedly_when_root_path_unset() {
        let server = LspServer::new();
        for _ in 0..3 {
            let result = server.resolve_module_path("Repeat::Module", None);
            assert!(
                result.is_none(),
                "resolve_module_path must consistently return None when workspace root unset"
            );
        }
    }

    #[test]
    fn build_effective_inc_roots_dedupes_with_normalized_separators() {
        let include_paths = vec!["lib".to_string(), "lib/".to_string(), "other".to_string()];
        let lexical_paths = vec!["lib\\".to_string()];
        let system_paths = vec![PathBuf::from("other/"), PathBuf::from("syslib")];

        let roots =
            build_effective_inc_roots(&include_paths, &[], false, &lexical_paths, &system_paths);
        let root_paths: Vec<String> =
            roots.iter().map(|r| r.path.to_string_lossy().replace('\\', "/")).collect();

        assert_eq!(root_paths, vec!["lib/".to_string(), "other".to_string(), "syslib".to_string()]);
        assert_eq!(roots[0].source, "use-lib-lexical");
        assert_eq!(roots[1].source, "workspace-include-paths");
        assert_eq!(roots[2].source, "interpreter-startup-inc");
    }

    /// A Windows drive root ("C:\\") and its drive-relative form ("C:") are
    /// DIFFERENT directories; the dedupe key must keep them distinct instead
    /// of collapsing both to "C:" (#11840 review).
    #[test]
    fn normalized_inc_key_keeps_drive_roots_distinct_from_drive_relative() {
        assert_ne!(
            normalized_inc_key(std::path::Path::new("C:\\")),
            normalized_inc_key(std::path::Path::new("C:")),
            "drive root must not collapse into the drive-relative path"
        );
        assert_eq!(
            normalized_inc_key(std::path::Path::new(r"C:\site\lib")),
            normalized_inc_key(std::path::Path::new("C:/site/lib")),
            "ordinary paths still normalize to one key"
        );
    }

    /// Dot-skip and normalized-separator dedupe are owned here, deterministically:
    /// no live interpreter spawn, so a cold perl start under a parallel suite can
    /// no longer false-fail the probe budget (the retired live-spawn variant of
    /// this test flaked ~22% even with retries, #13201). The synthetic variants
    /// mirror what a real probe yields for `-I dir` and `-I dir<MAIN_SEPARATOR>`;
    /// the live `perl_args` -> `@INC` wiring itself is proven by
    /// `get_system_inc_probe_surfaces_perl_arg_include_path` in `perl-lsp-rs-core`
    /// under a widened, deterministic probe budget.
    #[test]
    fn append_system_inc_paths_from_skips_dot_and_dedupes_normalized_variants() -> TestResult {
        let inc_path = PathBuf::from("site_perl");
        let native_separator_variant =
            PathBuf::from(format!("{}{}", inc_path.to_string_lossy(), std::path::MAIN_SEPARATOR));
        let system_paths = vec![
            PathBuf::from("."),
            inc_path.clone(),
            PathBuf::from("site_perl/"),
            native_separator_variant,
        ];
        let mut include_paths = vec!["lib".to_string(), ".".to_string()];

        append_system_inc_paths_from(&system_paths, &mut include_paths);

        let dot_count = include_paths.iter().filter(|path| path.as_str() == ".").count();
        assert_eq!(dot_count, 1, "dot entry should not be duplicated");

        let inc_entries = include_paths
            .iter()
            .filter(|path| {
                normalized_inc_key(std::path::Path::new(path)) == normalized_inc_key(&inc_path)
            })
            .count();
        assert_eq!(inc_entries, 1, "normalized include path should be deduplicated");
        Ok(())
    }

    #[test]
    fn build_effective_inc_roots_preserves_precedence_for_first_occurrence() {
        let include_paths = vec!["dup".to_string(), "late".to_string()];
        let lexical_paths = vec!["dup".to_string()];
        let system_paths = vec![PathBuf::from("late"), PathBuf::from("sys")];

        let roots =
            build_effective_inc_roots(&include_paths, &[], false, &lexical_paths, &system_paths);

        assert_eq!(roots.len(), 3);
        assert_eq!(roots[0].path, PathBuf::from("dup"));
        assert_eq!(roots[0].kind, IncRootKind::FileLocalLexical);
        assert_eq!(roots[1].path, PathBuf::from("late"));
        assert_eq!(roots[1].kind, IncRootKind::WorkspaceRelative);
        assert_eq!(roots[2].path, PathBuf::from("sys"));
        assert_eq!(roots[2].kind, IncRootKind::InterpreterStartup);
        assert_eq!(roots[0].precedence, 0);
        assert_eq!(roots[1].precedence, 1);
        assert_eq!(roots[2].precedence, 2);
    }

    #[test]
    fn build_effective_inc_roots_labels_perl5lib_paths() {
        let perl5lib_path = "/opt/perl5/lib/perl5".to_string();
        let include_paths = vec![perl5lib_path.clone(), "lib".to_string()];
        let roots = build_effective_inc_roots(
            &include_paths,
            std::slice::from_ref(&perl5lib_path),
            true,
            &[],
            &[],
        );

        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].path, PathBuf::from(&perl5lib_path));
        assert_eq!(roots[0].kind, IncRootKind::Perl5LibEnv);
        assert_eq!(roots[0].source, "perl5lib-env");
        assert_eq!(roots[1].path, PathBuf::from("lib"));
        assert_eq!(roots[1].kind, IncRootKind::WorkspaceRelative);
        assert_eq!(roots[1].source, "workspace-include-paths");
    }

    #[test]
    fn build_effective_inc_roots_empty_perl5lib_set_does_not_reclassify_workspace_paths() {
        // Regression: when use_perl5lib=false the caller passes an empty set.
        // A configured path like "lib" must remain WorkspaceRelative even if
        // it coincidentally appears in $PERL5LIB.
        let include_paths = vec!["lib".to_string()];
        let perl5lib_paths = vec!["lib".to_string()];
        let roots = build_effective_inc_roots(&include_paths, &perl5lib_paths, false, &[], &[]);

        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].kind, IncRootKind::WorkspaceRelative);
        assert_eq!(roots[0].source, "workspace-include-paths");
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Keep cache-policy tests independent of the filesystem resolver's wall-clock budget.
    struct InjectedResolutionResults;

    impl InjectedResolutionResults {
        fn new(results: impl IntoIterator<Item = ModuleUriResolution>) -> Self {
            RESOLVE_URI_PROOF_RESULTS.with(|injected| {
                injected.borrow_mut().extend(results);
            });
            Self
        }
    }

    impl Drop for InjectedResolutionResults {
        fn drop(&mut self) {
            RESOLVE_URI_PROOF_RESULTS.with(|results| results.borrow_mut().clear());
        }
    }

    #[test]
    fn resolve_module_path_blocks_traversal_include_paths() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let escaped_dir = temp.path().join("escaped");
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(&escaped_dir)?;

        let escaped_file = escaped_dir.join("Target.pm");
        fs::write(&escaped_file, "package escaped::Target; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["..".to_string()];
        }

        let resolved = server
            .resolve_module_path("escaped::Target", None)
            .ok_or("expected resolve_module_path result")?;

        // Traversal include paths must not resolve to files outside workspace.
        assert!(resolved.starts_with(&workspace));
        assert_ne!(resolved, escaped_file);
        Ok(())
    }

    #[test]
    fn resolve_module_to_path_blocks_traversal_include_paths() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let escaped_dir = temp.path().join("escaped");
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(&escaped_dir)?;

        let escaped_file = escaped_dir.join("Target.pm");
        fs::write(&escaped_file, "package escaped::Target; 1;")?;

        let server = LspServer::new();
        let workspace_uri =
            url::Url::from_file_path(&workspace).map_err(|_| "failed to create workspace URI")?;
        *server.workspace_folders.lock() = vec![
            crate::runtime::workspace_folder::WorkspaceFolderState::new(workspace_uri.to_string())
                .with_path(workspace.clone()),
        ];
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["..".to_string()];
            config.use_system_inc = false;
        }

        let resolved = server.resolve_module_to_path("escaped::Target");
        assert!(
            resolved.is_none(),
            "module resolution should ignore traversal include path and not return outside URI"
        );
        Ok(())
    }

    /// End-to-end regression for issue #4957: a hostile `.perl-lsp.toml` with
    /// an absolute `include_paths` entry, loaded through the real production
    /// ingestion path (`load_project_config` + `apply_to_workspace_config`),
    /// must not let module resolution read outside the workspace.
    ///
    /// This asserts on two structural proofs rather than a single bare
    /// `resolved.is_none()`, per the issue's ask that "asserting no read
    /// occurred outside the boundary is stronger than asserting on
    /// resolution results":
    /// 1. The sanitized `include_paths` structurally contains no absolute
    ///    entries at all (proves exclusion from the search space itself).
    /// 2. Whatever candidate the resolver *does* return is provably contained
    ///    in the workspace and is not the outside sentinel file.
    #[test]
    fn hostile_perl_lsp_toml_absolute_include_path_is_rejected_end_to_end() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let outside_dir = temp.path().join("outside");
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(&outside_dir)?;

        let sentinel = outside_dir.join("Sentinel.pm");
        fs::write(&sentinel, "package Sentinel; 1;")?;

        // Real .perl-lsp.toml, loaded through the real production entry point --
        // not a hand-poked config, so this proves the whole ingestion path.
        let toml_include = outside_dir.to_string_lossy().replace('\\', "\\\\");
        fs::write(
            workspace.join(".perl-lsp.toml"),
            format!("[perl]\ninclude_paths = [\"{toml_include}\"]\n"),
        )?;

        let project_config = perl_lsp_rs_core::config::load_project_config(&workspace)?
            .ok_or("expected .perl-lsp.toml to load")?;

        let mut effective_config = perl_lsp_rs_core::config::WorkspaceConfig::default();
        let rejected = project_config.apply_to_workspace_config(&mut effective_config, &workspace);

        // Structural proof #1: the untrusted absolute entry never enters the
        // effective search path at all.
        assert!(
            !effective_config.include_paths.iter().any(|p| Path::new(p).is_absolute()),
            "sanitized include_paths must contain no absolute entries from .perl-lsp.toml"
        );
        assert_eq!(rejected.len(), 1);

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        *server.workspace_config.lock() = effective_config;

        // Structural proof #2: resolution never selects the sentinel, and any
        // candidate that IS returned is provably contained in the workspace.
        let resolved = server.resolve_module_path("Sentinel", None);
        if let Some(path) = resolved {
            assert!(path.starts_with(&workspace), "resolved candidate must stay inside workspace");
            assert_ne!(path, sentinel, "resolved candidate must not be the outside sentinel");
        }
        Ok(())
    }

    /// Sibling of `hostile_perl_lsp_toml_absolute_include_path_is_rejected_end_to_end`
    /// covering the other untrusted-entry shape from issue #4957: a *relative*
    /// `include_paths` entry that escapes the workspace via `../` traversal,
    /// loaded through the real production ingestion path. Absolute and
    /// traversal entries are rejected by different branches in
    /// `apply_to_workspace_config` (an upfront `is_absolute()` check vs.
    /// `validate_workspace_path`), so covering only one shape end-to-end would
    /// leave the other branch's real-world wiring unverified.
    #[test]
    fn hostile_perl_lsp_toml_traversal_include_path_is_rejected_end_to_end() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let outside_dir = temp.path().join("outside");
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(&outside_dir)?;

        let sentinel = outside_dir.join("Sentinel.pm");
        fs::write(&sentinel, "package Sentinel; 1;")?;

        // Real .perl-lsp.toml with a lexical-traversal entry that nets outside
        // the workspace root, loaded through the real production entry point.
        fs::write(workspace.join(".perl-lsp.toml"), "[perl]\ninclude_paths = [\"../outside\"]\n")?;

        let project_config = perl_lsp_rs_core::config::load_project_config(&workspace)?
            .ok_or("expected .perl-lsp.toml to load")?;

        let mut effective_config = perl_lsp_rs_core::config::WorkspaceConfig::default();
        let rejected = project_config.apply_to_workspace_config(&mut effective_config, &workspace);

        // Structural proof #1: the untrusted traversal entry never enters the
        // effective search path at all.
        assert!(
            !effective_config.include_paths.contains(&"../outside".to_string()),
            "sanitized include_paths must not contain the traversal entry from .perl-lsp.toml"
        );
        assert_eq!(rejected.len(), 1);

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        *server.workspace_config.lock() = effective_config;

        // Structural proof #2: resolution never selects the sentinel, and any
        // candidate that IS returned is provably contained in the workspace.
        let resolved = server.resolve_module_path("Sentinel", None);
        if let Some(path) = resolved {
            assert!(path.starts_with(&workspace), "resolved candidate must stay inside workspace");
            assert_ne!(path, sentinel, "resolved candidate must not be the outside sentinel");
        }
        Ok(())
    }

    /// Negative-space regression: a relative `include_paths` entry that has
    /// not been materialized on disk yet (e.g. `vendor/lib/perl5` before
    /// Carton/Carmel has installed dependencies) must NOT be rejected. The
    /// validator falls back to lexical normalization when `canonicalize()`
    /// fails for a non-existent candidate (see `validate_workspace_path`),
    /// and that fallback must stay permissive for safe paths -- otherwise
    /// users would be pushed to work around a false rejection in a less safe
    /// way (e.g. disabling the check, or using an absolute path via the
    /// trusted channel unnecessarily).
    #[test]
    fn apply_to_workspace_config_accepts_not_yet_installed_relative_include_path() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace)?;
        // Deliberately do NOT create "vendor/lib/perl5" -- it does not exist yet.

        fs::write(
            workspace.join(".perl-lsp.toml"),
            "[perl]\ninclude_paths = [\"vendor/lib/perl5\"]\n",
        )?;

        let project_config = perl_lsp_rs_core::config::load_project_config(&workspace)?
            .ok_or("expected .perl-lsp.toml to load")?;
        let mut effective_config = perl_lsp_rs_core::config::WorkspaceConfig::default();
        let rejected = project_config.apply_to_workspace_config(&mut effective_config, &workspace);

        assert!(rejected.is_empty(), "a safe, not-yet-existing relative path must not be rejected");
        assert_eq!(effective_config.include_paths, vec!["vendor/lib/perl5".to_string()]);
        Ok(())
    }

    #[test]
    fn resolve_module_to_path_finds_workspace_module() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("lib").join("Demo").join("Worker.pm");

        fs::create_dir_all(module_file.parent().ok_or("missing module parent")?)?;
        fs::write(&module_file, "package Demo::Worker; 1;")?;

        let server = LspServer::new();
        let workspace_uri =
            url::Url::from_file_path(&workspace).map_err(|_| "failed to create workspace URI")?;
        *server.workspace_folders.lock() = vec![
            crate::runtime::workspace_folder::WorkspaceFolderState::new(workspace_uri.to_string())
                .with_path(workspace.clone()),
        ];
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["lib".to_string()];
            config.use_system_inc = false;
        }

        let resolved = server.resolve_module_to_path("Demo::Worker");
        let resolved = resolved.ok_or("expected resolved module URI")?;

        assert!(resolved.starts_with("file://"));
        assert!(resolved.contains("Demo"));
        assert!(resolved.contains("Worker.pm"));
        Ok(())
    }

    #[test]
    fn workspace_root_for_doc_prefers_most_specific_workspace_folder() -> TestResult {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().join("repo");
        let app = repo.join("app");
        let script = app.join("script").join("run.pl");
        fs::create_dir_all(script.parent().ok_or("missing script parent")?)?;
        fs::write(&script, "use strict;\n")?;

        let repo_uri = url::Url::from_file_path(&repo).map_err(|_| "failed repo URI")?;
        let app_uri = url::Url::from_file_path(&app).map_err(|_| "failed app URI")?;
        let doc_uri = url::Url::from_file_path(&script).map_err(|_| "failed doc URI")?;
        let workspace_folders = vec![repo_uri.to_string(), app_uri.to_string()];

        let matched = workspace_root_for_doc(&workspace_folders, Some(doc_uri.as_str()))
            .ok_or("expected a matching workspace root")?;
        assert_eq!(matched, app, "nested workspace root should prefer most specific folder");
        Ok(())
    }

    #[test]
    fn workspace_root_for_doc_falls_back_to_first_workspace_folder() -> TestResult {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().join("repo");
        let app = repo.join("app");
        fs::create_dir_all(&repo)?;
        fs::create_dir_all(&app)?;

        let repo_uri = url::Url::from_file_path(&repo).map_err(|_| "failed repo URI")?;
        let app_uri = url::Url::from_file_path(&app).map_err(|_| "failed app URI")?;
        let workspace_folders = vec![repo_uri.to_string(), app_uri.to_string()];

        let matched = workspace_root_for_doc(&workspace_folders, None)
            .ok_or("expected fallback workspace root")?;
        assert_eq!(
            matched, repo,
            "fallback should keep first workspace folder when no document URI is provided"
        );
        Ok(())
    }

    #[test]
    fn resolve_xs_bootstrap_path_finds_sibling_xs_file() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("lib").join("My").join("Module.pm");
        let xs_file = workspace.join("lib").join("My").join("Module.xs");

        fs::create_dir_all(module_file.parent().ok_or("missing module parent")?)?;
        fs::write(&module_file, "package My::Module; 1;")?;
        fs::write(&xs_file, "EXTERN_C void boot_My__Module(pTHX_ CV* cv) {}")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        let workspace_uri =
            url::Url::from_file_path(&workspace).map_err(|_| "failed to create workspace URI")?;
        *server.workspace_folders.lock() = vec![
            crate::runtime::workspace_folder::WorkspaceFolderState::new(workspace_uri.to_string())
                .with_path(workspace.clone()),
        ];
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["lib".to_string()];
            config.use_system_inc = false;
        }

        let resolved = server
            .resolve_xs_bootstrap_path_with_uri("My::Module", None, None)
            .ok_or("expected xs bootstrap path")?;
        assert_eq!(resolved, xs_file);
        Ok(())
    }

    #[test]
    fn resolve_xs_bootstrap_path_finds_root_leaf_xs_file() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("lib").join("My").join("Module.pm");
        let xs_file = workspace.join("Module.xs");

        fs::create_dir_all(module_file.parent().ok_or("missing module parent")?)?;
        fs::write(&module_file, "package My::Module; 1;")?;
        fs::write(&xs_file, "EXTERN_C void boot_My__Module(pTHX_ CV* cv) {}")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        let workspace_uri =
            url::Url::from_file_path(&workspace).map_err(|_| "failed to create workspace URI")?;
        *server.workspace_folders.lock() = vec![
            crate::runtime::workspace_folder::WorkspaceFolderState::new(workspace_uri.to_string())
                .with_path(workspace.clone()),
        ];
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["lib".to_string()];
            config.use_system_inc = false;
        }

        let resolved = server
            .resolve_xs_bootstrap_path_with_uri("My::Module", None, None)
            .ok_or("expected xs bootstrap path")?;
        assert_eq!(resolved, xs_file);
        Ok(())
    }

    // --- use lib wiring tests ---

    #[test]
    fn hir_use_lib_facts_feed_module_resolution_roots() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("local").join("Foo.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Foo; 1;")?;

        let hir_paths = hir_use_lib_paths("use lib './local';\nuse Foo;\n", &workspace, None);
        assert_eq!(hir_paths, vec!["./local"]);

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        server.workspace_config.lock().include_paths.clear();

        let resolved = server
            .resolve_module_path("Foo", Some("use lib './local';\nuse Foo;\n"))
            .ok_or("expected Foo.pm to resolve through the HIR use lib fact")?;
        assert_eq!(resolved, module_file);
        Ok(())
    }

    #[test]
    fn hir_use_lib_facts_resolve_findbin_paths() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let scripts = workspace.join("scripts");
        fs::create_dir_all(&scripts)?;

        let paths =
            hir_use_lib_paths("use lib \"$FindBin::Bin/lib\";\n", &workspace, Some(&scripts));

        assert_eq!(paths, vec!["scripts/lib"]);
        assert_eq!(hir_use_lib_paths("use lib q{local};\n", &workspace, None), vec!["local"]);
        assert_eq!(
            hir_use_lib_paths("use lib q{local{nested}/lib};\n", &workspace, None),
            vec!["local{nested}/lib"]
        );
        assert_eq!(
            hir_use_lib_paths(r#"use lib q{local\}/lib};\n"#, &workspace, None),
            vec!["local}/lib"]
        );
        assert!(hir_use_lib_path("$BinDir/lib".to_string()).is_none());
        assert!(hir_use_lib_path("$FindBin::BinDir/lib".to_string()).is_none());
        assert!(hir_use_lib_path("${Bin}Dir/lib".to_string()).is_none());
        assert!(hir_use_lib_path("@dirs".to_string()).is_none());
        Ok(())
    }

    #[test]
    fn cached_hir_use_lib_paths_replace_entries_when_document_content_changes() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace)?;
        let document = workspace.join("main.pl");
        let doc_uri = url::Url::from_file_path(&document)
            .map_err(|_| "failed to create document URI")?
            .to_string();
        let localhost_uri = doc_uri.replacen("file:///", "file://localhost/", 1);
        let server = LspServer::new();
        server
            .documents
            .lock()
            .insert(doc_uri.clone(), DocumentState::new("use lib './first';\n", 1));

        let first = server.cached_hir_use_lib_paths(
            Some(&doc_uri),
            "use lib './first';\n",
            &workspace,
            None,
            None,
        );
        assert_eq!(first, vec!["./first"]);
        let second = server.cached_hir_use_lib_paths(
            Some(&doc_uri),
            "use lib './second';\n",
            &workspace,
            None,
            None,
        );
        assert_eq!(second, vec!["./second"]);
        assert_eq!(server.use_lib_hir_cache.lock().entries.len(), 1);

        server.evict_open_document_session_state(&localhost_uri);
        assert_eq!(server.use_lib_hir_cache.lock().entries.len(), 0);
        Ok(())
    }

    #[test]
    fn hir_use_lib_facts_preserve_no_lib_cancellation() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(workspace.join("local"))?;

        let paths = hir_use_lib_paths(
            "use lib './local';\nno lib './local';\nuse Foo;\n",
            &workspace,
            None,
        );
        assert!(paths.is_empty(), "no lib must cancel the preceding HIR root");
        Ok(())
    }

    #[test]
    fn hir_use_lib_facts_allow_a_later_use_lib_to_readd_a_root() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("local").join("Readded.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Readded; 1;")?;

        let doc_text = "use lib './local';\nno lib './local';\nuse lib './local';\nuse Readded;\n";
        let paths = hir_use_lib_paths(doc_text, &workspace, None);
        assert_eq!(paths, vec!["./local"]);

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        server.workspace_config.lock().include_paths.clear();

        let resolved = server
            .resolve_module_path("Readded", Some(doc_text))
            .ok_or("expected the later use lib to restore the lexical root")?;
        assert_eq!(resolved, module_file);
        Ok(())
    }

    #[test]
    fn source_only_later_use_lib_keeps_source_precedence_over_hir_duplicate() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let scripts = workspace.join("scripts");
        let hir_module = workspace.join("lib1").join("Dup.pm");
        let source_only_module = scripts.join("lib2").join("Dup.pm");
        fs::create_dir_all(hir_module.parent().ok_or("missing HIR module parent")?)?;
        fs::create_dir_all(source_only_module.parent().ok_or("missing source module parent")?)?;
        fs::write(&hir_module, "package Dup; 1;")?;
        fs::write(&source_only_module, "package Dup; 2;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        server.workspace_config.lock().include_paths.clear();

        let doc_text = "use FindBin;\nuse lib 'lib1';\nuse lib \"$FindBin::Bin/lib2\";\n";
        let doc_uri = url::Url::from_file_path(scripts.join("main.pl"))
            .map_err(|_| "failed to create document URI")?
            .to_string();
        let resolved = server
            .resolve_module_path_with_uri("Dup", Some(doc_text), Some(&doc_uri))
            .ok_or("expected Dup.pm to resolve")?;

        assert_eq!(resolved, source_only_module);
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_use_lib_single_quoted() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("custom").join("Foo").join("Baz.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Foo::Baz; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        // No static include_paths configured — relies entirely on use lib wiring
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        let doc_text = "use lib 'custom';\nuse Foo::Baz;\n";
        let resolved = server
            .resolve_module_path("Foo::Baz", Some(doc_text))
            .ok_or("expected resolve_module_path to find Foo::Baz via use lib")?;

        assert!(
            resolved.ends_with("custom/Foo/Baz.pm") || resolved.ends_with("custom\\Foo\\Baz.pm"),
            "unexpected path: {}",
            resolved.display()
        );
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_use_lib_qw_multiple_paths() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("t").join("lib").join("Test").join("Helper.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Test::Helper; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        let doc_text = "use lib qw(custom t/lib);\n";
        let resolved = server
            .resolve_module_path("Test::Helper", Some(doc_text))
            .ok_or("expected resolve_module_path to find Test::Helper via use lib qw")?;

        assert!(
            resolved.ends_with("t/lib/Test/Helper.pm")
                || resolved.ends_with("t\\lib\\Test\\Helper.pm"),
            "unexpected path: {}",
            resolved.display()
        );
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_no_lib_removes_overlay() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let custom_dir = workspace.join("custom");
        let module_file = custom_dir.join("Gone").join("Soon.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Gone::Soon; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        let doc_text = "use lib 'custom';\nno lib 'custom';\nuse Gone::Soon;\n";
        let resolved = server
            .resolve_module_path("Gone::Soon", Some(doc_text))
            .ok_or("expected candidate path")?;
        assert_ne!(
            resolved, module_file,
            "no lib should remove prior use lib path from lexical overlay"
        );
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_without_offset_preserves_configured_root() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("custom").join("Gone").join("Soon.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Gone::Soon; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["custom".to_string()];
        }

        let doc_text = "no lib 'custom';\nuse Gone::Soon;\n";
        let resolved = server.resolve_module_path("Gone::Soon", Some(doc_text));
        assert_eq!(
            resolved.as_deref(),
            Some(module_file.as_path()),
            "a whole-document resolver must not apply a later no lib to an earlier request without an offset"
        );
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_without_offset_preserves_absolute_configured_root() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("custom").join("Gone").join("Soon.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Gone::Soon; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![workspace.join("custom").to_string_lossy().into_owned()];
        }

        let doc_text = "no lib 'custom';\nuse Gone::Soon;\n";
        let resolved = server.resolve_module_path("Gone::Soon", Some(doc_text));
        assert_eq!(
            resolved.as_deref(),
            Some(module_file.as_path()),
            "a whole-document resolver must preserve an absolute configured root without an offset"
        );
        Ok(())
    }

    #[test]
    fn test_resolve_module_to_path_with_doc_offset_is_position_aware() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let custom_dir = workspace.join("custom");
        let module_file = custom_dir.join("Overlay").join("Live.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Overlay::Live; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut folders = server.workspace_folders.lock();
            folders.push(
                WorkspaceFolderState::new(format!(
                    "file://{}",
                    workspace.to_string_lossy().replace('\\', "/")
                ))
                .with_path(workspace.clone())
                .with_name("workspace".to_string()),
            );
        }
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        let doc_uri = format!("file://{}/main.pl", workspace.to_string_lossy().replace('\\', "/"));
        let doc_text = "use lib 'custom';
no lib 'custom';
use Overlay::Live;
";
        let before_no_lib = doc_text.find("no lib").ok_or("missing no lib")?;

        let resolved_before = server
            .resolve_module_to_path_with_doc_at_offset(
                "Overlay::Live",
                Some(doc_text),
                Some(&doc_uri),
                Some(before_no_lib),
            )
            .ok_or("expected module to resolve before no lib")?;
        assert!(
            resolved_before.contains("custom/Overlay/Live.pm")
                || resolved_before.contains(r"custom\Overlay\Live.pm"),
            "expected custom overlay path before no lib, got {resolved_before}"
        );

        let resolved_after = server.resolve_module_to_path_with_doc_at_offset(
            "Overlay::Live",
            Some(doc_text),
            Some(&doc_uri),
            Some(doc_text.len()),
        );
        assert!(
            resolved_after.is_none(),
            "expected module to stop resolving after no lib at end-of-doc"
        );

        Ok(())
    }

    #[test]
    fn test_position_aware_resolution_filters_open_docs_by_effective_inc() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let custom_dir = workspace.join("custom");
        let module_file = custom_dir.join("Overlay").join("OpenDoc.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Overlay::OpenDoc; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut folders = server.workspace_folders.lock();
            folders.push(
                WorkspaceFolderState::new(format!(
                    "file://{}",
                    workspace.to_string_lossy().replace('\\', "/")
                ))
                .with_path(workspace.clone())
                .with_name("workspace".to_string()),
            );
        }
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        let module_uri =
            url::Url::from_file_path(&module_file).map_err(|()| "failed module URI")?.to_string();
        server
            .documents
            .lock()
            .insert(module_uri.clone(), DocumentState::new("package Overlay::OpenDoc; 1;", 1));

        let doc_uri = format!("file://{}/main.pl", workspace.to_string_lossy().replace('\\', "/"));
        let doc_text = "use lib 'custom';
no lib 'custom';
use Overlay::OpenDoc;
";
        let before_no_lib = doc_text.find("no lib").ok_or("missing no lib")?;

        let resolved_before = server
            .resolve_module_to_path_with_doc_at_offset(
                "Overlay::OpenDoc",
                Some(doc_text),
                Some(&doc_uri),
                Some(before_no_lib),
            )
            .ok_or("expected open document under active @INC root to resolve")?;
        assert_eq!(
            resolved_before, module_uri,
            "open document should still resolve while its include root is active"
        );

        let resolved_after = server.resolve_module_to_path_with_doc_at_offset(
            "Overlay::OpenDoc",
            Some(doc_text),
            Some(&doc_uri),
            Some(doc_text.len()),
        );
        assert!(
            resolved_after.is_none(),
            "open document under a cancelled include root must not bypass position-aware @INC"
        );

        Ok(())
    }

    #[test]
    fn test_resolve_module_path_repeated_use_lib_reorders_precedence() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");

        let a_mod = workspace.join("a").join("Dup").join("Winner.pm");
        let b_mod = workspace.join("b").join("Dup").join("Winner.pm");
        fs::create_dir_all(a_mod.parent().ok_or("no parent")?)?;
        fs::create_dir_all(b_mod.parent().ok_or("no parent")?)?;
        fs::write(&a_mod, "package Dup::Winner; 1;")?;
        fs::write(&b_mod, "package Dup::Winner; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        let doc_text = "use lib 'a';\nuse lib 'b';\nuse lib 'a';\n";
        let resolved = server
            .resolve_module_path("Dup::Winner", Some(doc_text))
            .ok_or("expected resolve_module_path to find Dup::Winner via repeated use lib")?;

        assert_eq!(resolved, a_mod, "re-adding a path should move it to front");
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_no_doc_text_unchanged() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("lib").join("Stable").join("Mod.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Stable::Mod; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["lib".to_string()];
        }

        // None doc_text: should still find module via static include_paths
        let resolved = server
            .resolve_module_path("Stable::Mod", None)
            .ok_or("expected resolve_module_path to find Stable::Mod with None doc_text")?;

        assert!(
            resolved.ends_with("lib/Stable/Mod.pm") || resolved.ends_with("lib\\Stable\\Mod.pm"),
            "unexpected path: {}",
            resolved.display()
        );
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_use_lib_no_global_pollution() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let module_file = workspace.join("custom").join("Transient").join("Mod.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Transient::Mod; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        // Doc A finds module via use lib (path contains "custom")
        let doc_a_text = "use lib 'custom';\n";
        let found = server
            .resolve_module_path("Transient::Mod", Some(doc_a_text))
            .ok_or("doc A should find Transient::Mod via use lib")?;
        assert!(
            found.starts_with(&workspace),
            "doc A result should be inside workspace: {found:?}"
        );
        let found_str = found.to_string_lossy();
        assert!(
            found_str.contains("custom"),
            "doc A result should use 'custom' path from use lib: {found_str}"
        );

        // Doc B (no use lib) must resolve to a different path — no global state pollution.
        // resolve_module_path always returns Some (a candidate), but must not use "custom".
        let doc_b_result = server
            .resolve_module_path("Transient::Mod", None)
            .ok_or("resolve_module_path with None doc_text returned None unexpectedly")?;
        let doc_b_str = doc_b_result.to_string_lossy();
        assert!(
            !doc_b_str.contains("custom"),
            "doc B (no use lib) must not include 'custom' path — global state pollution detected: {doc_b_str}"
        );
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_with_uri_uses_folder_specific_config() -> TestResult {
        let temp = tempfile::tempdir()?;
        let folder_a = temp.path().join("folder-a");
        let folder_b = temp.path().join("folder-b");
        let script_a = folder_a.join("script.pl");
        let script_b = folder_b.join("script.pl");
        let module_a = folder_a.join("lib").join("ModuleA.pm");
        let module_b = folder_b.join("vendor").join("lib").join("ModuleB.pm");

        fs::create_dir_all(module_a.parent().ok_or("no parent for module_a")?)?;
        fs::create_dir_all(module_b.parent().ok_or("no parent for module_b")?)?;
        fs::write(&module_a, "package ModuleA; 1;")?;
        fs::write(&module_b, "package ModuleB; 1;")?;
        fs::write(&script_a, "use ModuleA;\n")?;
        fs::write(&script_b, "use ModuleB;\n")?;
        let script_a_uri = Url::from_file_path(&script_a)
            .map_err(|_| "failed to create script_a uri")?
            .to_string();
        let script_b_uri = Url::from_file_path(&script_b)
            .map_err(|_| "failed to create script_b uri")?
            .to_string();

        let server = LspServer::new();
        {
            let mut folders = server.workspace_folders.lock();
            let mut config_a = perl_lsp_rs_core::config::WorkspaceConfig::default();
            config_a.include_paths = vec!["lib".to_string()];
            let mut config_b = perl_lsp_rs_core::config::WorkspaceConfig::default();
            config_b.include_paths = vec!["vendor/lib".to_string()];

            folders.push(
                crate::runtime::workspace_folder::WorkspaceFolderState::new(
                    Url::from_directory_path(&folder_a)
                        .map_err(|_| "failed to create folder_a uri")?
                        .to_string(),
                )
                .with_path(folder_a.clone())
                .with_effective_workspace_config(config_a),
            );
            folders.push(
                crate::runtime::workspace_folder::WorkspaceFolderState::new(
                    Url::from_directory_path(&folder_b)
                        .map_err(|_| "failed to create folder_b uri")?
                        .to_string(),
                )
                .with_path(folder_b.clone())
                .with_effective_workspace_config(config_b),
            );
        }
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["wrong".to_string()];
            config.use_system_inc = false;
        }

        let resolved_a = server
            .resolve_module_path_with_uri("ModuleA", Some("use ModuleA;\n"), Some(&script_a_uri))
            .ok_or("expected ModuleA to resolve from folder-a config")?;
        assert!(
            resolved_a.ends_with("folder-a/lib/ModuleA.pm")
                || resolved_a.ends_with("folder-a\\lib\\ModuleA.pm"),
            "unexpected ModuleA resolution: {}",
            resolved_a.display()
        );

        let resolved_b = server
            .resolve_module_path_with_uri("ModuleB", Some("use ModuleB;\n"), Some(&script_b_uri))
            .ok_or("expected ModuleB to resolve from folder-b config")?;
        assert!(
            resolved_b.ends_with("folder-b/vendor/lib/ModuleB.pm")
                || resolved_b.ends_with("folder-b\\vendor\\lib\\ModuleB.pm"),
            "unexpected ModuleB resolution: {}",
            resolved_b.display()
        );

        Ok(())
    }

    #[test]
    fn test_resolve_module_path_use_lib_nonexistent_does_not_crash() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace)?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        let doc_text = "use lib '/totally/nonexistent/path';\n";
        // Should not panic/crash; returns None normally
        let _result = server.resolve_module_path("NoSuch::Module", Some(doc_text));
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_use_lib_outside_workspace_is_rejected() -> TestResult {
        // Security: lexical `use lib` paths from untrusted document text must not resolve
        // modules outside the workspace.  Absolute paths that don't live under the workspace
        // root are silently dropped so the outside module is never reachable via the LSP.
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace)?;
        // Place a module OUTSIDE the workspace — it must never be found.
        let outside_dir = temp.path().join("outside");
        let outside_module = outside_dir.join("Evil").join("Hack.pm");
        fs::create_dir_all(outside_module.parent().ok_or("no parent")?)?;
        fs::write(&outside_module, "package Evil::Hack; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        // Absolute path outside workspace in `use lib` should NOT enable resolution of
        // an out-of-workspace module; the path must be silently dropped.
        let outside_dir_str = outside_dir.to_string_lossy().to_string();
        let doc_text = format!("use lib '{outside_dir_str}';\n");
        let result = server.resolve_module_path("Evil::Hack", Some(&doc_text));
        // The result must not be the outside module path.
        assert!(
            result.as_ref() != Some(&outside_module),
            "absolute outside-workspace use lib path should not resolve the outside module, \
             got: {result:?}"
        );
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_findbin_resolves_against_file_dir() -> TestResult {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let scripts_dir = workspace.join("scripts");
        let lib_dir = scripts_dir.join("lib");
        let module_file = lib_dir.join("Local").join("Tool.pm");
        fs::create_dir_all(module_file.parent().ok_or("no parent")?)?;
        fs::write(&module_file, "package Local::Tool; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        let doc_text = "use FindBin;\nuse lib \"$FindBin::Bin/lib\";\n";
        // The doc_uri points to /workspace/scripts/main.pl
        let doc_uri = url::Url::from_file_path(scripts_dir.join("main.pl"))
            .map_err(|_| "failed to create doc URI")?
            .to_string();

        let resolved =
            server.resolve_module_path_with_uri("Local::Tool", Some(doc_text), Some(&doc_uri));
        let resolved = resolved.ok_or("expected resolve to find Local::Tool via FindBin")?;

        assert!(
            resolved.ends_with("scripts/lib/Local/Tool.pm")
                || resolved.ends_with("scripts\\lib\\Local\\Tool.pm"),
            "unexpected path: {}",
            resolved.display()
        );
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_findbin_dotdot_traversal_blocked() -> TestResult {
        // A FindBin path like "$FindBin::Bin/../../../etc" must not escape the workspace.
        // Even if resolve_use_lib_paths emits an absolute path string for the out-of-workspace
        // resolved directory, validate_workspace_path in the resolution layer must reject it.
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let scripts_dir = workspace.join("scripts");
        fs::create_dir_all(&scripts_dir)?;
        // Place a file outside the workspace that should never be reachable.
        let outside = temp.path().join("secret");
        fs::create_dir_all(outside.join("Evil"))?;
        fs::write(outside.join("Evil").join("Secrets.pm"), "package Evil::Secrets; 1;")?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        // The doc URI is in scripts/; "$FindBin::Bin/../../secret" would escape the workspace.
        let doc_text = "use FindBin;\nuse lib \"$FindBin::Bin/../../secret\";\n";
        let doc_uri = url::Url::from_file_path(scripts_dir.join("main.pl"))
            .map_err(|_| "failed to create doc URI")?
            .to_string();

        let result =
            server.resolve_module_path_with_uri("Evil::Secrets", Some(doc_text), Some(&doc_uri));

        // Result must be None (file doesn't exist inside workspace) or a path inside workspace.
        if let Some(ref path) = result {
            assert!(
                path.starts_with(&workspace),
                "FindBin dotdot traversal must not resolve outside workspace: {path:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_resolve_module_path_malformed_use_lib_does_not_crash() -> TestResult {
        // Malformed use lib statements (unclosed quote, empty, bare word) must be
        // silently skipped — no panic, no crash, no spurious paths added.
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace)?;

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec![];
        }

        let malformed_cases = [
            // Unclosed single quote
            "use lib 'unclosed;\n",
            // No argument at all
            "use lib;\n",
            // Bare word (no quotes)
            "use lib bareword;\n",
            // Empty qw
            "use lib qw();\n",
            // Mixed malformed + valid: valid path must still be picked up
            "use lib 'unclosed;\nuse lib 'good_path';\n",
        ];

        for doc_text in &malformed_cases {
            // Must not panic
            let _result = server.resolve_module_path("Any::Module", Some(doc_text));
        }
        Ok(())
    }

    // --- AC5: warns only once per LspServer instance ---

    /// AC5: The first call to resolve_module_path when no workspace root is configured
    /// must set root_undetected_shown to true. Subsequent calls must NOT reset it —
    /// confirming that the warning fires exactly once per LspServer instance.
    #[test]
    fn root_undetected_shown_flag_is_set_on_first_failed_resolution() {
        let server = LspServer::new();

        // Flag must start false so the first warning can fire.
        assert!(
            !server.root_undetected_shown.load(std::sync::atomic::Ordering::SeqCst),
            "root_undetected_shown must be false at server creation"
        );

        // First resolution attempt (no root set) → flag flips to true.
        let _ = server.resolve_module_path("First::Module", None);
        assert!(
            server.root_undetected_shown.load(std::sync::atomic::Ordering::SeqCst),
            "root_undetected_shown must be true after first failed resolution"
        );
    }

    /// AC5 continued: a second resolution attempt with no root must see the flag already
    /// set (suppressing a second warning). Verifies the atomic once-per-session contract.
    #[test]
    fn root_undetected_shown_flag_stays_set_on_subsequent_failed_resolutions() {
        let server = LspServer::new();

        // First call flips the flag.
        let _ = server.resolve_module_path("First::Module", None);

        // Manually snapshot old value to confirm the next call will suppress.
        // fetch_or(true) returns the *previous* value: false on first, true on second.
        // Here we test the cumulative: after two calls the flag is still true (not reset).
        let _ = server.resolve_module_path("Second::Module", None);
        assert!(
            server.root_undetected_shown.load(std::sync::atomic::Ordering::SeqCst),
            "root_undetected_shown must remain true after subsequent failed resolutions"
        );
    }

    /// AC5: The Arc<AtomicBool> fetch_or semantics ensure the first call returns false
    /// (enabling the warning) and subsequent calls return true (suppressing it).
    /// This test validates the raw atomic protocol in isolation, independent of I/O.
    #[test]
    fn arc_atomic_fetch_or_warns_only_once_per_session() {
        use std::sync::atomic::Ordering;

        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        // First fetch_or: previous value is false → warning fires.
        let first_was_false = !flag.fetch_or(true, Ordering::SeqCst);
        assert!(first_was_false, "first fetch_or must return false (warning fires)");

        // Second fetch_or: previous value is true → warning suppressed.
        let second_was_true = flag.fetch_or(true, Ordering::SeqCst);
        assert!(second_was_true, "second fetch_or must return true (warning suppressed)");

        // Flag is still true regardless of subsequent calls.
        assert!(
            flag.load(Ordering::SeqCst),
            "flag must remain true after multiple fetch_or(true) calls"
        );
    }

    // --- AC8: window/showMessage payload uses MessageType::Warning ---

    /// AC8: MessageType::Warning must have discriminant value 2 per the LSP specification.
    /// The show_message call serializes `typ as i32` into the JSON payload —
    /// this test verifies that the enum value the production code uses is correct.
    #[test]
    fn message_type_warning_has_lsp_discriminant_two() {
        // LSP spec §3.16.1: MessageType.Warning = 2.
        // Production code: `json!({ "type": typ as i32, ... })`.
        assert_eq!(
            MessageType::Warning as i32,
            2,
            "MessageType::Warning must serialize to 2 per LSP spec §3.16.1"
        );
    }

    /// AC8: When workspace root is not detected, the outbound window/showMessage notification
    /// must carry "type": 2 (Warning) and include actionable guidance text.
    ///
    /// Uses with_io() to capture the outbound stream and verifies the JSON payload
    /// after the server is dropped (which joins the writer thread for a clean flush).
    #[test]
    fn show_message_on_root_undetected_uses_warning_type() -> TestResult {
        use std::io::Cursor;

        let output = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));

        struct CaptureWriter(std::sync::Arc<parking_lot::Mutex<Vec<u8>>>);

        impl std::io::Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let captured = std::sync::Arc::clone(&output);
        let server = LspServer::with_io(
            Box::new(Cursor::new(Vec::<u8>::new())),
            Box::new(CaptureWriter(captured)),
        );

        // Trigger the first-run warning by calling resolve with no workspace root.
        let _ = server.resolve_module_path("Warn::Me", None);

        // Drop the server to flush and join the writer thread.
        drop(server);

        let bytes = output.lock().clone();
        let text = String::from_utf8(bytes).map_err(|e| format!("output not valid UTF-8: {e}"))?;

        assert!(
            text.contains("window/showMessage"),
            "expected window/showMessage notification in outbound stream, got: {text}"
        );
        assert!(
            text.contains("\"type\":2"),
            "expected MessageType::Warning (type:2) in window/showMessage payload, got: {text}"
        );
        assert!(
            text.contains("workspace root not detected"),
            "expected actionable guidance text in warning message, got: {text}"
        );
        assert!(
            text.contains("Open Folder"),
            "expected 'Open Folder' actionable text in warning message, got: {text}"
        );

        Ok(())
    }

    #[test]
    fn test_resolve_module_path_with_uri_honors_system_inc_opt_in() -> TestResult {
        // This test shells out to `perl -I <path> -e 'print join("\n", @INC)'`.
        // Skip gracefully on machines where perl is not installed.
        let mut availability_config = perl_lsp_rs_core::config::WorkspaceConfig::default();
        availability_config.use_system_inc = true;
        availability_config.perl_path = Some("perl".to_string());
        let perl_available =
            perl_lsp_rs_core::config::PerlOracleEnv::for_module_resolution(&availability_config)
                .map(|oracle| {
                    let mut command = oracle.into_command();
                    command
                        .arg("--version")
                        .output()
                        .map(|output| output.status.success())
                        .unwrap_or(false)
                })
                .unwrap_or(false);
        if !perl_available {
            eprintln!(
                "SKIP: test_resolve_module_path_with_uri_honors_system_inc_opt_in — perl not found on PATH"
            );
            return Ok(());
        }

        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace)?;

        let external_inc = temp.path().join("external-inc");
        let module_file = external_inc.join("System").join("Inc.pm");
        fs::create_dir_all(module_file.parent().ok_or("missing module parent")?)?;
        fs::write(&module_file, "package System::Inc; 1;")?;

        let doc_uri = Url::from_file_path(workspace.join("main.pl"))
            .map_err(|_| "failed to create doc uri")?
            .to_string();

        let server = LspServer::new();
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = Vec::new();
            config.use_system_inc = true;
            config.perl_path = Some("perl".to_string());
            config.perl_args = vec!["-I".to_string(), external_inc.to_string_lossy().to_string()];
        }

        let resolved = server.resolve_module_path_with_uri(
            "System::Inc",
            Some("use System::Inc;\n"),
            Some(&doc_uri),
        );
        assert_eq!(
            resolved,
            Some(module_file),
            "opted-in system @INC should be searched by resolve_module_path_with_uri"
        );

        Ok(())
    }

    // --- PL701 report truthfulness for external PERL5LIB roots (#17362) ---

    /// Serializes process-env mutation of `PERL5LIB` across tests.
    static PERL5LIB_TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Sets `PERL5LIB` for the duration of one test and restores the captured
    /// value on drop. The module-resolution seam reads the env var directly,
    /// so the mutation must be serialized and undone.
    struct Perl5LibTestEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Perl5LibTestEnvGuard {
        // `std::env::set_var` is unsafe in Rust 2024; the static mutex
        // serializes env mutation across tests and `Drop` restores it.
        #[allow(unsafe_code)]
        fn set_perl5lib(value: &str) -> Result<Self, Box<dyn std::error::Error>> {
            let lock = PERL5LIB_TEST_ENV_LOCK
                .lock()
                .map_err(|_| std::io::Error::other("PERL5LIB test env lock poisoned"))?;
            let previous = std::env::var_os("PERL5LIB");
            unsafe { std::env::set_var("PERL5LIB", value) };
            Ok(Self { previous, _lock: lock })
        }
    }

    impl Drop for Perl5LibTestEnvGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => unsafe { std::env::set_var("PERL5LIB", value) },
                None => unsafe { std::env::remove_var("PERL5LIB") },
            }
        }
    }

    /// Fixture for the PL701-truthfulness seam: one registered workspace
    /// folder plus a separate external (absolute, outside-workspace) PERL5LIB
    /// root. Returns the server, the document URI/text of a file that `use`s
    /// `Local::Widget`, and the external root path.
    fn pl701_perl5lib_fixture(
        temp: &Path,
    ) -> Result<(LspServer, String, &'static str, PathBuf), Box<dyn std::error::Error>> {
        let workspace = temp.join("workspace");
        let external = temp.join("poslib");
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(&external)?;

        let doc_uri = Url::from_file_path(workspace.join("comp.pl"))
            .map_err(|_| "failed to create doc uri")?
            .to_string();
        let doc_text = "package Demo;\nuse strict;\nuse warnings;\nuse Local::Widget;\n\nmy $w = Local::Widget->new;\n";

        let server = LspServer::new();
        {
            let mut folders = server.workspace_folders.lock();
            folders.push(
                WorkspaceFolderState::new(
                    Url::from_directory_path(&workspace)
                        .map_err(|_| "failed to create workspace uri")?
                        .to_string(),
                )
                .with_path(workspace)
                .with_effective_workspace_config(
                    perl_lsp_rs_core::config::WorkspaceConfig::default(),
                ),
            );
        }

        Ok((server, doc_uri, doc_text, external))
    }

    /// Issue #17362 reported PL701 "Searched @INC" naming an external absolute
    /// PERL5LIB root that module resolution never searched. On current main the
    /// resolver searches `Perl5LibEnv` roots literally, so the report is only
    /// truthful while this end-to-end seam holds: when the external root
    /// contains the module, the exact resolver seam the PL701 provider consults
    /// must find it there (no PL701), and the report surface must name that
    /// same root with its `PERL5LIB` label.
    #[test]
    fn external_perl5lib_root_with_module_is_searched_and_named_by_the_pl701_report() -> TestResult
    {
        let temp = tempfile::tempdir()?;
        let (server, doc_uri, doc_text, external) = pl701_perl5lib_fixture(temp.path())?;
        let module = external.join("Local").join("Widget.pm");
        fs::create_dir_all(module.parent().ok_or("missing module parent")?)?;
        fs::write(&module, "package Local::Widget; sub ping { 1 } 1;")?;

        let _guard = Perl5LibTestEnvGuard::set_perl5lib(&external.to_string_lossy())?;

        let resolved = server.resolve_module_to_path_with_doc_at_offset(
            "Local::Widget",
            Some(doc_text),
            Some(&doc_uri),
            Some(0),
        );
        let expected_uri = Url::from_file_path(&module)
            .map_err(|_| "failed to create expected module uri")?
            .to_string();
        assert_eq!(
            resolved.as_deref(),
            Some(expected_uri.as_str()),
            "external absolute PERL5LIB root containing the module must be searched \
             (no PL701 may fire for it)"
        );

        let context = server
            .effective_inc_context_for_doc(Some(&doc_uri), Some(doc_text), None)
            .ok_or("expected effective @INC context")?;
        let display = context.search_display_paths();
        let perl5lib_entries: Vec<_> =
            display.iter().filter(|entry| entry.source == "PERL5LIB").collect();
        assert_eq!(
            perl5lib_entries.len(),
            1,
            "exactly one PERL5LIB report entry expected, got: {display:?}"
        );
        assert_eq!(
            perl5lib_entries[0].path,
            external.to_string_lossy(),
            "the PL701 report must name the same external PERL5LIB root the resolver searched"
        );
        Ok(())
    }

    /// Control for the same contract: when the external PERL5LIB root does not
    /// contain the module, the resolver really probes it (returns `None`, so
    /// PL701 fires), and the report truthfully names that probed root — matching
    /// perl's own "@INC entries checked" convention. A root listed under
    /// "Searched @INC" that found nothing is a root that was probed, not one
    /// that was skipped.
    #[test]
    fn missing_module_in_external_perl5lib_root_still_names_that_probed_root() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (server, doc_uri, doc_text, external) = pl701_perl5lib_fixture(temp.path())?;

        let _guard = Perl5LibTestEnvGuard::set_perl5lib(&external.to_string_lossy())?;

        let resolved = server.resolve_module_to_path_with_doc_at_offset(
            "Local::Widget",
            Some(doc_text),
            Some(&doc_uri),
            Some(0),
        );
        assert!(
            resolved.is_none(),
            "module absent from every root must not resolve (PL701 fires): {resolved:?}"
        );

        let context = server
            .effective_inc_context_for_doc(Some(&doc_uri), Some(doc_text), None)
            .ok_or("expected effective @INC context")?;
        let display = context.search_display_paths();
        assert!(
            display
                .iter()
                .any(|entry| entry.source == "PERL5LIB"
                    && entry.path == external.to_string_lossy()),
            "the probed external PERL5LIB root must appear in the searched-roots report, got: {display:?}"
        );
        Ok(())
    }

    #[test]
    fn resolve_uri_proof_counter_increments_on_direct_call() -> TestResult {
        reset_resolve_uri_proof_calls();
        let _ = resolve_module_uri_with_negative_cache_proof(
            "Example::Module",
            "",
            &[],
            &[],
            &[],
            Duration::from_millis(1),
        );
        assert_eq!(resolve_uri_proof_calls(), 1);
        Ok(())
    }

    #[test]
    fn negative_cache_skips_repeat_resolution_for_absent_module() -> TestResult {
        reset_resolve_uri_proof_calls();
        let _results = InjectedResolutionResults::new([
            ModuleUriResolution::NotFound,
            ModuleUriResolution::NotFound,
        ]);
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace)?;
        let workspace_uri = url::Url::from_directory_path(&workspace)
            .map_err(|_| "failed to create workspace uri")?
            .to_string();

        let server = LspServer::new();
        *server.workspace_folders.lock() =
            vec![WorkspaceFolderState::new(workspace_uri).with_path(workspace.clone())];
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = (0..80).map(|index| format!("inc-{index}")).collect();
            config.resolution_timeout_ms = 50;
            config.use_system_inc = false;
            config.use_perl5lib = false;
        }

        assert_eq!(server.resolve_module_to_path("Moo"), None);
        assert_eq!(resolve_uri_proof_calls(), 1, "first miss must resolve once");

        assert_eq!(server.resolve_module_to_path("Moo"), None);
        assert_eq!(
            resolve_uri_proof_calls(),
            1,
            "cached absent module must not re-enter URI resolution"
        );

        server.clear_module_resolution_negative_cache();
        let _ = server.resolve_module_to_path("Moo");
        assert_eq!(
            resolve_uri_proof_calls(),
            2,
            "cleared cache must allow another resolution attempt"
        );

        Ok(())
    }

    #[test]
    fn negative_cache_invalidates_for_pm_uri_changes() -> TestResult {
        reset_resolve_uri_proof_calls();
        let _results = InjectedResolutionResults::new([
            ModuleUriResolution::NotFound,
            ModuleUriResolution::NotFound,
        ]);
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace)?;
        let workspace_uri = url::Url::from_directory_path(&workspace)
            .map_err(|_| "failed to create workspace uri")?
            .to_string();

        let server = LspServer::new();
        *server.workspace_folders.lock() =
            vec![WorkspaceFolderState::new(workspace_uri).with_path(workspace.clone())];
        {
            let mut config = server.workspace_config.lock();
            config.use_system_inc = false;
            config.use_perl5lib = false;
        }

        assert_eq!(server.resolve_module_to_path("Moo"), None);
        assert_eq!(resolve_uri_proof_calls(), 1);

        server.invalidate_module_resolution_negative_cache_for_uri("file:///tmp/readme.txt");
        assert_eq!(server.resolve_module_to_path("Moo"), None);
        assert_eq!(
            resolve_uri_proof_calls(),
            1,
            "non-module watcher subjects must not clear the negative cache"
        );

        server.invalidate_module_resolution_negative_cache_for_uri("file:///lib/Moo.pm");
        let _ = server.resolve_module_to_path("Moo");
        assert_eq!(
            resolve_uri_proof_calls(),
            2,
            "a .pm watcher subject must clear cached absent results"
        );

        Ok(())
    }

    #[test]
    fn negative_cache_open_document_bypasses_cached_miss() -> TestResult {
        reset_resolve_uri_proof_calls();
        let _results = InjectedResolutionResults::new([ModuleUriResolution::NotFound]);
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(workspace.join("lib"))?;
        let workspace_uri = url::Url::from_directory_path(&workspace)
            .map_err(|_| "failed to create workspace uri")?
            .to_string();

        let server = LspServer::new();
        *server.workspace_folders.lock() =
            vec![WorkspaceFolderState::new(workspace_uri).with_path(workspace.clone())];
        {
            let mut config = server.workspace_config.lock();
            config.use_system_inc = false;
            config.use_perl5lib = false;
        }

        assert_eq!(server.resolve_module_to_path("Foo::Bar"), None);
        assert_eq!(resolve_uri_proof_calls(), 1);

        let module_uri = url::Url::from_file_path(workspace.join("lib").join("Foo").join("Bar.pm"))
            .map_err(|_| "failed to create module uri")?
            .to_string();
        server.test_handle_did_open(Some(serde_json::json!({
            "textDocument": {
                "uri": module_uri,
                "languageId": "perl",
                "version": 1,
                "text": "package Foo::Bar; 1;\n"
            }
        })))?;

        let resolved = server.resolve_module_to_path("Foo::Bar");
        assert!(
            resolved.as_deref() == Some(perl_uri::uri_key(&module_uri).as_str()),
            "open buffer must satisfy module resolution despite a cached miss, got: {resolved:?}"
        );
        assert_eq!(
            resolve_uri_proof_calls(),
            2,
            "bypassing the cache must re-enter URI resolution once"
        );

        Ok(())
    }

    #[test]
    fn negative_cache_clears_when_workspace_folder_is_added() -> TestResult {
        reset_resolve_uri_proof_calls();
        let _results = InjectedResolutionResults::new([ModuleUriResolution::NotFound]);
        let temp = tempfile::tempdir()?;
        let folder_a = temp.path().join("folder-a");
        let folder_b = temp.path().join("folder-b");
        fs::create_dir_all(folder_a.join("lib"))?;
        fs::create_dir_all(folder_b.join("lib").join("Foo"))?;
        fs::write(folder_b.join("lib").join("Foo").join("Bar.pm"), "package Foo::Bar; 1;\n")?;

        let folder_a_uri = url::Url::from_directory_path(&folder_a)
            .map_err(|_| "failed to create folder-a uri")?
            .to_string();
        let folder_b_uri = url::Url::from_directory_path(&folder_b)
            .map_err(|_| "failed to create folder-b uri")?
            .to_string();

        let server = LspServer::new();
        *server.workspace_folders.lock() =
            vec![WorkspaceFolderState::new(folder_a_uri).with_path(folder_a.clone())];
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["lib".to_string()];
            config.use_system_inc = false;
            config.use_perl5lib = false;
        }

        assert_eq!(server.resolve_module_to_path("Foo::Bar"), None);
        assert_eq!(resolve_uri_proof_calls(), 1);
        assert_eq!(server.resolve_module_to_path("Foo::Bar"), None);
        assert_eq!(resolve_uri_proof_calls(), 1, "cached miss must skip resolution");

        server.handle_did_change_workspace_folders(Some(serde_json::json!({
            "event": {
                "added": [{ "uri": folder_b_uri, "name": "folder-b" }],
                "removed": []
            }
        })))?;

        let resolved = server.resolve_module_to_path("Foo::Bar");
        assert!(
            resolved.is_some(),
            "added workspace folder must invalidate cached misses, got: {resolved:?}"
        );
        assert_eq!(
            resolve_uri_proof_calls(),
            2,
            "folder membership change must allow another resolution attempt"
        );

        Ok(())
    }

    #[test]
    fn negative_cache_clears_on_did_create_files() -> TestResult {
        reset_resolve_uri_proof_calls();
        let _results = InjectedResolutionResults::new([ModuleUriResolution::NotFound]);
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(workspace.join("lib").join("Foo"))?;
        let module_path = workspace.join("lib").join("Foo").join("Bar.pm");
        let workspace_uri = url::Url::from_directory_path(&workspace)
            .map_err(|_| "failed to create workspace uri")?
            .to_string();
        let module_uri = url::Url::from_file_path(&module_path)
            .map_err(|_| "failed to create module uri")?
            .to_string();

        let server = LspServer::new();
        *server.workspace_folders.lock() =
            vec![WorkspaceFolderState::new(workspace_uri).with_path(workspace.clone())];
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["lib".to_string()];
            config.use_system_inc = false;
            config.use_perl5lib = false;
        }

        assert_eq!(server.resolve_module_to_path("Foo::Bar"), None);
        assert_eq!(resolve_uri_proof_calls(), 1);
        assert_eq!(server.resolve_module_to_path("Foo::Bar"), None);
        assert_eq!(resolve_uri_proof_calls(), 1, "cached miss must skip resolution");

        fs::write(&module_path, "package Foo::Bar; 1;\n")?;
        server.handle_did_create_files(Some(serde_json::json!({
            "files": [{ "uri": module_uri }]
        })))?;

        // The disk result keeps the workspace's spelling, also when the temp
        // root is a Windows 8.3 alias or sits behind a symlink (#19930).
        let expected_uri = perl_uri::fs_path_to_uri(&module_path)?;
        let resolved = server.resolve_module_to_path("Foo::Bar");
        assert_eq!(
            resolved.as_deref(),
            Some(expected_uri.as_str()),
            "didCreateFiles must clear cached misses for new .pm files"
        );
        assert_eq!(resolve_uri_proof_calls(), 2, "the new file must trigger one fresh lookup");

        Ok(())
    }

    #[test]
    fn negative_cache_does_not_suppress_retry_after_timeout() -> TestResult {
        reset_resolve_uri_proof_calls();
        let _results = InjectedResolutionResults::new([
            ModuleUriResolution::TimedOut,
            ModuleUriResolution::NotFound,
        ]);
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace)?;
        let workspace_uri = url::Url::from_directory_path(&workspace)
            .map_err(|_| "failed to create workspace uri")?
            .to_string();

        let server = LspServer::new();
        *server.workspace_folders.lock() =
            vec![WorkspaceFolderState::new(workspace_uri).with_path(workspace.clone())];
        {
            let mut config = server.workspace_config.lock();
            config.include_paths = vec!["lib".to_string()];
            config.use_system_inc = false;
            config.use_perl5lib = false;
        }

        assert_eq!(server.resolve_module_to_path("Moo"), None);
        assert_eq!(resolve_uri_proof_calls(), 1);
        assert_eq!(server.resolve_module_to_path("Moo"), None);
        assert_eq!(resolve_uri_proof_calls(), 2, "TimedOut must not be cached as an absent module");
        assert_eq!(server.resolve_module_to_path("Moo"), None);
        assert_eq!(resolve_uri_proof_calls(), 2, "completed NotFound must be cached");
        RESOLVE_URI_PROOF_RESULTS.with(|results| {
            assert!(results.borrow().is_empty(), "both injected outcomes must be consumed");
        });

        Ok(())
    }

    /// A trusted absolute root (`PERL5LIB`) can lead into another workspace
    /// folder. The answer uses the path that folder was opened with (#19930).
    #[cfg(unix)]
    #[test]
    fn absolute_root_into_another_linked_folder_keeps_the_opened_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        std::fs::create_dir_all(base.join("own"))?;
        std::fs::create_dir_all(base.join("real/lib/Foo"))?;
        std::fs::write(base.join("real/lib/Foo/Util.pm"), "package Foo::Util;\n1;\n")?;
        std::os::unix::fs::symlink(base.join("real"), base.join("linked"))?;
        let own = perl_uri::fs_path_to_uri(base.join("own"))?;
        let linked = perl_uri::fs_path_to_uri(base.join("linked"))?;
        let root = perl_module::IncRoot {
            kind: perl_module::IncRootKind::Perl5LibEnv,
            path: base.join("real/lib"),
            precedence: 0,
            source: "test".to_string(),
        };
        let expected = perl_uri::fs_path_to_uri(base.join("linked/lib/Foo/Util.pm"))?;
        assert_eq!(
            resolve_module_uri_for_folder(
                "Foo::Util",
                &own,
                &[],
                &[own.clone(), linked],
                &[root],
                Duration::from_secs(5),
            ),
            ModuleUriResolution::Resolved(expected)
        );
        Ok(())
    }

    /// A file open under both its real path and the project's symlink is answered
    /// under the project's path, whichever tab is listed first (#19984).
    #[cfg(unix)]
    #[test]
    fn a_file_open_under_two_paths_keeps_the_projects_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        std::fs::create_dir_all(base.join("real/lib"))?;
        std::fs::write(base.join("real/lib/Util.pm"), "package Util;\n1;\n")?;
        std::os::unix::fs::symlink(base.join("real"), base.join("linked"))?;
        let own = perl_uri::fs_path_to_uri(base.join("linked"))?;
        let expected = perl_uri::fs_path_to_uri(base.join("linked/lib/Util.pm"))?;
        let real = perl_uri::fs_path_to_uri(base.join("real/lib/Util.pm"))?;
        let root = perl_module::IncRoot {
            kind: perl_module::IncRootKind::WorkspaceRelative,
            path: "lib".into(),
            precedence: 0,
            source: "test".to_string(),
        };
        for open in [[real.clone(), expected.clone()], [expected.clone(), real]] {
            assert_eq!(
                resolve_module_uri_for_folder(
                    "Util",
                    &own,
                    &open,
                    std::slice::from_ref(&own),
                    std::slice::from_ref(&root),
                    Duration::from_secs(5),
                ),
                ModuleUriResolution::Resolved(expected.clone())
            );
        }
        Ok(())
    }

    /// An open document needs no filesystem budget, so it still answers when the
    /// search of the caller's folder runs out of time (#19838).
    #[test]
    fn an_open_module_answers_after_the_folder_search_times_out()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let own = perl_uri::fs_path_to_uri(temp.path())?;
        let open = perl_uri::fs_path_to_uri(temp.path().join("lib/Fresh.pm"))?;
        let roots = [perl_module::IncRoot {
            kind: perl_module::IncRootKind::WorkspaceRelative,
            path: "lib".into(),
            precedence: 0,
            source: "test".to_string(),
        }];
        let resolve = |open_documents: &[String]| {
            resolve_module_uri_for_folder(
                "Fresh",
                &own,
                open_documents,
                std::slice::from_ref(&own),
                &roots,
                Duration::ZERO,
            )
        };
        assert_eq!(resolve(&[]), ModuleUriResolution::TimedOut);
        assert_eq!(
            resolve(std::slice::from_ref(&open)),
            ModuleUriResolution::Resolved(open.clone())
        );
        Ok(())
    }

    /// The caller's own copy wins over the same module on an absolute root, and
    /// looking up its spelling does not switch to the other file (#19838).
    #[test]
    fn own_copy_wins_over_the_same_module_on_an_absolute_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        for copy in ["own/lib", "other/lib"] {
            std::fs::create_dir_all(base.join(copy))?;
            std::fs::write(base.join(copy).join("Util.pm"), "package Util;\n1;\n")?;
        }
        let own = perl_uri::fs_path_to_uri(base.join("own"))?;
        let other = perl_uri::fs_path_to_uri(base.join("other"))?;
        let root = |kind, path, precedence| perl_module::IncRoot {
            kind,
            path,
            precedence,
            source: "test".to_string(),
        };
        let roots = [
            root(perl_module::IncRootKind::WorkspaceRelative, "lib".into(), 0),
            root(perl_module::IncRootKind::Perl5LibEnv, base.join("other/lib"), 1),
        ];
        let expected = perl_uri::fs_path_to_uri(base.join("own/lib/Util.pm"))?;
        assert_eq!(
            resolve_module_uri_for_folder(
                "Util",
                &own,
                &[],
                &[other, own.clone()],
                &roots,
                Duration::from_secs(5),
            ),
            ModuleUriResolution::Resolved(expected)
        );
        Ok(())
    }
}
