// The contract target exercises the schema/event core and the shared runner
// failure paths (#8734). Items consumed only by `emacs_host_run` remain in
// this included support module so both surfaces share one implementation.
#![allow(dead_code)]

#[path = "support/emacs_host_runner.rs"]
mod emacs_host_runner;

use anyhow::{Context as _, Result, bail, ensure};
use emacs_host_runner::{
    DRIVER_SCHEMA_VERSION, DriverEvent, DriverEventKind, RUN_PLAN_SCHEMA_VERSION,
    default_not_proven_diagnostics, parse_driver_event_prefix, validate_driver_events,
};
use std::collections::BTreeMap;
use xtask::editor_client_compat::{DiagnosticMode, DiagnosticsIdentity};

fn event(sequence: u64, kind: DriverEventKind) -> DriverEvent {
    DriverEvent {
        schema_version: DRIVER_SCHEMA_VERSION.to_string(),
        sequence,
        kind,
        details: BTreeMap::new(),
    }
}

/// `validate_driver_events` pairs host actions by their `action_id` detail, so
/// an action event without one is rejected before any ordering rule is reached.
/// Building the accepted trace without these details did not merely fail the
/// positive test: it also made every negative test below pass for the wrong
/// reason, since a missing `action_id` rejects the trace on its own.
fn action_event(sequence: u64, kind: DriverEventKind, action_id: &str) -> DriverEvent {
    let mut observation = event(sequence, kind);
    observation.details.insert("action_id".to_string(), action_id.to_string());
    observation
}

fn complete_events() -> Vec<DriverEvent> {
    vec![
        event(1, DriverEventKind::HostStarted),
        event(2, DriverEventKind::ClientLoaded),
        event(3, DriverEventKind::RegistrationSelected),
        event(4, DriverEventKind::InitializeObserved),
        event(5, DriverEventKind::WorkspaceReady),
        event(6, DriverEventKind::BufferOpened),
        action_event(7, DriverEventKind::HostActionStarted, "rename_module"),
        action_event(8, DriverEventKind::HostActionCompleted, "rename_module"),
        event(9, DriverEventKind::EditApplied),
        event(10, DriverEventKind::ShutdownStarted),
        event(11, DriverEventKind::ShutdownCompleted),
    ]
}

fn events_jsonl(events: &[DriverEvent]) -> Result<String> {
    let mut lines = Vec::new();
    for event in events {
        lines.push(
            serde_json::to_string(event).context("serializing driver event for prefix fixture")?,
        );
    }
    Ok(lines.join("\n"))
}

#[test]
fn runner_contract_uses_versioned_run_and_driver_schemas() {
    assert_eq!(RUN_PLAN_SCHEMA_VERSION, "emacs_host_run_plan.v1");
    assert_eq!(DRIVER_SCHEMA_VERSION, "emacs_host_driver.v1");
}

#[test]
fn diagnostics_contract_uses_the_canonical_type() -> Result<()> {
    let diagnostics: DiagnosticsIdentity = default_not_proven_diagnostics();
    ensure!(
        diagnostics.advertised_mode == DiagnosticMode::NotProven,
        "default diagnostics must fail closed"
    );
    ensure!(
        diagnostics.observed_messages.is_empty(),
        "not-proven diagnostics cannot manufacture observations"
    );
    Ok(())
}

#[test]
fn ordered_complete_driver_trace_is_accepted() -> Result<()> {
    validate_driver_events(&complete_events(), true)
}

#[test]
fn unidentified_and_mismatched_host_actions_are_rejected() {
    let mut missing_action_id = complete_events();
    missing_action_id[6].details.clear();
    assert!(validate_driver_events(&missing_action_id, true).is_err());

    let mut mismatched_action_id = complete_events();
    mismatched_action_id[7].details.insert("action_id".to_string(), "other_action".to_string());
    assert!(validate_driver_events(&mismatched_action_id, true).is_err());
}

#[test]
fn sequence_gap_and_missing_shutdown_are_rejected() {
    let mut sequence_gap = complete_events();
    sequence_gap[3].sequence = 99;
    assert!(validate_driver_events(&sequence_gap, true).is_err());

    let mut missing_shutdown = complete_events();
    missing_shutdown.pop();
    assert!(validate_driver_events(&missing_shutdown, true).is_err());
}

#[test]
fn lifecycle_reordering_and_unclosed_action_are_rejected() {
    let mut reordered = complete_events();
    reordered.swap(1, 2);
    for (index, observation) in reordered.iter_mut().enumerate() {
        observation.sequence = (index + 1) as u64;
    }
    assert!(validate_driver_events(&reordered, true).is_err());

    let mut unclosed_action = complete_events();
    unclosed_action.remove(7);
    for (index, observation) in unclosed_action.iter_mut().enumerate() {
        observation.sequence = (index + 1) as u64;
    }
    assert!(validate_driver_events(&unclosed_action, true).is_err());
}

#[test]
fn schema_drift_is_rejected() {
    let mut drifted = complete_events();
    drifted[0].schema_version = "emacs_host_driver.v2".to_string();
    assert!(validate_driver_events(&drifted, true).is_err());
}

#[test]
fn incomplete_prefix_may_leave_a_host_action_open() -> Result<()> {
    let prefix = complete_events();
    let open = &prefix[..7];
    validate_driver_events(open, false)?;
    assert!(validate_driver_events(open, true).is_err());
    Ok(())
}

