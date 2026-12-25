//! Keep the index current when a file event names a folder (#19932).
//!
//! Editors report a renamed, moved or copied-in folder as one event for the
//! folder, without events for the files inside, so the server has to look for
//! those files itself. It asks the same discovery the startup scan uses, so
//! ignored folders, links and extensions follow one set of rules.
//!
//! The listing runs on the file-watcher worker, never on the thread that
//! handles requests and edits.

use super::super::LspServer;
use super::super::file_discovery::{DiscoveryConfig, discover_perl_files_with_config};
use super::{path_is_in_current_workspace, read_perl_source_file};
use crate::runtime::workspace_folder::WorkspaceFolderState;
use perl_uri::uri_to_fs_path;
use perl_workspace::ignore::path_contains_skipped_component_with_extra;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

/// The path `uri` names, when that is a folder on disk now.
pub(super) fn folder_path_from_uri(uri: &str) -> Option<PathBuf> {
    uri_to_fs_path(uri).filter(|path| path.is_dir())
}

/// Whether listing `root` can find indexable files below `folder`.
///
/// Builds and package installs create many folders the startup scan never
/// enters. Dropping those here avoids listing the workspace for nothing.
fn listing_can_reach(root: &Path, folder: &Path, workspace: &WorkspaceFolderState) -> bool {
    if root.starts_with(folder) {
        return true;
    }
    let Ok(relative) = folder.strip_prefix(root) else {
        return false;
    };
    let config = &workspace.effective_workspace_config;
    let skipped = DiscoveryConfig::new(Vec::new(), config.discovery_extra_skipped_dirs.clone())
        .extra_skipped_dirs;
    !path_contains_skipped_component_with_extra(relative, &skipped)
        || config.include_paths.iter().any(|include_path| {
            let include_root = root.join(include_path);
            include_root.starts_with(folder) || folder.starts_with(&include_root)
        })
}

impl LspServer {
    /// Queue a look inside a created, renamed or changed folder.
    ///
    /// When the watcher queue cannot take it (overflow, or no worker), a
    /// background workspace scan finds the files instead, so the caller never
    /// lists a folder itself. Don't call this with `indexing_transition_lock`
    /// held: starting a scan takes it.
    pub(super) fn queue_folder_reindex(&self, uri: &str) {
        self.clear_module_resolution_negative_cache();
        if !self.schedule_file_watcher_uri(uri) {
            self.start_workspace_indexing();
        }
    }

    /// Bring the index in line with what is on disk below `folders`, a map
    /// from each folder's path to the URI its event used.
    pub(super) fn reindex_folders(&self, folders: &BTreeMap<PathBuf, String>) {
        // A folder can hold modules the index leaves out, such as an installed
        // dependency tree, so a module that was missing may exist now.
        self.clear_module_resolution_negative_cache();
        let Some(coordinator) = self.coordinator() else {
            return;
        };
        let index = coordinator.index();

        // Clients merge a delete and a create of the same folder into one
        // change, so files indexed below it may be gone. So is a script that
        // a folder of the same name replaced.
        let gone: Vec<String> = index
            .document_store()
            .all_documents()
            .into_iter()
            .filter(|document| {
                uri_to_fs_path(&document.uri).is_some_and(|path| {
                    folders.contains_key(&path)
                        || path.ancestors().any(|ancestor| folders.contains_key(ancestor))
                            && self.is_gone(&path)
                })
            })
            .map(|document| document.uri)
            .collect();
        self.clear_closed_files(gone);

        let workspace_folders = self.workspace_folders.lock().clone();
        let mut files = BTreeSet::new();
        for workspace in &workspace_folders {
            let Some(root) = workspace.path.clone().or_else(|| uri_to_fs_path(&workspace.uri))
            else {
                continue;
            };
            let wanted: HashSet<&Path> = folders
                .keys()
                .map(PathBuf::as_path)
                .filter(|folder| {
                    listing_can_reach(&root, folder, workspace)
                        && std::fs::read_dir(folder)
                            .is_ok_and(|mut entries| entries.next().is_some())
                })
                .collect();
            if wanted.is_empty() {
                continue;
            }
            // One listing per workspace folder, however many folders changed:
            // a branch switch can create hundreds at once.
            let config = &workspace.effective_workspace_config;
            let discovery = discover_perl_files_with_config(
                &root,
                &config.include_paths,
                &DiscoveryConfig::new(
                    config.discovery_extra_extensions.clone(),
                    config.discovery_extra_skipped_dirs.clone(),
                ),
            );
            files.extend(
                discovery
                    .files
                    .into_iter()
                    .filter(|file| file.ancestors().any(|ancestor| wanted.contains(ancestor))),
            );
        }

        let mut updated_folders: BTreeSet<&String> = BTreeSet::new();
        let mut limit_reported = false;
        for path in files {
            let Ok(uri) = url::Url::from_file_path(&path).map(|url| url.to_string()) else {
                continue;
            };
            let known_text = index.document_store().get_text(&uri);
            if known_text.is_none() && index.file_count() >= coordinator.limits().max_files {
                // The index refuses new files at its limit and says so in its
                // state. One refusal is enough; don't read the rest.
                if limit_reported {
                    continue;
                }
                limit_reported = true;
            }
            // Leave unchanged files alone, so that their symbols don't vanish
            // for a moment while they are indexed again.
            if known_text.is_some()
                && read_perl_source_file(&path, &self.discovery_admission_config(&path))
                    .is_ok_and(|disk_text| disk_text == known_text)
            {
                continue;
            }
            self.process_file_watcher_uri_immediate(&uri);
            // The folder can be moved again, or its workspace folder removed,
            // while this runs. That event clears what is indexed by then, so
            // take back a file that was indexed after it.
            if self.is_gone(&path) {
                self.clear_closed_files(vec![uri]);
                continue;
            }
            if !self.document_is_open(&uri) && index.document_store().is_open(&uri) {
                updated_folders
                    .extend(path.ancestors().filter_map(|ancestor| folders.get(ancestor)));
            }
        }

        // A large copy may still be running, and clients can miss events in
        // folders that were created moments ago. Look again until nothing new
        // turns up.
        for uri in &updated_folders {
            self.schedule_file_watcher_uri(uri);
        }
        if !updated_folders.is_empty()
            && let Err(error) = self.refresh_controller.refresh_non_diagnostic_providers(self)
        {
            tracing::warn!(%error, "Failed to refresh client after indexing changed folders");
        }
    }

    /// Whether the file, or the workspace folder that held it, is gone.
    fn is_gone(&self, path: &Path) -> bool {
        matches!(path.try_exists(), Ok(false))
            || !path_is_in_current_workspace(path, &self.workspace_folders.lock())
    }

    /// Drop the facts of files that no editor buffer owns.
    fn clear_closed_files(&self, mut uris: Vec<String>) {
        let Some(coordinator) = self.coordinator() else {
            return;
        };
        let _transition = self.indexing_transition_lock.lock();
        uris.retain(|uri| !self.document_is_open(uri));
        coordinator.index().remove_files(&uris);
    }
}

#[cfg(test)]
mod tests;
