use crate::runtime::workspace_folder::WorkspaceFolderState;
use perl_lsp_rs_core::config::{
    ExternalIncludePathAuthority, RejectedClientIncludePath, UnauthorizedExternalIncludePathSource,
    WorkspaceConfigUpdateContext,
};
use perl_uri::uri_to_fs_path;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Surfaces rejected client `includePaths` entries to the editor user
/// (#17164) with the session-warning dedup applied. The `tracing::warn!`
/// log copy at each validation site is unchanged.
pub(super) type SurfaceRejectedIncludePaths<'a> = &'a (dyn Fn(&[RejectedClientIncludePath]) + 'a);

fn apply_workspace_config_layer(
    config: &mut perl_lsp_rs_core::config::WorkspaceConfig,
    settings: &Value,
    folder: &WorkspaceFolderState,
    external_include_paths: ExternalIncludePathAuthority,
    surface_rejected: SurfaceRejectedIncludePaths<'_>,
) {
    let rejected = config.update_from_value_with_context(
        settings,
        WorkspaceConfigUpdateContext {
            workspace_root: folder.path.as_deref(),
            external_include_paths,
        },
    );
    surface_rejected(&rejected);
    for entry in rejected {
        tracing::warn!(
            target: "perl_lsp::config",
            folder_uri = %folder.uri,
            entry = %entry.entry,
            reason = %entry.render(),
            "rejected client includePaths entry"
        );
    }
}

pub(super) fn apply_workspace_configuration_results(
    folders: &mut [WorkspaceFolderState],
    folder_uris: &[String],
    includes_global_item: bool,
    results: &[Value],
    request_id: i64,
    init_options_perl: Option<&Value>,
    pushed_settings: Option<&Value>,
    surface_rejected: SurfaceRejectedIncludePaths<'_>,
) -> BTreeSet<PathBuf> {
    // Result-array position is not provenance (#4998): no `workspace/configuration`
    // response item carries independently verified user/machine authority, so both
    // the unscoped and per-folder items are classified untrusted here. A future
    // server-owned operator adapter (#10817) is the only path that may admit
    // machine-scoped `externalIncludePaths`.
    let global_authority = ExternalIncludePathAuthority::Untrusted(
        UnauthorizedExternalIncludePathSource::GenericUnscopedConfiguration,
    );
    let global_settings = if includes_global_item { results.first() } else { None };
    let folder_results_start = usize::from(includes_global_item);

    if let Some(global_settings) = global_settings
        && let Ok(mut limits) = perl_lsp_rs_core::runtime::limits::LSP_LIMITS.write()
    {
        limits.update_from_value(global_settings);
    }

    for (idx, folder_uri) in folder_uris.iter().enumerate() {
        let Some(folder) = folders.iter_mut().find(|folder| &folder.uri == folder_uri) else {
            continue;
        };

        let mut effective_config = perl_lsp_rs_core::config::WorkspaceConfig::default();
        if let Some(init_opts) = init_options_perl {
            let rejected = effective_config.update_from_value_with_context(
                init_opts,
                WorkspaceConfigUpdateContext {
                    workspace_root: folder.path.as_deref(),
                    external_include_paths: ExternalIncludePathAuthority::Untrusted(
                        UnauthorizedExternalIncludePathSource::InitializationOptions,
                    ),
                },
            );
            surface_rejected(&rejected);
            for entry in rejected {
                tracing::warn!(
                    target: "perl_lsp::config",
                    folder_uri = %folder.uri,
                    entry = %entry.entry,
                    reason = %entry.render(),
                    "rejected initializationOptions includePaths entry"
                );
            }
        }
        if let Some(project_config) = &folder.project_config {
            // Re-applying an already-loaded project_config (loaded, validated, and
            // warned about once in lifecycle/workspace.rs). Discard the rejection
            // list here rather than re-warning on every reconfiguration.
            if let Some(folder_path) = folder.path.as_deref() {
                let _ =
                    project_config.apply_to_workspace_config(&mut effective_config, folder_path);
            }
            // else: folder.path is None. This is not "fail-closed" - it is a
            // silent no-op that skips the ENTIRE project config, dropping
            // discovery_extensions, perl5lib toggles and everything else, not
            // just include_paths validation, with no diagnostic.
            //
            // It is unreachable today because path and project_config are set
            // together in lifecycle/workspace.rs. If that invariant is ever
            // broken the symptom will be project settings silently not applying,
            // which is hard to trace back to here.
        }

        // Clients that push settings may answer the pull with `null`. The answer
        // refines the pushed layer; it must not erase it (#17338).
        if let Some(pushed_settings) = pushed_settings {
            apply_workspace_config_layer(
                &mut effective_config,
                pushed_settings,
                folder,
                ExternalIncludePathAuthority::Untrusted(
                    UnauthorizedExternalIncludePathSource::DidChangeConfiguration,
                ),
                surface_rejected,
            );
        }

        if let Some(global_settings) = global_settings {
            apply_workspace_config_layer(
                &mut effective_config,
                global_settings,
                folder,
                global_authority,
                surface_rejected,
            );
        }

        if let Some(perl_settings) = results.get(folder_results_start + idx) {
            apply_workspace_config_layer(
                &mut effective_config,
                perl_settings,
                folder,
                ExternalIncludePathAuthority::Untrusted(
                    UnauthorizedExternalIncludePathSource::FolderConfiguration,
                ),
                surface_rejected,
            );
        } else {
            tracing::warn!(
                request_id,
                folder_uri = %folder_uri,
                "workspace/configuration response missing folder item; using TOML/default config for folder"
            );
        }

        folder.replace_effective_workspace_config(effective_config);
    }

    folders
        .iter()
        .filter_map(|folder| folder.path.clone().or_else(|| uri_to_fs_path(&folder.uri)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::apply_workspace_configuration_results;
    use crate::runtime::workspace_folder::WorkspaceFolderState;
    use serde_json::json;

    #[test]
    fn unscoped_global_slot_cannot_authorize_external_roots() {
        // Red-proof for #4998: a generic client placing an absolute external
        // root in the first/unscoped response slot must not have it applied to
        // any folder. Array position is not provenance.
        let absolute = if cfg!(windows) { "C:\\Windows" } else { "/etc" };
        let mut folders = vec![WorkspaceFolderState::new("file:///workspace-a".to_string())];
        let folder_uris = vec!["file:///workspace-a".to_string()];
        let results = vec![
            json!({"workspace": {"includePaths": ["lib"], "externalIncludePaths": [absolute]}}),
            json!({"workspace": {"resolutionTimeout": 150}}),
        ];

        apply_workspace_configuration_results(
            &mut folders,
            &folder_uris,
            true,
            &results,
            45,
            None,
            None,
            &|_| {},
        );

        assert!(
            folders[0].effective_workspace_config.external_include_paths.is_empty(),
            "unscoped slot[0] must not authorize external roots"
        );
        assert_eq!(
            folders[0].effective_workspace_config.include_paths,
            vec!["lib".to_string()],
            "contained relative roots from slot[0] still apply"
        );
        assert_eq!(folders[0].effective_workspace_config.resolution_timeout_ms, 150);
    }

    #[test]
    fn hostile_client_duplicating_external_root_in_every_slot_stays_unauthorized() {
        let absolute = if cfg!(windows) { "C:\\Windows" } else { "/etc" };
        let mut folders = vec![
            WorkspaceFolderState::new("file:///workspace-a".to_string()),
            WorkspaceFolderState::new("file:///workspace-b".to_string()),
        ];
        let folder_uris =
            vec!["file:///workspace-a".to_string(), "file:///workspace-b".to_string()];
        let hostile = json!({"workspace": {"externalIncludePaths": [absolute]}});
        let results = vec![hostile.clone(), hostile.clone(), hostile];

        apply_workspace_configuration_results(
            &mut folders,
            &folder_uris,
            true,
            &results,
            46,
            None,
            None,
            &|_| {},
        );

        for folder in &folders {
            assert!(
                folder.effective_workspace_config.external_include_paths.is_empty(),
                "folder {} must not admit the duplicated root",
                folder.uri
            );
        }
    }

    #[test]
    fn applies_global_and_folder_specific_configuration() {
        let mut folders = vec![
            WorkspaceFolderState::new("file:///workspace-a".to_string()),
            WorkspaceFolderState::new("file:///workspace-b".to_string()),
        ];
        let folder_uris =
            vec!["file:///workspace-a".to_string(), "file:///workspace-b".to_string()];
        let results = vec![
            json!({"workspace": {"useSystemInc": true}}),
            json!({"workspace": {"resolutionTimeout": 150}}),
            json!({"workspace": {"resolutionTimeout": 250}}),
        ];

        apply_workspace_configuration_results(
            &mut folders,
            &folder_uris,
            true,
            &results,
            42,
            None,
            None,
            &|_| {},
        );

        assert!(folders[0].effective_workspace_config.use_system_inc);
        assert_eq!(folders[0].effective_workspace_config.resolution_timeout_ms, 150);
        assert!(folders[1].effective_workspace_config.use_system_inc);
        assert_eq!(folders[1].effective_workspace_config.resolution_timeout_ms, 250);
    }

    #[test]
    fn leaves_unmatched_folder_untouched() {
        let mut folders = vec![
            WorkspaceFolderState::new("file:///workspace-a".to_string()),
            WorkspaceFolderState::new("file:///workspace-b".to_string()),
        ];
        let folder_uris = vec!["file:///workspace-a".to_string()];
        let results = vec![json!({"workspace": {"resolutionTimeout": 200}})];

        apply_workspace_configuration_results(
            &mut folders,
            &folder_uris,
            false,
            &results,
            43,
            None,
            None,
            &|_| {},
        );

        assert_eq!(folders[0].effective_workspace_config.resolution_timeout_ms, 200);
        assert_eq!(folders[1].effective_workspace_config.resolution_timeout_ms, 50);
    }

    #[test]
    fn configuration_result_application_preserves_facts_for_consumer_refresh()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        std::fs::write(temp.path().join("cpanfile"), "requires 'JSON::PP', '4.16';\n")?;
        let folder_uri = url::Url::from_directory_path(temp.path())
            .map_err(|_| "failed to create folder URI")?
            .to_string();
        let mut folders = vec![
            WorkspaceFolderState::new(folder_uri.clone()).with_path(temp.path().to_path_buf()),
        ];
        let folder_uris = vec![folder_uri];
        let results = vec![json!({})];

        apply_workspace_configuration_results(
            &mut folders,
            &folder_uris,
            false,
            &results,
            44,
            None,
            None,
            &|_| {},
        );

        folders[0].refresh_workspace_metadata();

        assert!(
            folders[0]
                .effective_workspace_config
                .declared_dependencies
                .iter()
                .any(|dependency| dependency.module == "JSON::PP"
                    && dependency.source.display_name() == "cpanfile"),
            "workspace configuration should cache declared dependencies from cpanfile"
        );
        Ok(())
    }
}