/// JSON-decodable is not lifecycle evidence. The prefix parser must stop at
/// schema drift, a sequence gap, or a reordered lifecycle event so a later
/// `shutdown_completed` cannot become `last_completed_barrier`.
#[test]
fn event_prefix_stops_at_semantic_invalidity() -> Result<()> {
    let valid = &complete_events()[..5];
    let valid_jsonl = events_jsonl(valid)?;

    let mut wrong_schema = event(6, DriverEventKind::ShutdownCompleted);
    wrong_schema.schema_version = "emacs_host_driver.v2".to_string();
    let schema_stream = format!("{valid_jsonl}\n{}", serde_json::to_string(&wrong_schema)?);
    let schema_prefix = parse_driver_event_prefix(schema_stream.as_bytes());
    ensure!(
        schema_prefix.len() == 5
            && schema_prefix.last().map(|e| e.kind) == Some(DriverEventKind::WorkspaceReady),
        "wrong schema after a valid prefix must not mint shutdown_completed, got {:?}",
        schema_prefix.iter().map(|e| e.kind).collect::<Vec<_>>()
    );

    let mut gapped = event(7, DriverEventKind::ShutdownCompleted);
    gapped.sequence = 7;
    let gap_stream = format!("{valid_jsonl}\n{}", serde_json::to_string(&gapped)?);
    let gap_prefix = parse_driver_event_prefix(gap_stream.as_bytes());
    ensure!(
        gap_prefix.len() == 5,
        "a sequence gap must drop the gapped shutdown event, got {} events",
        gap_prefix.len()
    );

    let mut reordered = complete_events();
    reordered.swap(1, 2);
    for (index, observation) in reordered.iter_mut().enumerate() {
        observation.sequence = (index + 1) as u64;
    }
    let reordered_prefix = parse_driver_event_prefix(events_jsonl(&reordered)?.as_bytes());
    ensure!(
        reordered_prefix.len() == 2
            && reordered_prefix[0].kind == DriverEventKind::HostStarted
            && reordered_prefix[1].kind == DriverEventKind::RegistrationSelected,
        "reordered lifecycle events must keep only the ordered prefix, got {:?}",
        reordered_prefix.iter().map(|e| e.kind).collect::<Vec<_>>()
    );

    let open = parse_driver_event_prefix(events_jsonl(&complete_events()[..7])?.as_bytes());
    ensure!(
        open.len() == 7 && open.last().map(|e| e.kind) == Some(DriverEventKind::HostActionStarted),
        "an in-progress host action must stay in the prefix, got {} events",
        open.len()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Bundled-Eglot client subject (#7778 slice 1): the adapter, the subject
// registry, and the run-plan builder are checked-in surfaces, so CI can
// discriminate their structure without an Emacs host. Real-host execution
// runs through `cargo xtask integration emacs host-run` on provisioned
// hosts only; a host that is not provided is never reported green.
// ---------------------------------------------------------------------------

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use xtask::editor_client_compat::fixture_digest;
use xtask::emacs_host_run as host_run_task;

fn workspace_root() -> Result<PathBuf> {
    Ok(Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("xtask must live directly under the workspace root")?
        .to_path_buf())
}

fn read_checked(relative: &str) -> Result<String> {
    let path = workspace_root()?.join(relative);
    fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))
}

/// A minimal one-row subject manifest whose declared digest matches the
/// fake bundled eglot bytes, so plan-builder mechanics stay hermetic while
/// the bundled path is digest-validated through the subject resolver
/// (#11744). The checked manifest's real rows stay pinned by the subject
/// manifest contract tests.
fn fixture_subject_manifest() -> Result<xtask::emacs_subject_manifest::SubjectManifest> {
    use sha2::{Digest as ShaDigest, Sha256};
    use xtask::editor_client_compat::ClientSourceState;
    use xtask::emacs_subject_manifest::{
        DigestAudit, MANIFEST_SCHEMA_VERSION, MaterializationMethod, SubjectClientKind,
        SubjectManifest, SubjectRow,
    };
    let mut hasher = Sha256::new();
    hasher.update(b";; fake bundled eglot.el\n");
    let digest = format!(
        "sha256:{}",
        hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>()
    );
    Ok(SubjectManifest {
        schema_version: MANIFEST_SCHEMA_VERSION.to_string(),
        subjects: vec![SubjectRow {
            subject_id: "bundled_eglot_emacs_30_1".to_string(),
            client_kind: SubjectClientKind::BundledEglot,
            source_state: ClientSourceState::Bundled,
            emacs_release_tag: "emacs-30.1".to_string(),
            emacs_version_token: "30.1".to_string(),
            client_version_hint: "1.17.30".to_string(),
            client_source_relative_path: "lisp/progmodes/eglot.el".to_string(),
            client_source_sha256: digest,
            materialization: MaterializationMethod::InstallationRootResolution,
            client_library_forms: vec!["eglot.el".to_string()],
            external_package: None,
            source_tree: None,
            digest_audit: DigestAudit {
                gnu_tarball_url: "https://ftp.gnu.org/gnu/emacs/fixture.tar.xz".to_string(),
                gnu_tarball_sha256: format!("sha256:{}", "0".repeat(64)),
                observed_client_version_header: "1.17.30".to_string(),
            },
        }],
    })
}

const ADAPTER: &str = "scripts/test/emacs-clients/eglot-bundled.el";
const CONFIGURATION: &str = "scripts/test/emacs-clients/eglot-bundled-config.el";

#[test]
fn bundled_adapter_defines_the_driver_entrypoint_and_bundled_resolution() -> Result<()> {
    let adapter = read_checked(ADAPTER)?;
    assert!(
        adapter.contains("(defun perl-lsp-test-client-run"),
        "the adapter must define the entrypoint the common driver calls"
    );
    assert!(adapter.contains("(require 'eglot)"), "the adapter must load Eglot itself");
    // Bundled proof: resolution inside the running build, not an ambient
    // archive or cache that merely carries a matching version header.
    assert!(adapter.contains("(locate-library \"eglot\")"));
    assert!(adapter.contains("invocation-directory"));
    assert!(
        adapter.contains("(string-prefix-p emacs-root library)"),
        "the resolved library must be proven to live inside the running Emacs build"
    );
    assert!(
        adapter.contains("(secure-hash 'sha256"),
        "the loaded file digest must be emitted as runtime identity evidence"
    );
    assert!(
        adapter.contains("(insert-file-contents-literally"),
        "digests must be computed over raw bytes: the decoded insert-file-contents performs \
         coding-system and line-ending translation that silently changes the hash"
    );
    assert!(
        adapter.contains("(lm-version"),
        "the loaded file's own version header must be observed"
    );
    Ok(())
}

#[test]
fn bundled_adapter_registers_exactly_one_manual_candidate_row() -> Result<()> {
    let adapter = read_checked(ADAPTER)?;
    assert!(
        adapter.contains("(setq eglot-server-programs"),
        "the adapter must own the registration table"
    );
    assert!(
        adapter.contains("(perl-mode . ,contact)") && adapter.contains("(cperl-mode . ,contact)"),
        "the manual candidate contact must be the whole table for both Perl modes"
    );
    assert!(
        adapter.contains("(list candidate \"--stdio\")"),
        "the single manual contact must launch the exact candidate over stdio"
    );
    for forbidden in [
        "package-initialize",
        "package-archives",
        "package-install",
        "package-refresh-contents",
        "use-package",
        "add-to-list 'eglot-server-programs",
        "add-to-list #'eglot-server-programs",
    ] {
        assert!(
            !adapter.contains(forbidden),
            "the hermetic adapter must never touch ambient package state: {forbidden}"
        );
    }
    Ok(())
}

#[test]
fn bundled_adapter_binds_the_observed_server_process_to_the_candidate() -> Result<()> {
    let adapter = read_checked(ADAPTER)?;
    assert!(
        adapter.contains("(process-command"),
        "the adapter must observe the program the live server process was started as"
    );
    assert!(
        adapter.contains("PERL_LSP_EMACS_CANDIDATE"),
        "the candidate identity comes from the run plan environment"
    );
    assert!(
        adapter.contains("non-candidate server program"),
        "an observed program that differs from the candidate must fail the run"
    );
    Ok(())
}

#[test]
fn bundled_adapter_keeps_client_log_and_server_stderr_separate() -> Result<()> {
    let adapter = read_checked(ADAPTER)?;
    assert!(adapter.contains("jsonrpc-events-buffer"));
    assert!(adapter.contains("jsonrpc-stderr-buffer"));
    assert!(adapter.contains("PERL_LSP_EMACS_CLIENT_LOG"));
    assert!(adapter.contains("PERL_LSP_EMACS_SERVER_STDERR"));
    // The two exports must be distinct writes: a single combined sink would
    // conflate client events with server output, which the runner's negative
    // controls forbid.
    let client_index = adapter.find("PERL_LSP_EMACS_CLIENT_LOG");
    let stderr_index = adapter.find("PERL_LSP_EMACS_SERVER_STDERR");
    assert!(client_index.is_some() && stderr_index.is_some());
    assert_ne!(client_index, stderr_index);
    Ok(())
}

#[test]
fn bundled_adapter_emits_the_full_lifecycle_barrier_ladder() -> Result<()> {
    let adapter = read_checked(ADAPTER)?;
    for barrier in [
        "client_loaded",
        "registration_selected",
        "initialize_observed",
        "workspace_ready",
        "buffer_opened",
        "shutdown_started",
        "shutdown_completed",
    ] {
        assert!(
            adapter.contains(&format!("\"{barrier}\"")),
            "the adapter must emit the {barrier} driver barrier"
        );
    }
    assert!(
        adapter.contains("PERL_LSP_EMACS_CAPABILITY_SNAPSHOT"),
        "the initialize capability snapshot must be written through the run plan path"
    );
    Ok(())
}

/// `eglot--connect` performs no class defaulting of its own: a nil class
/// reaches `make-instance` and breaks the run. The bundled adapter must pin
/// the stock class explicitly.
#[test]
fn bundled_adapter_pins_the_connect_class_explicitly() -> Result<()> {
    let adapter = read_checked(ADAPTER)?;
    assert!(
        adapter.contains("'eglot-lsp-server contact"),
        "the adapter must pass the stock eglot-lsp-server class to eglot--connect"
    );
    assert!(
        !adapter.contains("nil contact"),
        "a nil class argument breaks make-instance in eglot--connect"
    );
    Ok(())
}

/// `eglot-shutdown`'s optionals are (SERVER _INTERACTIVE TIMEOUT
/// PRESERVE-BUFFERS): passing the timeout first would silently leave the
/// buffers to be killed before the exports run. The adapter must pass the
/// ignored interactive slot explicitly and preserve the evidence buffers.
#[test]
fn bundled_adapter_shuts_down_with_preserved_evidence_buffers() -> Result<()> {
    let adapter = read_checked(ADAPTER)?;
    assert!(
        adapter.contains("(eglot-shutdown server nil"),
        "the adapter must skip the ignored interactive slot of eglot-shutdown"
    );
    assert!(
        !adapter.contains("(eglot-shutdown server perl-lsp-test-bundled-shutdown-deadline t)"),
        "the timeout must not land in the ignored interactive slot"
    );
    Ok(())
}

#[test]
fn bundled_configuration_carries_only_client_behavior_settings() -> Result<()> {
    let configuration = read_checked(CONFIGURATION)?;
    for setting in ["eglot-sync-connect", "eglot-autoreconnect", "eglot-autoshutdown"] {
        assert!(configuration.contains(setting), "the checked configuration must pin {setting}");
    }
    for forbidden in ["package-", "eglot-server-programs", "load-file"] {
        assert!(
            !configuration.contains(forbidden),
            "the checked configuration must not touch {forbidden} state"
        );
    }
    Ok(())
}

#[test]
fn subject_registry_pins_each_exact_client_subject_immutable() -> Result<()> {
    assert_eq!(
        host_run_task::EmacsClientSubject::known_ids(),
        &[
            "bundled_eglot_emacs_29_4",
            "bundled_eglot_emacs_30_1",
            "released_eglot_gnu_elpa_1_23",
            "released_eglot_gnu_elpa_1_24",
            "source_eglot_emacs_c1ad9d27",
            "released_lsp_mode_melpa_stable_10_0_0",
            "source_lsp_mode_github_6bfc593",
        ],
        "each subject is an immutable registry row; new releases are new rows, never silent \
         replacements"
    );
    let manifest = xtask::emacs_subject_manifest::SubjectManifest::load(&workspace_root()?)?;
    let subject = host_run_task::EmacsClientSubject::BundledEglotEmacs301.client_identity(
        &manifest,
        format!("sha256:{}", "0".repeat(64)),
        None,
    )?;
    assert_eq!(subject.client_id, "bundled_eglot_emacs_30_1");
    assert_eq!(subject.kind, host_run_task::emacs_host_runner::EmacsClientKind::BundledEglot);
    assert_eq!(subject.version, "1.17.30");
    assert_eq!(subject.source_ref, "emacs-30.1");
    assert_eq!(subject.source_state, xtask::editor_client_compat::ClientSourceState::Bundled);
    assert!(
        subject.package_sha256.is_none(),
        "a bundled subject cannot carry a separate package identity"
    );
    let emacs_294 = host_run_task::EmacsClientSubject::BundledEglotEmacs294.client_identity(
        &manifest,
        format!("sha256:{}", "9".repeat(64)),
        None,
    )?;
    assert_eq!(emacs_294.client_id, "bundled_eglot_emacs_29_4");
    assert_eq!(emacs_294.version, "1.12.29");
    assert_eq!(emacs_294.source_ref, "emacs-29.4");
    assert_eq!(
        host_run_task::EmacsClientSubject::BundledEglotEmacs294.pinned_emacs_version_token(),
        "29.4"
    );

    let released = host_run_task::EmacsClientSubject::ReleasedEglotGnuElpa123.client_identity(
        &manifest,
        format!("sha256:{}", "1".repeat(64)),
        Some(format!("sha256:{}", "2".repeat(64))),
    )?;
    assert_eq!(released.client_id, "released_eglot_gnu_elpa_1_23");
    assert_eq!(released.kind, host_run_task::emacs_host_runner::EmacsClientKind::ExternalEglot);
    assert_eq!(released.version, "1.23");
    assert_eq!(released.source_ref, "gnu-elpa-eglot-1.23");
    assert_eq!(released.source_state, xtask::editor_client_compat::ClientSourceState::Released);
    assert!(
        released.package_sha256.is_some(),
        "a released subject must carry an exact package identity"
    );
    // Subject dispatch surfaces: the released row points at its own adapter
    // and configuration, never the bundled ones.
    assert_eq!(
        host_run_task::EmacsClientSubject::ReleasedEglotGnuElpa123.adapter_relative_path(),
        "scripts/test/emacs-clients/eglot-released.el"
    );
    assert_eq!(
        host_run_task::EmacsClientSubject::ReleasedEglotGnuElpa123.configuration_relative_path(),
        "scripts/test/emacs-clients/eglot-released-config.el"
    );
    assert_eq!(
        host_run_task::EmacsClientSubject::ReleasedEglotGnuElpa123.journey_selector(),
        "released_eglot_lifecycle.v1"
    );
    assert!(host_run_task::EmacsClientSubject::ReleasedEglotGnuElpa123.requires_client_package());
    assert!(!host_run_task::EmacsClientSubject::BundledEglotEmacs301.requires_client_package());
    Ok(())
}

#[test]
fn fixture_materialization_is_deterministic_and_bounded() -> Result<()> {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let first_root = host_run_task::materialize_client_subject_fixture(&first.path().join("f"))?;
    let second_root = host_run_task::materialize_client_subject_fixture(&second.path().join("f"))?;
    let first_digest = fixture_digest(&first_root)?;
    let second_digest = fixture_digest(&second_root)?;
    ensure!(first_digest == second_digest, "fixture materialization must be deterministic");
    ensure!(first_root.join("script/probe.pl").is_file());
    ensure!(first_root.join("lib/My/Thing.pm").is_file());
    Ok(())
}

fn fake_exact_inputs(root: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let candidate_name = if cfg!(windows) { "perllsp.exe" } else { "perllsp" };
    let emacs = root.join("emacs-exe");
    let candidate = root.join(candidate_name);
    let client_source = root.join("eglot.el");
    fs::write(&emacs, b"fake exact emacs executable bytes")?;
    fs::write(&candidate, b"fake exact perllsp candidate bytes")?;
    fs::write(&client_source, b";; fake bundled eglot.el\n")?;
    Ok((emacs, candidate, client_source))
}

#[test]
fn run_plan_builder_fails_closed_when_the_exact_host_is_absent() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_emacs, candidate, client_source) = fake_exact_inputs(root.path())?;
    let missing_emacs = root.path().join("absent-emacs");
    let run = host_run_task::EmacsHostRunInputs {
        emacs_executable: missing_emacs.clone(),
        candidate_executable: candidate,
        client_source,
        client_package: None,
        out_root: root.path().join("out-missing"),
        timeout_ms: 0,
    };
    let error = host_run_task::build_client_subject_run_plan(
        &workspace_root()?,
        host_run_task::EmacsClientSubject::BundledEglotEmacs301,
        &run,
        &"0".repeat(40),
        "perllsp fake",
        "GNU Emacs 30.1 (fake)",
        &fixture_subject_manifest()?,
    )
    .err()
    .context("a missing exact host must not produce a runnable plan")?;
    assert!(
        error.to_string().contains("absent-emacs"),
        "the failure must name the missing exact input: {error}"
    );
    assert!(!missing_emacs.exists(), "the missing host must not have been created");
    Ok(())
}

