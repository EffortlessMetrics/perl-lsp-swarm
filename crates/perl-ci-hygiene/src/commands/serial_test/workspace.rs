//! Schedule complete module trees together. Only owned identities and
//! diagnostics cross threads, never the parsed syn files or their spans.

use super::{
    Sites, may_reset_directory, parse_files, scan_parsed, scan_paths, walk_workspace_rust_files,
};
use color_eyre::eyre::{Report, Result, eyre};
use std::path::{Component, Path, PathBuf};

// Parsing nested Rust syntax on a spawned thread needs more than the
// default thread stack. At most four workers parse this inventory.
const MAX_WORKERS: usize = 4;
const WORKER_STACK: usize = 16 * 1024 * 1024;

// Keep the same bytes for a combined scan and defer read errors until
// parsing so diagnostics retain the original path order.
pub(super) struct Source {
    pub(super) path: PathBuf,
    pub(super) text: std::io::Result<String>,
}

impl Source {
    fn read(path: PathBuf) -> Self {
        let text = std::fs::read_to_string(&path);
        Self { path, text }
    }

    fn package(&self, crates: &Path) -> Option<&std::ffi::OsStr> {
        self.path.strip_prefix(crates).ok()?.iter().next()
    }

    fn bytes(&self) -> usize {
        self.text.as_ref().map_or(0, String::len)
    }
}

pub(super) fn read(repo_root: &Path) -> Vec<Source> {
    walk_workspace_rust_files(repo_root).into_iter().map(Source::read).collect()
}

pub(super) fn scan(repo_root: &Path, files: &[Source], workers: usize) -> Result<Sites> {
    let crates = repo_root.join("crates");
    // A top-level crates/*.rs can declare modules inside a package. Windows
    // verbatim paths also normalize .. in Path::join, so a relative #[path]
    // there can escape the package and still resolve to a known file.
    let verbatim = matches!(repo_root.components().next(),
        Some(Component::Prefix(p)) if p.kind().is_verbatim());
    if workers < 2 || verbatim || files.iter().any(|f| f.path.parent() == Some(crates.as_path())) {
        return scan_paths(repo_root, files);
    }

    // Each crate and all of xtask stay together, including inline modules,
    // external test files and helpers outside Cargo's target census.
    let mut roots = files
        .chunk_by(|a, b| a.package(&crates) == b.package(&crates))
        .enumerate()
        .map(|(order, group)| (group.iter().map(Source::bytes).sum::<usize>(), (order, group)))
        .collect::<Vec<_>>();
    if roots.len() < 2 {
        return scan_paths(repo_root, files);
    }

    // Place the largest roots first. Drop each syntax tree on its worker.
    roots.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
    let mut lanes = vec![Lane::default(); workers.min(MAX_WORKERS).min(roots.len())];
    for (bytes, group) in roots {
        let lane = lanes
            .iter_mut()
            .min_by_key(|lane| lane.bytes)
            .ok_or_else(|| eyre!("missing serial test inventory worker"))?;
        lane.bytes += bytes;
        lane.roots.push(group);
    }
    let mut results = execute(repo_root, lanes)?;
    // Source order determines the first diagnostic, independent of workload.
    results.sort_by_key(|(order, _)| *order);
    let mut sites = Sites::default();
    for (_, result) in results {
        let Some(part) = result? else {
            return scan_paths(repo_root, files);
        };
        sites.unguarded.extend(part.unguarded);
        sites.guarded.extend(part.guarded);
    }
    Ok(sites)
}

#[derive(Clone, Default)]
struct Lane<'a> {
    bytes: usize,
    roots: Vec<(usize, &'a [Source])>,
}

type Scan = (usize, Result<Option<Sites>>);

fn scan_partition(repo_root: &Path, files: &[Source]) -> Result<Option<Sites>> {
    let parsed = parse_files(repo_root, files)?;
    // An absolute path may even refer back to the current module. Defer the
    // whole graph before walking any edge, so an earlier source error wins.
    if parsed.iter().any(|file| may_reset_directory(&file.syntax.items)) {
        return Ok(None);
    }
    Ok(Some(scan_parsed(&parsed)))
}

impl Lane<'_> {
    fn run(self, repo_root: &Path) -> Vec<Scan> {
        self.roots
            .into_iter()
            .map(|(order, group)| (order, scan_partition(repo_root, group)))
            .collect()
    }
}

fn execute(repo_root: &Path, lanes: Vec<Lane<'_>>) -> Result<Vec<Scan>> {
    let partitions = std::thread::scope(|scope| {
        let handles = lanes
            .into_iter()
            .map(|lane| {
                std::thread::Builder::new()
                    .stack_size(WORKER_STACK)
                    .spawn_scoped(scope, move || lane.run(repo_root))
            })
            .collect::<Vec<_>>();
        // Join every worker before propagating an error.
        handles
            .into_iter()
            .map(|handle| handle?.join().map_err(worker_failure))
            .collect::<Vec<Result<_>>>()
    });
    let mut results = Vec::new();
    for partition in partitions {
        results.extend(partition?);
    }
    Ok(results)
}

fn worker_failure(payload: Box<dyn std::any::Any + Send>) -> Report {
    let reason = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("unknown panic payload");
    eyre!("serial test inventory worker failed: {reason}")
}