#[test]
fn run_plan_builder_validates_over_the_checked_tree_with_exact_fake_inputs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (emacs, candidate, client_source) = fake_exact_inputs(root.path())?;
    let run = host_run_task::EmacsHostRunInputs {
        emacs_executable: emacs,
        candidate_executable: candidate.clone(),
        client_source,
        client_package: None,
        out_root: root.path().join("out"),
        timeout_ms: 0,
    };
    let (plan, layout) = host_run_task::build_client_subject_run_plan(
        &workspace_root()?,
        host_run_task::EmacsClientSubject::BundledEglotEmacs301,
        &run,
        "0123456789abcdef0123456789abcdef01234567",
        "perllsp fake",
        "GNU Emacs 30.1 (fake)",
        &fixture_subject_manifest()?,
    )?;
    ensure!(
        plan.identity.timeout_ms == 180_000,
        "timeout_ms=0 must fall back to the bounded default"
    );
    ensure!(plan.identity.journey_selector == "bundled_eglot_lifecycle.v1");

    let command = host_run_task::emacs_host_runner::build_emacs_command(&plan, &layout)?;
    let argv: Vec<String> =
        command.get_args().map(|argument| argument.to_string_lossy().into_owned()).collect();
    let driver_index = argv
        .iter()
        .position(|argument| argument.ends_with("emacs-host-driver.el"))
        .context("driver must be on the command line")?;
    let adapter_index = argv
        .iter()
        .position(|argument| argument.ends_with("eglot-bundled.el"))
        .context("adapter must be on the command line")?;
    let funcall_index = argv
        .iter()
        .position(|argument| argument == "perl-lsp-test-run")
        .context("the driver entrypoint must be funcalled")?;
    ensure!(driver_index < adapter_index, "the driver must load before the adapter");
    ensure!(adapter_index < funcall_index, "the entrypoint runs after both loads");
    ensure!(argv.contains(&"-Q".to_string()));
    ensure!(argv.contains(&"--no-site-file".to_string()));
    ensure!(argv.contains(&"--batch".to_string()));

    let environment: std::collections::BTreeMap<&OsStr, &OsStr> =
        command.get_envs().filter_map(|(name, value)| value.map(|value| (name, value))).collect();
    let candidate_binding = environment
        .get(OsStr::new("PERL_LSP_EMACS_CANDIDATE"))
        .copied()
        .context("candidate binding must be present")?;
    ensure!(candidate_binding == candidate.as_os_str());
    let home = environment.get(OsStr::new("HOME")).copied().context("hermetic HOME must be set")?;
    ensure!(home == layout.home.as_os_str());
    Ok(())
}

#[test]
fn subject_helpers_are_exported_for_the_cli_surface() -> Result<()> {
    // The CLI resolves the bundled library inside the exact installation;
    // ambiguity and absence are typed errors, never silent choices.
    let root = tempfile::tempdir()?;
    let bin = root.path().join("bin");
    fs::create_dir_all(&bin)?;
    let emacs = bin.join("emacs");
    fs::write(&emacs, b"fake")?;
    let error = host_run_task::resolve_bundled_client_source(&emacs)
        .err()
        .context("an empty installation must not resolve a client source")?;
    assert!(
        error.to_string().contains("no bundled Eglot library"),
        "absence must be a typed identity error, got: {error}"
    );
    Ok(())
}

/// Installed Emacs builds commonly load `eglot.elc` while shipping the
/// source as `eglot.el` and/or `eglot.el.gz`. Resolution must accept the
/// compiled form when the source is absent, prefer the source when present,
/// and fail closed on a same-form identity ambiguity.
#[test]
fn bundled_library_resolution_handles_real_installation_forms() -> Result<()> {
    let root = tempfile::tempdir()?;
    let progmodes = root.path().join("lisp/progmodes");
    fs::create_dir_all(&progmodes)?;
    let emacs = root.path().join("bin/emacs");
    fs::create_dir_all(emacs.parent().context("emacs path must have a parent")?)?;
    fs::write(&emacs, b"fake")?;

    let compiled = progmodes.join("eglot.elc");
    fs::write(&compiled, b"bytecode")?;
    let resolved = host_run_task::resolve_bundled_client_source(&emacs)?;
    ensure!(
        fs::canonicalize(&resolved)? == fs::canonicalize(&compiled)?,
        "compiled-only installation must resolve the .elc"
    );

    let source = progmodes.join("eglot.el");
    fs::write(&source, b";; source")?;
    let resolved = host_run_task::resolve_bundled_client_source(&emacs)?;
    ensure!(
        fs::canonicalize(&resolved)? == fs::canonicalize(&source)?,
        "source form must win over the compiled form"
    );

    let second_tree = root.path().join("share/emacs/30.1/lisp/progmodes");
    fs::create_dir_all(&second_tree)?;
    fs::write(second_tree.join("eglot.el"), b";; duplicate")?;
    let error = host_run_task::resolve_bundled_client_source(&emacs)
        .err()
        .context("two same-form libraries must be an identity defect")?;
    assert!(
        error.to_string().contains("ambiguous bundled eglot.el identity"),
        "same-form duplication must fail closed: {error}"
    );
    Ok(())
}

/// The subject pins the exact host build; a different Emacs is a different
/// subject and must be refused before anything is launched.
#[test]
fn pinned_host_version_is_enforced_before_launch() -> Result<()> {
    host_run_task::EmacsClientSubject::BundledEglotEmacs301
        .ensure_pinned_host_version("GNU Emacs 30.1 (build 1, x86_64)")?;
    let wrong = host_run_task::EmacsClientSubject::BundledEglotEmacs301
        .ensure_pinned_host_version("GNU Emacs 29.4")
        .err()
        .context("an unpinned host must be refused")?;
    assert!(
        wrong.to_string().contains("does not match the pinned subject"),
        "the refusal must name the subject pin: {wrong}"
    );
    Ok(())
}

/// A reused output directory concatenates driver event streams and
/// misattributes stale artifacts; the run must refuse it.
#[test]
fn host_run_refuses_a_reused_output_directory() -> Result<()> {
    let root = tempfile::tempdir()?;
    let out = root.path().join("out");
    fs::create_dir_all(&out)?;
    let error = host_run_task::ensure_fresh_output_root(&out)
        .err()
        .context("a reused output root must be refused")?;
    assert!(
        error.to_string().contains("use a fresh directory"),
        "the refusal must demand a fresh directory: {error}"
    );
    host_run_task::ensure_fresh_output_root(&root.path().join("fresh-out"))?;
    Ok(())
}

/// A build revision is a standalone 40-hex run only; longer or shorter hex
/// runs are not commit identities.
#[test]
fn commit_like_tokens_are_standalone_forty_hex_runs() {
    let token = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(
        host_run_task::extract_commit_like_token(&format!("perllsp 1.2.3 ({token})")),
        Some(token.to_string())
    );
    assert_eq!(host_run_task::extract_commit_like_token("perllsp 1.2.3"), None);
    let forty_one = format!("{:0>41}", "0123456789abcdef0123456789abcdef012345678");
    assert_eq!(
        host_run_task::extract_commit_like_token(&format!("hash {forty_one}")),
        None,
        "a 41-hex run is not a commit identity"
    );
}

// ---------------------------------------------------------------------------
// Released-Eglot client subject (#7778 slice 2): the GNU ELPA 1.23 adapter,
// its package-identity binding, and the released-subject fail-closed laws.
// ---------------------------------------------------------------------------

const RELEASED_ADAPTER: &str = "scripts/test/emacs-clients/eglot-released.el";
const RELEASED_CONFIGURATION: &str = "scripts/test/emacs-clients/eglot-released-config.el";

#[test]
fn released_adapter_defines_entrypoint_and_declared_package_resolution() -> Result<()> {
    let adapter = read_checked(RELEASED_ADAPTER)?;
    assert!(
        adapter.contains("(defun perl-lsp-test-client-run"),
        "the released adapter must define the entrypoint the common driver calls"
    );
    // The declared package file is the only resolution source: its directory
    // is pushed onto load-path and the resolution is then proven equal to
    // the declared file, so the bundled copy or an ambient cache entry that
    // answered instead fails the run.
    assert!(adapter.contains("PERL_LSP_EMACS_CLIENT_SOURCE"));
    assert!(adapter.contains("PERL_LSP_EMACS_CLIENT_PACKAGE"));
    assert!(adapter.contains("(add-to-list 'load-path (file-name-directory library))"));
    assert!(
        adapter.contains("(string-equal (file-truename resolved)\n                            (file-truename library))"),
        "the resolved library must be proven to be the declared package file"
    );
    assert!(
        adapter.contains("did not resolve to the declared client file"),
        "a foreign resolution must fail the run with a typed reason"
    );
    // Released identity requires the version header, not just the digest.
    assert!(adapter.contains("(lm-version"));
    assert!(
        adapter.contains("carries no version header"),
        "an unreadable version header must fail a released run"
    );
    assert!(
        adapter.contains("(secure-hash 'sha256"),
        "the loaded file digest must be emitted as runtime identity evidence"
    );
    // A top-level `(require 'eglot)' would load the Emacs build's bundled
    // copy before the declared package directory owns `load-path'; the only
    // require must come after the load-path manipulation.
    let require_index = adapter
        .find("(require 'eglot)")
        .context("the adapter must require eglot exactly once, after owning load-path")?;
    let load_path_index = adapter
        .find("(add-to-list 'load-path (file-name-directory library))")
        .context("the adapter must push the declared package directory onto load-path")?;
    ensure!(
        load_path_index < require_index,
        "the eglot require must come after the declared package directory is on load-path"
    );
    ensure!(
        adapter.matches("(require 'eglot)").count() == 1,
        "eglot must be required exactly once so no earlier load can satisfy it"
    );
    assert!(
        adapter.contains("(insert-file-contents-literally"),
        "digests must be computed over raw bytes, including the binary package archive"
    );
    assert!(
        adapter.contains("external Eglot library did not resolve after require"),
        "an unresolvable library must fail with a typed reason, not a nil file-truename error"
    );
    Ok(())
}

#[test]
fn released_adapter_registers_exactly_one_manual_candidate_row() -> Result<()> {
    let adapter = read_checked(RELEASED_ADAPTER)?;
    assert!(
        adapter.contains("(setq eglot-server-programs"),
        "the adapter must own the registration table"
    );
    assert!(
        adapter.contains("(perl-mode . ,contact)") && adapter.contains("(cperl-mode . ,contact)"),
        "the manual candidate contact must be the whole table for both Perl modes"
    );
    assert!(
        adapter.contains("(list candidate \"--stdio\")"),
        "the single manual contact must launch the exact candidate over stdio"
    );
    for forbidden in [
        "package-initialize",
        "package-archives",
        "package-install",
        "package-refresh-contents",
        "use-package",
        "add-to-list 'eglot-server-programs",
        "add-to-list #'eglot-server-programs",
    ] {
        assert!(
            !adapter.contains(forbidden),
            "the hermetic released adapter must never touch ambient package state: {forbidden}"
        );
    }
    Ok(())
}

#[test]
fn released_adapter_binds_process_log_and_lifecycle_like_the_bundled_one() -> Result<()> {
    let adapter = read_checked(RELEASED_ADAPTER)?;
    assert!(adapter.contains("(process-command"));
    assert!(adapter.contains("non-candidate server program"));
    assert!(adapter.contains("jsonrpc-events-buffer"));
    assert!(adapter.contains("jsonrpc-stderr-buffer"));
    assert!(adapter.contains("PERL_LSP_EMACS_CLIENT_LOG"));
    assert!(adapter.contains("PERL_LSP_EMACS_SERVER_STDERR"));
    for barrier in [
        "client_loaded",
        "registration_selected",
        "initialize_observed",
        "workspace_ready",
        "buffer_opened",
        "shutdown_started",
        "shutdown_completed",
    ] {
        assert!(
            adapter.contains(&format!("\"{barrier}\"")),
            "the released adapter must emit the {barrier} driver barrier"
        );
    }
    // The slice-1 review repairs are pinned here too: explicit connect
    // class and shutdown optional order.
    assert!(adapter.contains("'eglot-lsp-server contact"));
    assert!(adapter.contains("(eglot-shutdown server nil"));
    Ok(())
}

#[test]
fn released_configuration_carries_only_client_behavior_settings() -> Result<()> {
    let configuration = read_checked(RELEASED_CONFIGURATION)?;
    for setting in ["eglot-sync-connect", "eglot-autoreconnect", "eglot-autoshutdown"] {
        assert!(configuration.contains(setting), "the checked configuration must pin {setting}");
    }
    for forbidden in ["package-", "eglot-server-programs", "load-file"] {
        assert!(
            !configuration.contains(forbidden),
            "the checked configuration must not touch {forbidden} state"
        );
    }
    Ok(())
}

#[test]
fn released_run_plan_requires_and_binds_package_identity() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_emacs, candidate, client_source) = fake_exact_inputs(root.path())?;
    let package = root.path().join("eglot-1.23.tar");
    fs::write(&package, b"fake released package bytes")?;
    let run = host_run_task::EmacsHostRunInputs {
        emacs_executable: root.path().join("emacs-exe"),
        candidate_executable: candidate,
        client_source,
        client_package: None,
        out_root: root.path().join("out-no-package"),
        timeout_ms: 0,
    };
    let missing = host_run_task::build_client_subject_run_plan(
        &workspace_root()?,
        host_run_task::EmacsClientSubject::ReleasedEglotGnuElpa123,
        &run,
        "0123456789abcdef0123456789abcdef01234567",
        "perllsp fake",
        "GNU Emacs 30.1 (fake)",
        // The released row predates the subject manifest and does not
        // consult its rows; the checked manifest is the honest authority.
        &xtask::emacs_subject_manifest::SubjectManifest::load(&workspace_root()?)?,
    )
    .err()
    .context("a released subject without its package file must not produce a plan")?;
    assert!(
        missing.to_string().contains("requires an exact client package file"),
        "the failure must name the missing package identity: {missing}"
    );

    let run = host_run_task::EmacsHostRunInputs {
        emacs_executable: root.path().join("emacs-exe"),
        candidate_executable: root.path().join(if cfg!(windows) {
            "perllsp.exe"
        } else {
            "perllsp"
        }),
        client_source: root.path().join("eglot.el"),
        client_package: Some(package.clone()),
        out_root: root.path().join("out"),
        timeout_ms: 0,
    };
    let (plan, layout) = host_run_task::build_client_subject_run_plan(
        &workspace_root()?,
        host_run_task::EmacsClientSubject::ReleasedEglotGnuElpa123,
        &run,
        "0123456789abcdef0123456789abcdef01234567",
        "perllsp fake",
        "GNU Emacs 30.1 (fake)",
        &xtask::emacs_subject_manifest::SubjectManifest::load(&workspace_root()?)?,
    )?;
    ensure!(
        plan.identity.client.package_sha256.is_some(),
        "the released plan must carry the package digest"
    );
    ensure!(plan.paths.client_package.as_deref() == Some(package.as_path()));
    ensure!(plan.identity.journey_selector == "released_eglot_lifecycle.v1");
    let command = host_run_task::emacs_host_runner::build_emacs_command(&plan, &layout)?;
    let argv: Vec<String> =
        command.get_args().map(|argument| argument.to_string_lossy().into_owned()).collect();
    ensure!(
        argv.iter().any(|argument| argument.ends_with("eglot-released.el")),
        "the released adapter must be the one loaded"
    );
    let environment: std::collections::BTreeMap<&OsStr, &OsStr> =
        command.get_envs().filter_map(|(name, value)| value.map(|value| (name, value))).collect();
    ensure!(
        environment
            .get(OsStr::new("PERL_LSP_EMACS_CLIENT_SOURCE"))
            .copied()
            .is_some_and(|value| value == root.path().join("eglot.el").as_os_str()),
        "the declared client source must reach the adapter environment"
    );
    ensure!(
        environment
            .get(OsStr::new("PERL_LSP_EMACS_CLIENT_PACKAGE"))
            .copied()
            .is_some_and(|value| value == package.as_os_str()),
        "the declared package file must reach the adapter environment"
    );
    Ok(())
}

#[test]
fn bundled_subject_rejects_a_package_identity() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_emacs, candidate, client_source) = fake_exact_inputs(root.path())?;
    let package = root.path().join("eglot-1.23.tar");
    fs::write(&package, b"fake released package bytes")?;
    let run = host_run_task::EmacsHostRunInputs {
        emacs_executable: root.path().join("emacs-exe"),
        candidate_executable: candidate,
        client_source,
        client_package: Some(package),
        out_root: root.path().join("out"),
        timeout_ms: 0,
    };
    let error = host_run_task::build_client_subject_run_plan(
        &workspace_root()?,
        host_run_task::EmacsClientSubject::BundledEglotEmacs301,
        &run,
        "0123456789abcdef0123456789abcdef01234567",
        "perllsp fake",
        "GNU Emacs 30.1 (fake)",
        &fixture_subject_manifest()?,
    )
    .err()
    .context("a bundled subject must not accept a package identity")?;
    assert!(
        error.to_string().contains("cannot carry a separate package identity"),
        "the failure must name the identity conflict: {error}"
    );
    Ok(())
}

#[test]
fn released_subject_never_searches_the_host_installation() -> Result<()> {
    let unknown = host_run_task::EmacsClientSubject::from_id("made_up_subject")
        .err()
        .context("an unknown subject must be a typed error")?;
    assert!(
        unknown.to_string().contains("unknown client subject"),
        "unknown ids must fail closed: {unknown}"
    );
    ensure!(
        !host_run_task::EmacsClientSubject::ReleasedEglotGnuElpa123
            .resolves_client_source_from_installation(),
        "a released subject resolves its source only through declared package inputs"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared-runner supervision (#8734): timeout, process-tree cleanup, capture
// bounds, redaction, and fail-closed receipt construction. Every scenario
// drives `run_owned_process` over the same hermetic layout later Emacs
// consumers use. There is no second test-only supervisor.
// ---------------------------------------------------------------------------

use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use xtask::editor_client_compat::{
    CapabilityBasis, CapabilityIdentity, CleanupResult, FailureClass, JourneyCell,
    ObservationResult, PositionEncodingBasis,
};

const FAKE_HOST_ENTRY_TEST: &str = "runner_support_fake_host_child_entry";

fn descendant_still_running(pid: u32) -> bool {
    if cfg!(windows) {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .stdin(Stdio::null())
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()))
            .unwrap_or(true)
    } else {
        let signalable = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(true);
        // `kill -0` also succeeds for a killed process that init has not
        // reaped yet. Only a positive zombie state clears it; anything `ps`
        // cannot answer still counts as a leak.
        signalable
            && Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .stdin(Stdio::null())
                .output()
                .map(|output| {
                    !String::from_utf8_lossy(&output.stdout).trim_start().starts_with('Z')
                })
                .unwrap_or(true)
    }
}

fn snapshot_uses_pid_args_lines(text: &str) -> bool {
    text.lines().filter(|line| !line.trim().is_empty()).all(|line| {
        let mut parts = line.splitn(2, ' ');
        parts.next().is_some_and(|pid| pid.chars().all(|ch| ch.is_ascii_digit()))
            && parts.next().is_some()
    })
}

#[test]
fn runner_support_fake_host_child_entry() {
    if let Ok(mode) = std::env::var(emacs_host_runner::FAKE_HOST_MODE_ENV) {
        emacs_host_runner::run_fake_host_entry(&mode);
    }
}

fn run_fake_scenario(
    root: &Path,
    mode: &str,
    tag: &str,
    timeout_ms: u64,
) -> Result<(emacs_host_runner::EmacsHostRunPlan, emacs_host_runner::ProcessObservation)> {
    let (plan, layout) = emacs_host_runner::supervision_plan(root, tag, timeout_ms)?;
    let host_executable =
        std::env::current_exe().context("locating this test binary for fake-host re-entry")?;
    let mut command = emacs_host_runner::supervision_command(
        &host_executable,
        FAKE_HOST_ENTRY_TEST,
        &plan,
        &layout,
        mode,
    )?;
    let observation = emacs_host_runner::run_owned_process(&mut command, &plan, &layout)?;
    Ok((plan, observation))
}

fn durable_artifact(root: &Path, id: &str) -> Result<Vec<u8>> {
    fs::read(root.join("artifacts").join(id))
        .with_context(|| format!("reading retained artifact {id}"))
}

fn not_proven_capabilities() -> CapabilityIdentity {
    CapabilityIdentity {
        initialize_snapshot_sha256: format!("sha256:{}", "0".repeat(64)),
        position_encodings_offered: Vec::new(),
        position_encoding_basis: PositionEncodingBasis::NotProven,
        position_encoding_selected: None,
    }
}

fn supervision_receipt(
    plan: &emacs_host_runner::EmacsHostRunPlan,
    observation: &emacs_host_runner::ProcessObservation,
    result: ObservationResult,
) -> xtask::editor_client_compat::EditorClientCompatReceipt {
    let (result, failure_class, limitations) = match result {
        ObservationResult::Pass => (ObservationResult::Pass, None, Vec::new()),
        other => {
            (other, Some(FailureClass::Cleanup), vec!["cleanup evidence incomplete".to_string()])
        }
    };
    emacs_host_runner::build_receipt(
        plan,
        observation,
        not_proven_capabilities(),
        default_not_proven_diagnostics(),
        vec![JourneyCell {
            id: plan.identity.journey_selector.clone(),
            capability_basis: CapabilityBasis::NotApplicable,
            observed: observation.passed_process_boundary(),
            result: ObservationResult::NotProven,
            evidence: Vec::new(),
            limitation: Some(
                "supervision fixture: process-boundary observation only; host lifecycle \
                 and client behavior stay unobserved"
                    .to_string(),
            ),
        }],
        result,
        failure_class,
        limitations,
        "supervision-only receipt: unobserved journey and diagnostic cells stay not_proven"
            .to_string(),
    )
}

struct LeakGuard {
    pids: Vec<u32>,
}

impl Drop for LeakGuard {
    fn drop(&mut self) {
        for pid in &self.pids {
            emacs_host_runner::stop_test_descendant(*pid);
        }
    }
}

/// Windows `tasklist` rows expose image name, not argv. The parser must keep
/// that identity so a unique `perllsp-{tag}.exe` leak can be attributed.
#[test]
fn windows_tasklist_snapshot_parses_image_and_pid() -> Result<()> {
    let lines = emacs_host_runner::parse_windows_process_snapshot(
        "\"perllsp-leakneg.exe\",\"4242\",\"Console\",\"1\",\"1,024 K\"\n",
    )?;
    ensure!(lines.len() == 1);
    ensure!(lines[0].pid == 4242);
    ensure!(lines[0].args == "perllsp-leakneg.exe");
    Ok(())
}

/// The comparison is scoped to the exact candidate identity: a decoy with the
/// same basename in another directory is not this run's leak.
#[test]
fn process_set_comparison_is_scoped_to_the_exact_candidate_needle() -> Result<()> {
    let before = emacs_host_runner::parse_process_snapshot("10 /usr/bin/ps\n")?;
    let after = emacs_host_runner::parse_process_snapshot(
        "10 /usr/bin/ps\n20 /tmp/run/perllsp --stdio\n30 /another/checkout/perllsp --stdio\n",
    )?;
    ensure!(
        emacs_host_runner::surviving_processes(&before, &after, "/tmp/run/perllsp").len() == 1,
        "the exact candidate path is this run's leak"
    );
    ensure!(
        emacs_host_runner::surviving_processes(&before, &after, "/missing/perllsp").is_empty(),
        "a needle that never appeared cannot be credited as a leak"
    );
    ensure!(
        emacs_host_runner::surviving_processes(&before, &after, "/another/checkout/perllsp").len()
            == 1,
        "a different runtime executable is a different identity"
    );
    let prefix_sharing = emacs_host_runner::parse_process_snapshot(
        "10 /usr/bin/ps\n40 /tmp/run/perllsp-helper --stdio\n",
    )?;
    ensure!(
        emacs_host_runner::surviving_processes(&before, &prefix_sharing, "/tmp/run/perllsp")
            .is_empty(),
        "a prefix-sharing executable must not be this run's leak or timeout-kill target"
    );
    Ok(())
}

#[test]
fn clean_status_zero_run_passes_only_with_observed_clean_process_set() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_plan, observation) = run_fake_scenario(root.path(), "clean", "cleanpos", 30_000)?;
    ensure!(observation.status_code == Some(0), "the clean scenario must exit zero");
    ensure!(!observation.timed_out && !observation.kill_requested);
    ensure!(
        observation.cleanup == CleanupResult::Pass,
        "a proven-clean process set with an orderly exit must pass cleanup, got {:?} ({})",
        observation.cleanup,
        observation.cleanup_detail
    );
    ensure!(observation.driver_complete);
    ensure!(
        observation.last_completed_barrier.as_deref() == Some("shutdown_completed"),
        "the last completed barrier must be observed, got {:?}",
        observation.last_completed_barrier
    );
    ensure!(observation.passed_process_boundary());
    Ok(())
}

/// Parsed before/after process snapshots use the same `pid args` lines. An
/// unparseable after-probe still keeps the raw forensic text.
#[test]
fn process_snapshots_use_pid_args_lines_when_parseable() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (plan, layout) = emacs_host_runner::supervision_plan(root.path(), "snapfmt", 30_000)?;
    let host_executable =
        std::env::current_exe().context("locating this test binary for fake-host re-entry")?;
    let mut command = emacs_host_runner::supervision_command(
        &host_executable,
        FAKE_HOST_ENTRY_TEST,
        &plan,
        &layout,
        "clean",
    )?;
    let observation = emacs_host_runner::run_owned_process(&mut command, &plan, &layout)?;
    ensure!(observation.status_code == Some(0));
    ensure!(observation.cleanup == CleanupResult::Pass);
    let before = fs::read_to_string(layout.process_snapshot_before())
        .context("reading before process snapshot")?;
    let after = fs::read_to_string(layout.process_snapshot_after())
        .context("reading after process snapshot")?;
    ensure!(
        snapshot_uses_pid_args_lines(&before) && snapshot_uses_pid_args_lines(&after),
        "durable snapshots must use pid-args lines when the probe parsed; before={before:?} after={after:?}"
    );
    Ok(())
}

/// A status-0 host that emits `shutdown_completed` while leaking its candidate
/// descendant must fail cleanup. `shutdown_completed` is not cleanup proof.
#[test]
fn clean_exit_with_leaked_candidate_descendant_fails_cleanup() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (plan, observation) =
        run_fake_scenario(root.path(), "leak_descendant_clean_exit", "leakneg", 60_000)?;
    let _guard =
        LeakGuard { pids: observation.surviving_processes.iter().map(|line| line.pid).collect() };
    if observation.status_code != Some(0) {
        let fixture_stderr = durable_artifact(root.path(), "emacs/driver-stderr.log")
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_else(|_| "<unreadable>".to_string());
        bail!(
            "the host itself must exit zero to discriminate the leak path, got {:?}; \
             host stderr head: {}",
            observation.status_code,
            fixture_stderr.chars().take(400).collect::<String>()
        );
    }
    ensure!(
        observation.cleanup == CleanupResult::Fail,
        "a leaked candidate descendant must fail cleanup even on clean exit, got {:?} ({})",
        observation.cleanup,
        observation.cleanup_detail
    );
    ensure!(
        !observation.surviving_processes.is_empty(),
        "the surviving descendant must be recorded in the ledger"
    );
    let leaked_pids: Vec<u32> =
        observation.surviving_processes.iter().map(|line| line.pid).collect();
    ensure!(
        leaked_pids.iter().all(|pid| !descendant_still_running(*pid)),
        "run_owned_process must reap the observed clean-exit leak before returning; still running {:?}",
        leaked_pids
            .iter()
            .copied()
            .filter(|pid| descendant_still_running(*pid))
            .collect::<Vec<_>>()
    );
    ensure!(
        !observation.passed_process_boundary(),
        "an orphaned descendant must never satisfy the passing boundary"
    );

    let fabrication = supervision_receipt(&plan, &observation, ObservationResult::Pass);
    let error = fabrication
        .validate()
        .err()
        .context("a leaked-descendant observation must not validate as a passing receipt")?;
    ensure!(
        error.to_string().contains("proven process cleanup"),
        "the refusal must name the cleanup proof gap: {error:#}"
    );
    supervision_receipt(&plan, &observation, ObservationResult::NotProven)
        .validate()
        .context("the honest fail-closed receipt must validate")?;
    Ok(())
}

/// A candidate process already alive before `run_owned_process` must fail
/// cleanup closed as `NotProven`. The survivor diff excludes baseline
/// matches, so only this pre-launch check prevents a leaked prior run from
/// looking clean.
#[test]
fn pre_existing_candidate_makes_cleanup_not_proven() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (plan, layout) = emacs_host_runner::supervision_plan(root.path(), "preexist", 30_000)?;
    let ready_marker = layout.temp_directory.join("preexist-descendant-ready");
    let leaked_pid = emacs_host_runner::spawn_preexisting_candidate(
        &plan.paths.candidate_executable,
        &ready_marker,
        FAKE_HOST_ENTRY_TEST,
    )?;
    let _guard = LeakGuard { pids: vec![leaked_pid] };
    let host_executable =
        std::env::current_exe().context("locating this test binary for fake-host re-entry")?;
    let mut command = emacs_host_runner::supervision_command(
        &host_executable,
        FAKE_HOST_ENTRY_TEST,
        &plan,
        &layout,
        "clean",
    )?;
    let observation = emacs_host_runner::run_owned_process(&mut command, &plan, &layout)?;
    ensure!(
        observation.status_code == Some(0),
        "the clean host must still exit zero; cleanup fail-closed is the discriminator, got {:?}",
        observation.status_code
    );
    ensure!(
        observation.cleanup == CleanupResult::NotProven,
        "a pre-existing candidate must make cleanup not_proven, got {:?} ({})",
        observation.cleanup,
        observation.cleanup_detail
    );
    ensure!(
        observation.cleanup_detail.contains("already present"),
        "the ledger must name the pre-existing attribution failure, got {}",
        observation.cleanup_detail
    );
    ensure!(
        !observation.passed_process_boundary(),
        "a pre-existing candidate must never satisfy the passing boundary"
    );
    Ok(())
}

#[test]
fn timeout_records_last_completed_barrier_and_stays_not_proven() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (plan, observation) =
        run_fake_scenario(root.path(), "hang_after_workspace_ready", "timeoutneg", 1_500)?;
    ensure!(observation.timed_out && observation.kill_requested);
    ensure!(
        observation.last_completed_barrier.as_deref() == Some("workspace_ready"),
        "the last completed barrier must be recorded on timeout, got {:?}",
        observation.last_completed_barrier
    );
    ensure!(
        observation.cleanup != CleanupResult::Pass,
        "timeout can never be credited as a passing cleanup"
    );
    ensure!(!observation.passed_process_boundary());
    let ledger: serde_json::Value =
        serde_json::from_slice(&durable_artifact(root.path(), "emacs/process-ledger.json")?)
            .context("timeout ledger must be readable JSON")?;
    ensure!(
        ledger["schema_version"] == "editor_host.process_ledger.v1",
        "the process ledger must keep the shared schema id, got {:?}",
        ledger["schema_version"]
    );
    ensure!(
        ledger["exit_class"] == "timed_out",
        "a deadline kill must record exit_class timed_out, got {:?}",
        ledger["exit_class"]
    );
    supervision_receipt(&plan, &observation, ObservationResult::NotProven)
        .validate()
        .context("the timed-out receipt must still validate honestly")?;
    Ok(())
}

/// Timeout/force cleanup must reap this run's leaked candidate descendant, not
/// only the host PID. A hang after a leak must not leave the descendant alive.
#[test]
fn timeout_reaps_this_run_leaked_descendant() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_plan, observation) =
        run_fake_scenario(root.path(), "leak_descendant_then_hang", "timeoutreap", 20_000)?;
    let _guard =
        LeakGuard { pids: observation.surviving_processes.iter().map(|line| line.pid).collect() };
    ensure!(
        observation.timed_out && observation.kill_requested,
        "the hang scenario must hit the runner deadline"
    );
    ensure!(
        observation.last_completed_barrier.as_deref() == Some("workspace_ready"),
        "barriers emitted before the hang must survive timeout, got {:?}",
        observation.last_completed_barrier
    );
    ensure!(
        observation.surviving_processes.is_empty(),
        "timeout must reap this-run candidate survivors, still observed {:?}",
        observation
            .surviving_processes
            .iter()
            .map(|line| format!("{} {}", line.pid, line.args))
            .collect::<Vec<_>>()
    );
    ensure!(
        observation.cleanup != CleanupResult::Pass,
        "reaping on timeout is not an orderly shutdown pass, got {:?} ({})",
        observation.cleanup,
        observation.cleanup_detail
    );
    ensure!(!observation.passed_process_boundary());
    Ok(())
}

/// A truncated trailing JSONL line must keep the valid prefix so timeout still
/// records the last completed barrier instead of wiping the stream.
#[test]
fn truncated_trailing_event_line_keeps_prior_barrier() -> Result<()> {
    let host_started = serde_json::json!({
        "schema_version": emacs_host_runner::DRIVER_SCHEMA_VERSION,
        "sequence": 1,
        "event": "host_started",
        "details": {"subject": "emacs"},
    });
    let workspace_ready = serde_json::json!({
        "schema_version": emacs_host_runner::DRIVER_SCHEMA_VERSION,
        "sequence": 2,
        "event": "workspace_ready",
        "details": {},
    });
    let bytes = format!("{host_started}\n{workspace_ready}\n{{\"schema_version\":\"");
    let events = emacs_host_runner::parse_driver_event_prefix(bytes.as_bytes());
    ensure!(events.len() == 2, "the valid prefix must be kept, got {} events", events.len());
    ensure!(events[1].kind == DriverEventKind::WorkspaceReady);
    ensure!(
        emacs_host_runner::parse_driver_events(bytes.as_bytes(), false).is_err(),
        "the strict parser must still refuse a truncated trailing line"
    );

    let root = tempfile::tempdir()?;
    let (_plan, observation) =
        run_fake_scenario(root.path(), "partial_event_then_hang", "partialevt", 1_500)?;
    ensure!(observation.timed_out && observation.kill_requested);
    ensure!(
        observation.last_completed_barrier.as_deref() == Some("workspace_ready"),
        "a truncated trailing event line must not erase the last barrier, got {:?}",
        observation.last_completed_barrier
    );
    ensure!(!observation.driver_complete);
    ensure!(observation.cleanup != CleanupResult::Pass);
    Ok(())
}

/// A complete lifecycle plus trailing garbage must keep the last barrier and
/// still refuse driver completeness / the passing process boundary.
#[test]
fn complete_lifecycle_with_trailing_garbage_cannot_pass() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_plan, observation) =
        run_fake_scenario(root.path(), "complete_then_trailing_garbage", "trailgarb", 30_000)?;
    ensure!(observation.status_code == Some(0), "the host itself must exit zero");
    ensure!(
        observation.last_completed_barrier.as_deref() == Some("shutdown_completed"),
        "the valid prefix must keep the completed ladder, got {:?}",
        observation.last_completed_barrier
    );
    ensure!(
        !observation.driver_complete,
        "trailing garbage after a complete ladder cannot count as a complete driver stream"
    );
    ensure!(
        !observation.passed_process_boundary(),
        "a corrupted event stream cannot satisfy the passing process boundary"
    );
    Ok(())
}

#[test]
fn malformed_driver_stream_fails_closed_with_bounded_diagnostics() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (plan, observation) =
        run_fake_scenario(root.path(), "garbage_events", "garbageneg", 30_000)?;
    ensure!(
        !observation.driver_complete,
        "malformed driver output cannot count as a complete host run"
    );
    ensure!(
        !observation.passed_process_boundary(),
        "an incomplete driver stream cannot satisfy the passing boundary"
    );
    let retained =
        String::from_utf8_lossy(&durable_artifact(root.path(), "emacs/driver-events.jsonl")?)
            .into_owned();
    ensure!(
        retained.contains("\"schema_version\":\"emacs_host_driver.v1\""),
        "the malformed stream prefix must be retained for diagnostics"
    );
    supervision_receipt(&plan, &observation, ObservationResult::NotProven)
        .validate()
        .context("a malformed-stream receipt must validate as honest fail-closed evidence")?;
    Ok(())
}

#[test]
fn nonzero_driver_failure_yields_failed_observation_evidence() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_plan, observation) =
        run_fake_scenario(root.path(), "driver_failed_exit3", "failedneg", 30_000)?;
    ensure!(observation.status_code == Some(3));
    ensure!(
        observation.cleanup != CleanupResult::Pass,
        "an abnormal exit cannot claim a passing cleanup"
    );
    ensure!(!observation.passed_process_boundary());
    ensure!(
        observation.events.iter().any(|event| event.kind == DriverEventKind::DriverFailed),
        "the recorded stream must retain the driver's own failure event"
    );
    Ok(())
}

#[test]
fn oversized_captures_carry_explicit_truncation_integrity_metadata() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_plan, observation) =
        run_fake_scenario(root.path(), "oversize_output", "boundspos", 30_000)?;
    ensure!(observation.status_code == Some(0));
    let bounds: serde_json::Value =
        serde_json::from_slice(&durable_artifact(root.path(), "emacs/capture-bounds.json")?)
            .context("capture bounds must be structured JSON")?;
    ensure!(
        bounds["schema_version"] == "emacs_host_capture_bounds.v1",
        "bounds carry their own schema version"
    );
    let rows = bounds["captures"].as_array().context("bounds enumerate every retained capture")?;
    let stdout_row = rows
        .iter()
        .find(|row| row["id"] == "emacs/driver-stdout.log")
        .context("the oversize stdout capture must have a bounds row")?;
    ensure!(
        stdout_row["truncated"] == true,
        "oversize output must declare truncation instead of presenting it as complete"
    );
    let original = stdout_row["original_byte_count"].as_u64().context("original size")?;
    let retained = stdout_row["retained_byte_count"].as_u64().context("retained size")?;
    ensure!(original > retained, "the original stream was larger than the retention bound");
    let identity = stdout_row["full_stream_sha256"].as_str().context("full-stream identity")?;
    ensure!(
        identity.len() == "sha256:".len() + 64 && identity.starts_with("sha256:"),
        "the full sanitized stream identity must be a sha256 value"
    );
    let retained_bytes = durable_artifact(root.path(), "emacs/driver-stdout.log")?;
    ensure!(
        retained_bytes.len() as u64 == retained,
        "the retained artifact size must match the bounds row"
    );
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(&retained_bytes);
    let retained_identity = format!(
        "sha256:{}",
        hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>()
    );
    ensure!(
        identity != retained_identity,
        "full-stream identity must not be the hash of the truncated prefix"
    );
    for row in rows {
        if row["id"] != "emacs/driver-stdout.log" {
            ensure!(row["truncated"] == false, "{} must declare completeness", row["id"]);
            ensure!(
                row["original_byte_count"] == row["retained_byte_count"],
                "{} byte counts must agree when complete",
                row["id"]
            );
        }
    }
    Ok(())
}

#[test]
fn chatty_output_never_persists_raw_private_paths() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_plan, observation) = run_fake_scenario(root.path(), "chatty_paths", "redactpos", 30_000)?;
    ensure!(
        observation.status_code == Some(0),
        "redaction must not corrupt the supervised run itself"
    );
    let retained =
        String::from_utf8_lossy(&durable_artifact(root.path(), "emacs/driver-stdout.log")?)
            .into_owned();
    ensure!(
        retained.contains("<RUN_ROOT>"),
        "the hermetic run root must be normalized in durable evidence; retained stdout head: {:?}",
        retained.chars().take(400).collect::<String>()
    );
    for private in [
        "/home/observer/.netrc",
        "C:\\Users\\observer\\secret-token.txt",
        "\\Users\\observer\\secret-token.txt",
    ] {
        ensure!(
            !retained.contains(private),
            "raw private-looking values must not survive into durable artifacts: {private}"
        );
    }
    for snapshot_name in ["processes-before.txt", "processes-after.txt"] {
        let snapshot = fs::read_to_string(root.path().join("raw").join(snapshot_name))
            .with_context(|| format!("reading persisted {snapshot_name}"))?;
        for private in [
            "/home/observer/.netrc",
            "C:\\Users\\observer\\secret-token.txt",
            "\\Users\\observer\\secret-token.txt",
        ] {
            ensure!(
                !snapshot.contains(private),
                "{snapshot_name} must not persist raw private-looking process-table text: {private}"
            );
        }
    }
    let ledger: serde_json::Value =
        serde_json::from_slice(&durable_artifact(root.path(), "emacs/process-ledger.json")?)
            .context("ledger must be readable JSON")?;
    ensure!(
        ledger["snapshot_persist"] == "ok",
        "process snapshots must persist, got {:?}",
        ledger["snapshot_persist"]
    );
    Ok(())
}

#[test]
fn capture_bounds_serialization_is_deterministic_across_runs() -> Result<()> {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let (_first_plan, first_observation) =
        run_fake_scenario(first.path(), "clean", "detfirst", 30_000)?;
    let (_second_plan, second_observation) =
        run_fake_scenario(second.path(), "clean", "detsecond", 30_000)?;
    ensure!(first_observation.status_code == Some(0));
    ensure!(second_observation.status_code == Some(0));
    let stable_rows = |root: &Path| -> Result<Vec<(String, String)>> {
        let bounds: serde_json::Value =
            serde_json::from_slice(&durable_artifact(root, "emacs/capture-bounds.json")?)?;
        Ok(bounds["captures"]
            .as_array()
            .context("bounds enumerate captures")?
            .iter()
            .filter(|row| row["id"] != "emacs/process-ledger.json")
            .map(|row| {
                (
                    row["id"].as_str().unwrap_or_default().to_string(),
                    row["full_stream_sha256"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect())
    };
    ensure!(
        stable_rows(first.path())? == stable_rows(second.path())?,
        "identical runs must derive identical content identities"
    );
    Ok(())
}

#[test]
fn separate_streams_remain_separate_artifacts() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_plan, observation) = run_fake_scenario(root.path(), "clean", "separapos", 30_000)?;
    let ids: BTreeSet<String> = observation.artifacts.iter().map(|item| item.id.clone()).collect();
    for required in [
        "emacs/driver-stdout.log",
        "emacs/driver-stderr.log",
        "emacs/driver-events.jsonl",
        "emacs/client.log",
        "emacs/perllsp.stderr",
        "emacs/initialize.json",
        "emacs/process-ledger.json",
        "emacs/capture-bounds.json",
    ] {
        ensure!(ids.contains(required), "{required} must be retained separately");
    }
    let ledger: serde_json::Value =
        serde_json::from_slice(&durable_artifact(root.path(), "emacs/process-ledger.json")?)
            .context("ledger must be readable JSON")?;
    ensure!(ledger["pid"].is_u64(), "the ledger records the supervised host pid");
    ensure!(
        ledger["schema_version"] == "editor_host.process_ledger.v1",
        "the process ledger must keep the shared schema id, got {:?}",
        ledger["schema_version"]
    );
    ensure!(
        ledger["exit_class"] == "success",
        "a status-0 host must record exit_class success, got {:?}",
        ledger["exit_class"]
    );
    ensure!(
        ledger["last_completed_barrier"] == serde_json::json!("shutdown_completed"),
        "the ledger records the final completed barrier"
    );
    Ok(())
}

#[test]
fn oversized_host_file_artifacts_bound_memory_and_fail_closed() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_plan, observation) =
        run_fake_scenario(root.path(), "oversize_host_files", "filebounds", 30_000)?;
    ensure!(observation.status_code == Some(0));
    ensure!(!observation.driver_complete, "an oversized event stream cannot certify completeness");
    ensure!(
        observation.last_completed_barrier.as_deref() == Some("shutdown_completed"),
        "the valid prefix still records the last barrier, got {:?}",
        observation.last_completed_barrier
    );
    ensure!(
        !observation.passed_process_boundary(),
        "truncated host files cannot pass the process boundary"
    );
    let bounds: serde_json::Value =
        serde_json::from_slice(&durable_artifact(root.path(), "emacs/capture-bounds.json")?)
            .context("capture bounds must be structured JSON")?;
    let rows = bounds["captures"].as_array().context("bounds enumerate every retained capture")?;
    let ledger: serde_json::Value =
        serde_json::from_slice(&durable_artifact(root.path(), "emacs/process-ledger.json")?)
            .context("ledger must be readable JSON")?;
    ensure!(
        ledger["event_stream"] == "truncated",
        "the ledger must name event-stream truncation, got {:?}",
        ledger["event_stream"]
    );
    ensure!(
        ledger["schema_version"] == "editor_host.process_ledger.v1",
        "oversized runs still emit the shared ledger schema"
    );
    for id in [
        "emacs/driver-events.jsonl",
        "emacs/client.log",
        "emacs/perllsp.stderr",
        "emacs/initialize.json",
    ] {
        let row = rows.iter().find(|row| row["id"] == id).with_context(|| {
            format!("{id} must have a bounds row when the host file exceeds the capture window")
        })?;
        ensure!(row["truncated"] == true, "{id} must declare truncation");
        let original = row["original_byte_count"].as_u64().context("original size")?;
        let retained = row["retained_byte_count"].as_u64().context("retained size")?;
        ensure!(original > retained, "{id} original stream was larger than the retention bound");
        let identity = row["full_stream_sha256"].as_str().context("full-stream identity")?;
        let retained_bytes = durable_artifact(root.path(), id)?;
        ensure!(
            retained_bytes.len() as u64 == retained,
            "{id} retained artifact size must match the bounds row"
        );
        use sha2::Digest as _;
        let mut hasher = sha2::Sha256::new();
        hasher.update(&retained_bytes);
        let retained_identity = format!(
            "sha256:{}",
            hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>()
        );
        ensure!(
            identity != retained_identity,
            "{id} full-stream identity must not be the hash of the retained window"
        );
    }
    Ok(())
}

#[test]
fn receipts_fail_closed_through_the_production_validator() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (plan, clean) = run_fake_scenario(root.path(), "clean", "receiptpos", 30_000)?;
    ensure!(clean.cleanup == CleanupResult::Pass);

    let manufactured = supervision_receipt(&plan, &clean, ObservationResult::Pass);
    let error = manufactured
        .validate()
        .err()
        .context("an all-not-proven receipt cannot claim an overall pass")?;
    ensure!(
        error.to_string().contains("position encoding")
            || error.to_string().contains("proven process cleanup")
            || error.to_string().contains("diagnostic"),
        "the refusal must name unobserved evidence: {error}"
    );

    let honest = supervision_receipt(&plan, &clean, ObservationResult::NotProven);
    honest
        .validate()
        .context("honest not-proven supervision receipts validate against production law")?;
    ensure!(honest.journey.len() == 1, "the fixture derives exactly one fail-closed journey cell");
    ensure!(
        honest.journey[0].result == ObservationResult::NotProven,
        "the supervised journey cell must stay not_proven, never synthesized"
    );
    ensure!(
        honest.diagnostics.advertised_mode == DiagnosticMode::NotProven,
        "unobserved diagnostics must stay not_proven"
    );
    ensure!(
        honest.process_cleanup == CleanupResult::Pass,
        "receipt must carry the observed cleanup disposition unchanged"
    );
    Ok(())
}

/// Build a receipt that satisfies the production validator's not-proven gate
/// while carrying the run plan's identity verbatim, so the binding seam (the
/// only thing `validate_receipt_binding` exercises) can be asserted in
/// isolation.
fn binding_receipt(
    plan: &emacs_host_runner::EmacsHostRunPlan,
    observation: &emacs_host_runner::ProcessObservation,
) -> xtask::editor_client_compat::EditorClientCompatReceipt {
    emacs_host_runner::build_receipt(
        plan,
        observation,
        not_proven_capabilities(),
        default_not_proven_diagnostics(),
        vec![JourneyCell {
            id: plan.identity.journey_selector.clone(),
            capability_basis: CapabilityBasis::NotApplicable,
            observed: observation.passed_process_boundary(),
            result: ObservationResult::NotProven,
            evidence: Vec::new(),
            limitation: Some(
                "binding-test fixture: production validator's not-proven gate carries the receipt"
                    .to_string(),
            ),
        }],
        ObservationResult::NotProven,
        Some(FailureClass::Cleanup),
        vec!["binding-test fixture: validate_receipt_binding under test".to_string()],
        "binding-test fixture: validate_receipt_binding under test (#15338)".to_string(),
    )
}

/// The emacs producer must enforce the same binding seams at its producer
/// boundary the four vim siblings do (#15338). A receipt composed by the
/// helper above with the very plan the helper binds it against satisfies
/// every fresh-binding check.
#[test]
fn validate_receipt_binding_accepts_a_receipt_for_the_run_that_emitted_it() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (plan, observation) = run_fake_scenario(root.path(), "binding", "bindingaccept", 30_000)?;
    let receipt = binding_receipt(&plan, &observation);
    ensure!(
        receipt.validate().is_ok(),
        "the binding-test receipt must satisfy the production validator"
    );
    ensure!(
        emacs_host_runner::validate_receipt_binding(&receipt, &plan).is_ok(),
        "a receipt composed for the run that emitted it must satisfy its own binding law"
    );
    Ok(())
}

/// Each binding seam must refuse a stale receipt independently. Mutating one
/// field at a time proves every check is a real gate, not a vacuous
/// aggregate that fails for unrelated reasons.
#[test]
fn validate_receipt_binding_rejects_every_stale_seam_independently() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (plan, observation) = run_fake_scenario(root.path(), "binding", "bindingseam", 30_000)?;
    let receipt = binding_receipt(&plan, &observation);

    let mut wrong_product = receipt.clone();
    wrong_product.host.product = "vim".to_string();
    ensure!(
        emacs_host_runner::validate_receipt_binding(&wrong_product, &plan).is_err(),
        "a foreign host product must refuse the binding"
    );

    let mut wrong_client_id = receipt.clone();
    wrong_client_id.host.client_id = "not_eglot_subject".to_string();
    ensure!(
        emacs_host_runner::validate_receipt_binding(&wrong_client_id, &plan).is_err(),
        "a mismatched client_id must refuse the binding"
    );

    let mut wrong_emacs_version = receipt.clone();
    wrong_emacs_version.host.version = "GNU Emacs 99.99 (not the plan pin)".to_string();
    ensure!(
        emacs_host_runner::validate_receipt_binding(&wrong_emacs_version, &plan).is_err(),
        "an emacs version mismatch must refuse the binding"
    );

    let mut wrong_emacs_build = receipt.clone();
    wrong_emacs_build.host.executable_sha256 = format!("sha256:{}", "b".repeat(64));
    ensure!(
        emacs_host_runner::validate_receipt_binding(&wrong_emacs_build, &plan).is_err(),
        "an emacs executable sha256 mismatch must refuse the binding"
    );

    let mut wrong_candidate_sha = receipt.clone();
    wrong_candidate_sha.candidate_sha = String::from("0000000000000000000000000000000000000000");
    ensure!(
        emacs_host_runner::validate_receipt_binding(&wrong_candidate_sha, &plan).is_err(),
        "a candidate_sha mismatch must refuse the binding"
    );

    let mut wrong_artifact_sha = receipt.clone();
    wrong_artifact_sha.server.artifact_sha256 = format!("sha256:{}", "c".repeat(64));
    ensure!(
        emacs_host_runner::validate_receipt_binding(&wrong_artifact_sha, &plan).is_err(),
        "a candidate_artifact_sha256 mismatch must refuse the binding"
    );

    let mut wrong_fixture = receipt.clone();
    wrong_fixture.workspace_fixture.digest = format!("sha256:{}", "d".repeat(64));
    ensure!(
        emacs_host_runner::validate_receipt_binding(&wrong_fixture, &plan).is_err(),
        "a workspace_fixture.digest mismatch must refuse the binding"
    );

    let mut wrong_driver = receipt.clone();
    wrong_driver.integration.driver_sha256 = format!("sha256:{}", "e".repeat(64));
    ensure!(
        emacs_host_runner::validate_receipt_binding(&wrong_driver, &plan).is_err(),
        "an integration.driver_sha256 mismatch must refuse the binding"
    );

    Ok(())
}

/// A receipt produced by one run must refuse a plan from another run, even
/// when both plans are individually valid. The binding is two-sided: the
/// foreign plan never satisfies a fresh-from-its-plan sibling.
#[test]
fn validate_receipt_binding_rejects_a_plan_from_another_run() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (plan, observation) = run_fake_scenario(root.path(), "binding", "bindingfirst", 30_000)?;
    let receipt = binding_receipt(&plan, &observation);

    let second_root = tempfile::tempdir()?;
    let (other_plan, _other_observation) =
        run_fake_scenario(second_root.path(), "binding", "bindingsecond", 30_000)?;
    ensure!(
        emacs_host_runner::validate_receipt_binding(&receipt, &other_plan).is_err(),
        "a receipt from another run must refuse a foreign plan"
    );
    Ok(())
}
