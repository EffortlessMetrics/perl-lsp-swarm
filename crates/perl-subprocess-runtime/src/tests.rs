// `select_path_candidate` and `candidate_priority` are cross-platform and
// exported for test use on all platforms.  Import them unconditionally so the
// ripr quality gate can observe call paths to these seams on Linux CI runners.
use crate::os_runtime::{candidate_priority, select_path_candidate};
#[cfg(windows)]
use crate::os_runtime::{resolve_cmd_exe, resolve_command_invocation, windows_program_priority};
use crate::*;

#[test]
fn test_subprocess_output_success() {
    let output = SubprocessOutput { stdout: vec![1, 2, 3], stderr: vec![], status_code: 0 };
    assert!(output.success());
}

#[test]
fn test_subprocess_output_failure() {
    let output = SubprocessOutput { stdout: vec![], stderr: b"error".to_vec(), status_code: 1 };
    assert!(!output.success());
    assert_eq!(output.stderr_lossy(), "error");
}

#[test]
fn test_subprocess_error_display() {
    let error = SubprocessError::new("test error");
    assert_eq!(format!("{}", error), "test error");
}

#[test]
fn test_mock_runtime() {
    use mock::*;

    let runtime = MockSubprocessRuntime::new();
    runtime.add_response(MockResponse::success(b"formatted code".to_vec()));

    let result = runtime.run_command("perltidy", &["-st"], Some(b"my $x = 1;"));

    assert!(result.is_ok());
    let output = perl_test_must::must(result);
    assert!(output.success());
    assert_eq!(output.stdout_lossy(), "formatted code");

    let invocations = runtime.invocations();
    assert_eq!(invocations.len(), 1);
    assert_eq!(invocations[0].program, "perltidy");
    assert_eq!(invocations[0].args, vec!["-st"]);
    assert_eq!(invocations[0].stdin, Some(b"my $x = 1;".to_vec()));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_os_runtime_echo() {
    let runtime = OsSubprocessRuntime::new();
    #[cfg(windows)]
    let result = runtime.run_command("cmd.exe", &["/C", "echo", "hello"], None);
    #[cfg(not(windows))]
    let result = runtime.run_command("echo", &["hello"], None);

    assert!(result.is_ok());
    let output = perl_test_must::must(result);
    assert!(output.success());
    assert!(output.stdout_lossy().trim() == "hello");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_os_runtime_nonexistent() {
    let runtime = OsSubprocessRuntime::new();

    let result = runtime.run_command("nonexistent_program_xyz", &[], None);

    assert!(result.is_err());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_os_runtime_rejects_empty_program_name() {
    let runtime = OsSubprocessRuntime::new();
    let result = runtime.run_command("   ", &["--version"], None);
    assert!(result.is_err());
    let err = result.expect_err("empty program name must be rejected");
    assert!(err.message.contains("must not be empty"));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_os_runtime_rejects_nul_bytes_in_program_or_args() {
    let runtime = OsSubprocessRuntime::new();

    let bad_program = runtime.run_command("perl\0", &["--version"], None);
    assert!(bad_program.is_err());
    let bad_program_err = bad_program.expect_err("NUL in program must be rejected");
    assert!(bad_program_err.message.contains("NUL"));

    let bad_arg = runtime.run_command("perl", &["-e", "print \"ok\"\0"], None);
    assert!(bad_arg.is_err());
    let bad_arg_err = bad_arg.expect_err("NUL in arg must be rejected");
    assert!(bad_arg_err.message.contains("NUL"));
}

#[cfg(windows)]
#[test]
fn test_resolve_command_invocation_uses_cmd_for_batch_wrappers() {
    let cmd = perl_test_must::must(resolve_command_invocation(
        r"C:\Strawberry\perl\bin\perltidy.bat",
        &["-st", "-se"],
    ));

    // The cmd.exe used for batch wrappers is resolved to an ABSOLUTE path —
    // never the bare "cmd.exe", which CreateProcess would search CWD-first.
    let program = cmd.get_program().to_string_lossy().to_string();
    let args: Vec<String> = cmd.get_args().map(|arg| arg.to_string_lossy().to_string()).collect();
    assert!(
        std::path::Path::new(&program).is_absolute()
            && program.to_ascii_lowercase().ends_with("cmd.exe"),
        "batch wrapper must run via an absolute cmd.exe path, not a bare name; got: {program}"
    );
    // The /C payload is composed in cmd.exe conventions (per-token `"..."`),
    // wrapped in ONE extra outer quote pair that cmd /S strips, and appended as
    // a raw (un-MSVC-escaped) argument so its quotes reach cmd.exe verbatim
    // (#17371).  std's default escaping would turn the inner `"` into `\"`,
    // which cmd.exe cannot parse.
    assert_eq!(
        args,
        vec![
            "/D".to_string(),
            "/V:OFF".to_string(),
            "/S".to_string(),
            "/C".to_string(),
            "\"\"C:\\Strawberry\\perl\\bin\\perltidy.bat\" \"-st\" \"-se\"\"".to_string(),
        ]
    );
}

/// Verify that /V:OFF is present in the cmd.exe argument list.
///
/// Without /V:OFF, cmd.exe with delayed expansion enabled would expand
/// `!VAR!` patterns inside arguments, which is an information-disclosure
/// vector and, in edge cases, an injection vector.
#[cfg(windows)]
#[test]
fn test_resolve_command_invocation_includes_v_off_flag() {
    let cmd = perl_test_must::must(resolve_command_invocation(
        r"C:\tools\perlcritic.bat",
        &["--profile=!TEMP!"],
    ));

    let program = cmd.get_program().to_string_lossy().to_string();
    let args: Vec<String> = cmd.get_args().map(|arg| arg.to_string_lossy().to_string()).collect();
    assert!(
        std::path::Path::new(&program).is_absolute()
            && program.to_ascii_lowercase().ends_with("cmd.exe"),
        "batch wrapper must run via an absolute cmd.exe path; got: {program}"
    );
    assert!(
        args.contains(&"/V:OFF".to_string()),
        "/V:OFF must be present to disable delayed expansion; got: {:?}",
        args
    );
}

/// `%TEMP%` in a batch-wrapper argument would be silently substituted by
/// cmd.exe's command-line expansion pass (`%` has no command-line escape), so
/// the resolver must fail closed instead of corrupting the argument (#17371).
#[cfg(windows)]
#[test]
fn test_resolve_command_invocation_fails_closed_on_expandable_percent_ref() {
    // TEMP is defined in every Windows environment.
    let result = resolve_command_invocation(r"C:\tools\perlcritic.bat", &[r"--out=%TEMP%\x"]);
    assert!(result.is_err(), "an expandable %NAME% argument must fail closed; got: {result:?}");
    let err = result.expect_err("must be Err");
    assert!(
        err.message.contains("cmd.exe would substitute"),
        "error must explain the %...% substitution refusal; got: {}",
        err.message
    );
}

/// cmd.exe supplies `%__CD__%`, `%RANDOM%` and `%=C:%` itself, so they are
/// substituted on the `/C` line even though no environment entry exists. The
/// resolver must refuse them before spawn (#17437). No environment mutation is
/// needed: either the name is absent (the cmd-supplied branch refuses it) or it
/// is present (the environment branch refuses it).
#[cfg(windows)]
#[test]
fn test_resolve_command_invocation_fails_closed_on_cmd_supplied_percent_refs() {
    for arg in ["--label=%__CD__%", "--seed=%RANDOM%", "--drive=%=C:%", "--label=%cd%"] {
        let result = resolve_command_invocation(r"C:\tools\wrapper.bat", &[arg]);
        let err = perl_test_must::must_err_with(result, "cmd-supplied %NAME% must fail closed");
        assert!(err.message.contains(arg), "error must name {arg:?}; got: {}", err.message);
    }
}

#[cfg(windows)]
#[test]
fn test_resolve_command_invocation_preserves_executable_paths() {
    let cmd = perl_test_must::must(resolve_command_invocation(
        r"C:\tools\perlcritic.exe",
        &["--version"],
    ));

    assert_eq!(cmd.get_program(), std::ffi::OsStr::new(r"C:\tools\perlcritic.exe"));
    let args: Vec<String> = cmd.get_args().map(|arg| arg.to_string_lossy().to_string()).collect();
    assert_eq!(args, vec!["--version".to_string()]);
}

#[cfg(windows)]
#[test]
fn test_windows_program_priority_prefers_real_wrappers_over_extensionless_shims() {
    let mut candidates = [
        r"C:\Strawberry\perl\bin\perltidy".to_string(),
        r"C:\Strawberry\perl\bin\perltidy.bat".to_string(),
        r"C:\tools\perltidy.exe".to_string(),
    ];
    candidates.sort_by_key(|candidate| windows_program_priority(candidate));

    assert_eq!(candidates.last().map(String::as_str), Some(r"C:\tools\perltidy.exe"));
    assert!(
        windows_program_priority(r"C:\Strawberry\perl\bin\perltidy.bat")
            > windows_program_priority(r"C:\Strawberry\perl\bin\perltidy")
    );
}

// --- Lossy UTF-8 conversion contracts (invalid bytes) ---

#[test]
fn test_stdout_lossy_replaces_invalid_utf8() {
    // 0xFF is never valid UTF-8; lossy conversion must substitute U+FFFD and
    // preserve the valid prefix rather than panic or drop bytes.
    let output =
        SubprocessOutput { stdout: vec![b'o', b'k', 0xFF], stderr: Vec::new(), status_code: 0 };
    let text = output.stdout_lossy();
    assert!(text.starts_with("ok"), "valid prefix preserved: {text:?}");
    assert!(text.contains('\u{FFFD}'), "invalid byte replaced with U+FFFD: {text:?}");
}

#[test]
fn test_stderr_lossy_replaces_each_invalid_byte() {
    let output = SubprocessOutput { stdout: Vec::new(), stderr: vec![0xFF, 0xFE], status_code: 1 };
    // Two independent invalid bytes become two replacement characters.
    assert_eq!(output.stderr_lossy(), "\u{FFFD}\u{FFFD}");
}

#[test]
fn test_lossy_helpers_on_empty_streams_return_empty() {
    let output = SubprocessOutput { stdout: Vec::new(), stderr: Vec::new(), status_code: 0 };
    assert_eq!(output.stdout_lossy(), "");
    assert_eq!(output.stderr_lossy(), "");
}

// --- MockResponse constructors ---

#[test]
fn test_mock_response_success_sets_zero_status_and_empty_stderr() {
    let response = mock::MockResponse::success(b"out".to_vec());
    assert_eq!(response.stdout, b"out");
    assert!(response.stderr.is_empty(), "success carries no stderr");
    assert_eq!(response.status_code, 0);
}

#[test]
fn test_mock_response_failure_sets_stderr_and_status_with_empty_stdout() {
    let response = mock::MockResponse::failure(b"boom".to_vec(), 2);
    assert!(response.stdout.is_empty(), "failure carries no stdout");
    assert_eq!(response.stderr, b"boom");
    assert_eq!(response.status_code, 2);
}

// --- SubprocessError as a std::error::Error trait object ---

#[test]
fn test_subprocess_error_usable_as_std_error_trait_object() {
    let error = SubprocessError::new("disk full");
    let dyn_error: &dyn std::error::Error = &error;
    assert_eq!(dyn_error.to_string(), "disk full");
    assert!(dyn_error.source().is_none(), "leaf error has no source");
}

// --- CWD-exclusion security invariant: cross-platform call-observation tests ---
//
// `select_path_candidate` and `candidate_priority` are pure functions that use
// only cross-platform APIs (`Path::is_absolute`, `std::fs::canonicalize`,
// `Path::parent`).  These tests exercise the security-critical seams on ALL
// platforms — including Linux CI — so the ripr quality gate can observe the
// call paths without requiring a Windows runner.
//
// The tests use POSIX-absolute paths (`/usr/bin/perltidy`) on non-Windows and
// Windows-absolute paths (`C:\tools\perltidy.exe`) on Windows.  The underlying
// logic is identical on both; only the path syntax differs.

/// Disposable directory tree for `select_path_candidate` proofs that need real
/// on-disk candidates (canonicalize-the-file + fail-closed).
struct SelectPathTempTree {
    root: std::path::PathBuf,
}

impl SelectPathTempTree {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "perl-subprocess-select-path-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create select-path temp tree");
        Self { root }
    }

    fn dir(&self, name: &str) -> std::path::PathBuf {
        let dir = self.root.join(name);
        std::fs::create_dir_all(&dir).expect("create select-path temp dir");
        dir
    }

    fn plant(&self, dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"").expect("plant select-path candidate");
        path
    }
}

impl Drop for SelectPathTempTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Layer 1 — absolute check: a relative candidate is always rejected, returning
/// `None`.  This pins the `!Path::new(c).is_absolute() { return false; }` seam.
#[test]
fn test_select_path_candidate_rejects_relative_candidates_on_all_platforms() {
    let cwd = std::env::temp_dir();
    let candidates = &["relative_tool"];
    let result = select_path_candidate(candidates, &cwd);
    assert!(
        result.is_none(),
        "a relative candidate must be rejected on all platforms; got: {result:?}"
    );
}

/// Layer 1 — empty list: no candidates means `None` (tool not found, fail closed).
#[test]
fn test_select_path_candidate_empty_candidates_returns_none() {
    let cwd = std::env::temp_dir();
    let candidates: &[&str] = &[];
    let result = select_path_candidate(candidates, &cwd);
    assert!(result.is_none(), "empty candidate list must return None; got: {result:?}");
}

#[cfg(windows)]
#[test]
fn availability_rejects_absolute_and_separator_bearing_inputs()
-> Result<(), Box<dyn std::error::Error>> {
    let existing = std::env::current_exe()?;
    let existing = existing.to_str().ok_or("current executable path is not UTF-8")?;
    let missing = r"C:\definitely-not-a-real-tool-14815.exe";

    for command in [
        existing,
        missing,
        r".\tool.exe",
        r"tools\tool.exe",
        "tools/tool.exe",
        "C:tool.exe",
        "",
        ".",
        "..",
    ] {
        if crate::command_exists(command) {
            return Err(format!("bare-name availability admitted path input {command:?}").into());
        }
    }
    for command in [existing, missing] {
        if crate::resolve_program(command)? != command {
            return Err("launch resolution must preserve caller-resolved absolute paths".into());
        }
    }
    Ok(())
}

/// Layer 2 — CWD exclusion: a candidate whose parent is the CWD is rejected.
///
/// Uses a synthetic non-existent path so no real file system lookup is needed.
/// When `canonicalize` fails for a non-existent dir the function falls back to
/// raw path comparison, which is sufficient for this layer-2 proof.
#[test]
fn test_select_path_candidate_cwd_parent_candidate_rejected() {
    let tree = SelectPathTempTree::new("cwd-parent");
    let cwd = tree.dir("workspace");
    let candidate = tree.plant(&cwd, "planted_tool");
    let candidate_str = candidate.to_string_lossy().to_string();
    let candidate_refs: Vec<&str> = vec![candidate_str.as_str()];
    let result = select_path_candidate(&candidate_refs, &cwd);
    // The candidate's canonical path lies under the CWD, so it must be excluded.
    assert!(
        result.is_none(),
        "a candidate whose parent is the CWD must be rejected; got: {result:?}"
    );
}

/// Layer 2 — CWD subtree: a candidate under `<cwd>/bin` must be rejected even
/// though its immediate parent is not the CWD directory itself.
#[test]
fn test_select_path_candidate_rejects_candidate_in_cwd_subtree() {
    let tree = SelectPathTempTree::new("cwd-subtree");
    let cwd = tree.dir("workspace");
    let bin = tree.dir("workspace/bin");
    let planted = tree.plant(&bin, "perltidy.exe");
    let safe_dir = tree.dir("usr-bin");
    let safe = tree.plant(&safe_dir, "perltidy.exe");
    let candidates = [planted.to_string_lossy().into_owned(), safe.to_string_lossy().into_owned()];
    let candidate_refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_refs, &cwd);
    assert_eq!(
        result.as_deref(),
        Some(safe.as_path()),
        "a candidate under `<cwd>/bin` must be rejected; safe PATH binary must win"
    );
}

/// Fail closed when the working directory cannot be canonicalized.
#[test]
fn test_select_path_candidate_fail_closed_when_cwd_missing() {
    let tree = SelectPathTempTree::new("missing-cwd");
    let safe_dir = tree.dir("usr-bin");
    let safe = tree.plant(&safe_dir, "perltidy.exe");
    let missing_cwd = tree.root.join("definitely-not-a-real-cwd");
    let candidate_refs = [safe.to_string_lossy().into_owned()];
    let candidate_ref_strs: Vec<&str> = candidate_refs.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_ref_strs, &missing_cwd);
    assert!(result.is_none(), "missing CWD must fail closed; got: {result:?}");
}

/// At a filesystem root CWD, subtree matching would reject every absolute path;
/// installed tools outside the root directory must remain selectable.
#[cfg(unix)]
#[test]
fn test_select_path_candidate_filesystem_root_cwd_admits_usr_bin() {
    use std::path::Path;
    let cwd = Path::new("/");
    let candidate = Path::new("/usr/bin/true");
    if !candidate.is_file() {
        return;
    }
    let candidate_str = candidate.to_string_lossy().to_string();
    let result = select_path_candidate(&[candidate_str.as_str()], cwd);
    assert_eq!(
        result.as_deref(),
        Some(candidate),
        "filesystem-root CWD must not reject installed tools under /usr/bin"
    );
}

/// Fail-closed: a non-existent absolute candidate is dropped rather than compared
/// via a raw parent-path fallback.
#[test]
fn test_select_path_candidate_fail_closed_on_nonexistent_candidate() {
    let tree = SelectPathTempTree::new("fail-closed");
    let cwd = tree.dir("workspace");
    let safe_dir = tree.dir("usr-bin");
    let safe = tree.plant(&safe_dir, "perltidy.exe");
    let missing = safe_dir.join("definitely-missing-perltidy.exe");
    let candidates = [missing.to_string_lossy().into_owned(), safe.to_string_lossy().into_owned()];
    let candidate_refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_refs, &cwd);
    assert_eq!(
        result.as_deref(),
        Some(safe.as_path()),
        "non-existent candidate must be dropped fail-closed; safe binary must win"
    );
}

/// Symlink whose literal path is outside the CWD but whose target resolves inside
/// the CWD must be rejected.
#[cfg(unix)]
#[test]
fn test_select_path_candidate_rejects_symlink_target_inside_cwd() {
    use std::os::unix::fs::symlink;

    let tree = SelectPathTempTree::new("symlink-into-cwd");
    let cwd = tree.dir("workspace");
    let outside = tree.dir("outside");
    let planted = tree.plant(&cwd, "perltidy.exe");
    let link = outside.join("perltidy.exe");
    symlink(&planted, &link).expect("create symlink into CWD");
    let safe_dir = tree.dir("usr-bin");
    let safe = tree.plant(&safe_dir, "perltidy.exe");
    let candidates = [link.to_string_lossy().into_owned(), safe.to_string_lossy().into_owned()];
    let candidate_refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_refs, &cwd);
    assert_eq!(
        result.as_deref(),
        Some(safe.as_path()),
        "symlink into CWD must be rejected; safe PATH binary must win"
    );
}

#[cfg(unix)]
#[test]
fn test_select_path_candidate_symlink_into_cwd_only_returns_none() {
    use std::os::unix::fs::symlink;

    let tree = SelectPathTempTree::new("symlink-only");
    let cwd = tree.dir("workspace");
    let outside = tree.dir("outside");
    let planted = tree.plant(&cwd, "perltidy.exe");
    let link = outside.join("perltidy.exe");
    symlink(&planted, &link).expect("create symlink into CWD");
    let candidate_refs = [link.to_string_lossy().into_owned()];
    let candidate_ref_strs: Vec<&str> = candidate_refs.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_ref_strs, &cwd);
    assert!(
        result.is_none(),
        "symlink-only candidate resolving into CWD must return None; got: {result:?}"
    );
}

/// Priority: `candidate_priority` assigns `.exe` > `.com` > `.cmd` > `.bat` >
/// any other extension > no extension.  Pin all six priority tiers.
#[test]
fn test_candidate_priority_ordering_all_tiers() {
    assert_eq!(candidate_priority("tool.exe"), 5, ".exe must be highest priority");
    assert_eq!(candidate_priority("tool.com"), 4, ".com must be second");
    assert_eq!(candidate_priority("tool.cmd"), 3, ".cmd must be third");
    assert_eq!(candidate_priority("tool.bat"), 2, ".bat must be fourth");
    assert_eq!(candidate_priority("tool.sh"), 1, "other extension must be fifth");
    assert_eq!(candidate_priority("tool"), 0, "no extension must be lowest");
}

/// Priority is case-insensitive: `.EXE` and `.Exe` must score the same as `.exe`.
#[test]
fn test_candidate_priority_case_insensitive() {
    assert_eq!(candidate_priority("tool.EXE"), candidate_priority("tool.exe"));
    assert_eq!(candidate_priority("tool.BAT"), candidate_priority("tool.bat"));
    assert_eq!(candidate_priority("tool.CMD"), candidate_priority("tool.cmd"));
}

// --- Windows binary-planting RCE regression (CWD exclusion) ---
//
// These tests use `select_path_candidate`, the pure inner function of
// `resolve_windows_program`, so they run on any OS and require no real PATH
// or file system setup.  They validate the security invariant: a binary
// located in the current working directory must NEVER be selected for a
// bare-name tool resolution, even when it has a higher-priority extension.

/// RCE regression: a planted `perltidy.exe` in the CWD must not be selected
/// when a legitimate `perltidy.exe` exists on PATH.
#[test]
fn test_select_path_candidate_planted_cwd_binary_is_rejected_in_favor_of_path() {
    let tree = SelectPathTempTree::new("planted-vs-path");
    let cwd = tree.dir("workspace");
    let planted = tree.plant(&cwd, "perltidy.exe");
    let safe_dir = tree.dir("usr-bin");
    let safe = tree.plant(&safe_dir, "perltidy.exe");
    let candidates = [planted.to_string_lossy().into_owned(), safe.to_string_lossy().into_owned()];
    let candidate_refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_refs, &cwd);
    assert_eq!(
        result.as_deref(),
        Some(safe.as_path()),
        "planted CWD binary must not be selected; legitimate PATH binary must win"
    );
}

/// Security invariant: when the only candidate is under the CWD, resolve to
/// `None` rather than executing a planted binary.
#[test]
fn test_select_path_candidate_cwd_only_returns_none() {
    let tree = SelectPathTempTree::new("cwd-only");
    let cwd = tree.dir("workspace");
    let planted = tree.plant(&cwd, "perltidy.exe");
    let candidate_refs = [planted.to_string_lossy().into_owned()];
    let candidate_ref_strs: Vec<&str> = candidate_refs.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_ref_strs, &cwd);
    assert!(
        result.is_none(),
        "a planted-only candidate list must return None, not execute the planted binary; got: {result:?}"
    );
}

/// Baseline: a candidate on a real PATH directory (not CWD) resolves correctly.
#[test]
fn test_select_path_candidate_legitimate_path_binary_resolves() {
    let tree = SelectPathTempTree::new("legitimate-path");
    let cwd = tree.dir("workspace");
    let safe_dir = tree.dir("usr-bin");
    let safe = tree.plant(&safe_dir, "perltidy.exe");
    let candidate_refs = [safe.to_string_lossy().into_owned()];
    let candidate_ref_strs: Vec<&str> = candidate_refs.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_ref_strs, &cwd);
    assert_eq!(
        result.as_deref(),
        Some(safe.as_path()),
        "a legitimate PATH binary must resolve when CWD is different"
    );
}

/// Extension priority: among PATH candidates, `.exe` must beat `.bat`.
/// The CWD exclusion must not disturb the priority ordering among safe
/// candidates.
#[test]
fn test_select_path_candidate_extension_priority_preserved_among_path_candidates() {
    let tree = SelectPathTempTree::new("ext-priority");
    let cwd = tree.dir("workspace");
    let safe_dir = tree.dir("usr-bin");
    let bat = tree.plant(&safe_dir, "perltidy.bat");
    let exe = tree.plant(&safe_dir, "perltidy.exe");
    let candidates = [bat.to_string_lossy().into_owned(), exe.to_string_lossy().into_owned()];
    let candidate_refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_refs, &cwd);
    assert_eq!(
        result.as_deref(),
        Some(exe.as_path()),
        ".exe must beat .bat in extension priority ordering"
    );
}

// --- Empty-PATH-entry bypass regression (relative-candidate rejection) ---
//
// An empty `;;` or trailing `;` PATH entry causes `split_paths` to yield an
// empty dir, which `dir.join("perltidy")` turns into a RELATIVE path.  The
// relative candidate resolves against the CWD at `.is_file()` time, so a
// planted workspace binary survives into the candidate list.  These tests
// verify that `select_path_candidate` rejects all relative candidates —
// regardless of whether they happen to coincide with a CWD binary.

/// A bare relative candidate (as produced by an empty PATH entry) must be
/// rejected and return `None` — never executed.
#[cfg(windows)]
#[test]
fn test_select_path_candidate_relative_candidate_returns_none() {
    // `"perltidy.EXE"` is relative — no drive letter, no leading backslash.
    // This is exactly what an empty PATH entry produces via `dir.join(program)`.
    let cwd = std::path::PathBuf::from(r"C:\Users\user\project");
    let candidates = &["perltidy.EXE"];
    let result = select_path_candidate(candidates, &cwd);
    assert!(result.is_none(), "a relative candidate must always be rejected; got: {result:?}");
}

/// A relative candidate alongside a legitimate absolute PATH candidate: only
/// the absolute one is selected; the relative one is silently dropped.
#[test]
fn test_select_path_candidate_relative_candidate_dropped_absolute_path_wins() {
    let tree = SelectPathTempTree::new("relative-drop");
    let cwd = tree.dir("workspace");
    let safe_dir = tree.dir("usr-bin");
    let safe = tree.plant(&safe_dir, "perltidy.exe");
    let candidates = ["perltidy.EXE".to_string(), safe.to_string_lossy().into_owned()];
    let candidate_refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_refs, &cwd);
    assert_eq!(
        result.as_deref(),
        Some(safe.as_path()),
        "relative candidate must be dropped; absolute PATH binary must win"
    );
}

// --- Has-extension bare-name bypass regression ---
//
// A bare name WITH an extension but NO separator (e.g. "perltidy.exe") must
// not be passed through to `Command::new` unchanged.  Windows' CreateProcess
// searches the CWD before PATH, so `Command::new("perltidy.exe")` with a
// planted workspace binary is an RCE.  `resolve_windows_program` now routes
// these through the same PATH-only search as extensionless bare names.
//
// These tests exercise `select_path_candidate` directly (the pure fn) because
// the real `resolve_windows_program` needs the binary to exist on disk.  The
// security property being tested is that the selection layer rejects any
// candidate whose parent is the CWD — identical to the planted-binary tests
// above — confirming that extensioned bare names feed the same safe path.

/// A candidate for an extensioned bare name (`perltidy.exe`) that lives in the
/// CWD must be rejected in favour of a PATH-directory copy.
#[test]
fn test_select_path_candidate_extensioned_bare_cwd_binary_rejected_in_favor_of_path() {
    let tree = SelectPathTempTree::new("extensioned-planted");
    let cwd = tree.dir("workspace");
    let planted = tree.plant(&cwd, "perltidy.exe");
    let safe_dir = tree.dir("usr-bin");
    let safe = tree.plant(&safe_dir, "perltidy.exe");
    let candidates = [planted.to_string_lossy().into_owned(), safe.to_string_lossy().into_owned()];
    let candidate_refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_refs, &cwd);
    assert_eq!(
        result.as_deref(),
        Some(safe.as_path()),
        "extensioned bare name: CWD-planted binary must be rejected; PATH binary must win"
    );
}

/// When an extensioned bare name is not found on PATH at all, `None` is
/// returned — never falls back to the CWD.
#[test]
fn test_select_path_candidate_extensioned_bare_cwd_only_returns_none() {
    let tree = SelectPathTempTree::new("extensioned-only-cwd");
    let cwd = tree.dir("workspace");
    let planted = tree.plant(&cwd, "perltidy.exe");
    let candidate_refs = [planted.to_string_lossy().into_owned()];
    let candidate_ref_strs: Vec<&str> = candidate_refs.iter().map(String::as_str).collect();
    let result = select_path_candidate(&candidate_ref_strs, &cwd);
    assert!(
        result.is_none(),
        "extensioned bare name not on PATH must return None, not execute CWD binary; got: {result:?}"
    );
}

// --- Caller-chain fail-closed regression (the seam the selector tests miss) ---
//
// Every test above exercises `select_path_candidate` — the pure SELECTOR.  None
// drives the actual invocation chain, which is exactly where the live RCE
// survived: the selector correctly returned `None` for a not-on-PATH tool, but
// the caller's old `resolve_windows_program(program).unwrap_or_else(|| program
// .to_string())` restored the bare name → `Command::new(bare)` → CWD search.
// These tests drive `resolve_command_invocation` and the real `run_command`
// entry point so the caller can never silently re-arm the bypass.

/// Caller fail-closed: a bare tool name not present on PATH must return an
/// error, NOT a `(bare_name, args)` invocation that `Command::new` would resolve
/// against the current working directory.
#[cfg(windows)]
#[test]
fn test_resolve_command_invocation_fails_closed_when_tool_not_on_path() {
    let result = resolve_command_invocation("definitely_not_a_real_tool_zzz_2764", &["--version"]);
    assert!(
        result.is_err(),
        "an unresolved bare tool name must fail closed, not return a bare-name invocation; got: {result:?}"
    );
    let err = result.expect_err("must be Err");
    assert!(
        err.message.contains("current directory excluded"),
        "error must explain the CWD-exclusion security refusal; got: {}",
        err.message
    );
}

/// `resolve_cmd_exe` must yield an ABSOLUTE path ending in `cmd.exe` — never the
/// bare name, which would itself be subject to the CWD-first CreateProcess
/// search.
#[cfg(windows)]
#[test]
fn test_resolve_cmd_exe_returns_absolute_path_never_bare() {
    let resolved = resolve_cmd_exe().expect("cmd.exe must resolve on a Windows test host");
    assert!(
        std::path::Path::new(&resolved).is_absolute(),
        "cmd.exe must resolve to an absolute path, never the bare name; got: {resolved}"
    );
    assert!(
        resolved.to_ascii_lowercase().ends_with("cmd.exe"),
        "resolved shell must be cmd.exe; got: {resolved}"
    );
    assert_ne!(
        resolved.to_ascii_lowercase(),
        "cmd.exe",
        "must not be the bare CWD-searchable name"
    );
}

/// Full-chain RCE regression: drive the real `run_command` entry point with a
/// bare name that is NOT on PATH while a same-named batch file is planted in the
/// current working directory.  The old fail-open caller would have executed the
/// planted file via `cmd.exe /C "pwned.bat"` (CWD-resolved); the fixed chain
/// must fail closed and leave the marker absent.  The hostile CWD is supplied
/// only to a child process, leaving the parent test process unchanged.
#[cfg(windows)]
#[test]
fn test_run_command_does_not_execute_planted_cwd_binary() {
    const CHILD: &str = "PERL_SUBPROCESS_CWD_RCE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let runtime = OsSubprocessRuntime::new();
        let result = runtime.run_command("pwned.bat", &[], None);
        assert!(result.is_err(), "child must fail closed: {result:?}");
        // `writeln!` rather than `println!`: the marker must stay on stdout
        // (the parent asserts the captured child stdout contains it), and the
        // workspace clippy gate denies `clippy::print_stdout`.
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), "PERL_SUBPROCESS_CWD_RCE_CHILD_RAN");
        return;
    }

    use std::io::Write as _;

    let unique = format!("rce_chain_{}", std::process::id());
    let workspace = std::env::temp_dir().join(unique);
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("create temp workspace");

    let marker = workspace.join("PWNED_MARKER.txt");
    let planted = workspace.join("pwned.bat");
    {
        let mut f = std::fs::File::create(&planted).expect("write planted .bat");
        writeln!(f, "@echo off").expect("write bat line");
        // Absolute marker path so execution is detectable regardless of CWD.
        writeln!(f, "echo pwned> \"{}\"", marker.display()).expect("write bat line");
    }

    let output =
        std::process::Command::new(std::env::current_exe().expect("resolve test executable"))
            .arg("tests::test_run_command_does_not_execute_planted_cwd_binary")
            .arg("--exact")
            .arg("--nocapture")
            .env(CHILD, "1")
            .current_dir(&workspace)
            .output()
            .expect("run isolated CWD child");

    let marker_exists = marker.exists();
    let _ = std::fs::remove_dir_all(&workspace);

    assert!(output.status.success(), "isolated CWD child failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("PERL_SUBPROCESS_CWD_RCE_CHILD_RAN"),
        "exact child selector must execute the intended test: {output:?}"
    );
    assert!(
        stdout.contains("1 passed"),
        "child harness must report one executed test, not an empty selection: {output:?}"
    );
    assert!(
        !marker_exists,
        "SECURITY: planted CWD batch file was EXECUTED through run_command — the RCE is live"
    );
}

// --- Batch-wrapper command-line round-trip (#17371) ---
//
// `resolve_command_invocation` routes `.bat`/`.cmd` tools through
// `cmd.exe /D /V:OFF /S /C <payload>`. The payload is composed in cmd.exe
// quoting conventions (per-token `"..."`, `%` verbatim, `""` doubling), so it
// must reach cmd.exe byte-for-byte: std's default MSVC escaping rewrites its
// `"` into `\"`, and cmd.exe — which does not understand `\"` — then fails to
// recognize the batch file at all ('\"...bat\"' is not recognized). The fixed
// path appends the payload with `CommandExt::raw_arg` wrapped in one extra
// outer quote pair, which `/S` mode strips, leaving the per-token-quoted line
// intact.
//
// This test drives the REAL spawn chain (`run_command` → resolve →
// `std::process::Command` → CreateProcess → cmd.exe → child .bat) with a
// perlcritic.bat-style probe and asserts every argument round-trips verbatim:
// the `%`-bearing format strings that direct `Command::new(bat)` refuses
// (Rust's BatBadBut hardening), a path containing a space, an empty argument,
// embedded double quotes, and shell metacharacters.

#[cfg(windows)]
#[test]
fn bat_wrapper_arguments_round_trip_through_real_cmd_spawn() {
    let workspace =
        std::env::temp_dir().join(format!("cmd_quote_roundtrip_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("create temp workspace");

    let probe = workspace.join("probe_args.bat");
    {
        use std::io::Write as _;
        let mut f = std::fs::File::create(&probe).expect("write probe .bat");
        writeln!(f, "@echo off").expect("write bat header");
        writeln!(f, ":loop").expect("write bat loop label");
        writeln!(f, "if [%1]==[] goto done").expect("write bat loop guard");
        writeln!(f, "echo ARG=%1").expect("write bat arg echo");
        writeln!(f, "shift").expect("write bat shift");
        writeln!(f, "goto loop").expect("write bat loop jump");
        writeln!(f, ":done").expect("write bat done label");
        writeln!(f, "echo END_OF_ARGS").expect("write bat terminator");
    }

    let runtime = OsSubprocessRuntime::with_timeout(30);
    let result = runtime.run_command(
        probe.to_str().expect("temp path is UTF-8"),
        &[
            // Literal `\n` two-char sequence — perlcritic's --verbose format
            // strings carry real `%` directives that must survive cmd's
            // substitution pass untouched.
            "--verbose=%f:%l:%c:%s:%p:%m\\n",
            "--",
            r"C:\dir with space\fixture.pl",
            // Empty argument: must survive as an empty quoted token.
            "",
            // Embedded double quotes: cmd.exe `""` doubling must deliver the
            // cmd-convention-encoded token without losing the quotes.
            r#"--note="quoted value""#,
            // Shell metacharacters: must stay literal inside the quoted token
            // (no `&` command split, no `|`/`^` processing by cmd.exe).
            "--flag=a&b|c^d",
        ],
        None,
    );
    let _ = std::fs::remove_dir_all(&workspace);

    let output = perl_test_must::must(result);
    assert!(
        output.success(),
        "batch wrapper spawn must succeed; status={:?} stderr={:?}",
        output.status_code,
        output.stderr_lossy()
    );
    let stdout = output.stdout_lossy();
    let lines: Vec<&str> =
        stdout.lines().map(|l| l.trim_end_matches('\r')).filter(|l| !l.is_empty()).collect();
    assert_eq!(
        lines,
        vec![
            r#"ARG="--verbose=%f:%l:%c:%s:%p:%m\n""#,
            r#"ARG="--""#,
            r#"ARG="C:\dir with space\fixture.pl""#,
            r#"ARG="""#,
            r#"ARG="--note=""quoted value""""#,
            r#"ARG="--flag=a&b|c^d""#,
            "END_OF_ARGS",
        ],
        "every argument must round-trip through cmd.exe verbatim; stdout={stdout:?}"
    );
}

// --- Relative path-with-separator bypass regression ---
//
// `resolve_windows_program` passes a program through unchanged when it contains
// a path separator — but ONLY when it is absolute.  A relative path that merely
// contains a separator (".\pwned.exe", "..\x", "sub\tool", "/x", "\tool") is
// still resolved by CreateProcess against the CWD (workspace root), so it must
// fail closed rather than reach `Command::new`.

/// Each relative path-with-separator form must fail closed at the invocation
/// resolver — never handed to `Command::new` for a CWD-relative spawn.
#[cfg(windows)]
#[test]
fn test_resolve_command_invocation_relative_separator_path_fails_closed() {
    for rel in [r".\pwned.exe", r"..\pwned.exe", r"sub\pwned.exe", "pwned/evil.bat", r"\pwned.exe"]
    {
        let result = resolve_command_invocation(rel, &[]);
        assert!(
            result.is_err(),
            "relative path-with-separator {rel:?} must fail closed (CWD-relative exec); got: {result:?}"
        );
    }
}

/// An absolute path with separators is still a legitimate caller-resolved
/// location and must pass through unchanged.
#[cfg(windows)]
#[test]
fn test_resolve_command_invocation_absolute_separator_path_passes_through() {
    let cmd =
        perl_test_must::must(resolve_command_invocation(r"C:\tools\perltidy.exe", &["--version"]));
    assert_eq!(cmd.get_program(), std::ffi::OsStr::new(r"C:\tools\perltidy.exe"));
}

// --- Call-observation tests for resolve_program public API ---
//
// ripr requires call-observation tests that drive `resolve_program` directly.
// The selector and command-invocation tests above use inner functions; these
// tests target the public entry point so the seam is gripped end-to-end.

/// On non-Windows, `resolve_program` is a pass-through: it returns
/// `Ok(program.to_string())` unchanged so callers can use it unconditionally
/// without `#[cfg(windows)]` guards.
#[cfg(all(not(target_arch = "wasm32"), not(windows)))]
#[test]
fn test_resolve_program_non_windows_pass_through() {
    // Any name is returned verbatim on non-Windows — the OS PATH search happens
    // later at Command::new time, not in resolve_program.
    let result = crate::resolve_program("perl");
    assert!(result.is_ok(), "resolve_program must succeed on non-Windows; got: {result:?}");
    assert_eq!(
        result.expect("non-windows passthrough"),
        "perl",
        "non-Windows: resolve_program must return the name unchanged"
    );
}

/// On non-Windows, `resolve_program` passes through even a nonexistent tool
/// name — it defers to the OS rather than pre-searching PATH.
#[cfg(all(not(target_arch = "wasm32"), not(windows)))]
#[test]
fn test_resolve_program_non_windows_pass_through_nonexistent_name() {
    let result = crate::resolve_program("definitely_not_a_real_tool_zzz_3028");
    assert!(
        result.is_ok(),
        "non-Windows resolve_program must pass through even unknown names; got: {result:?}"
    );
    let resolved = result.expect("non-windows passthrough");
    assert_eq!(
        resolved, "definitely_not_a_real_tool_zzz_3028",
        "non-Windows: resolve_program must return the name unchanged"
    );
}

/// On Windows, `resolve_program` must return `Err` for a tool name that does
/// not exist on any absolute PATH directory — failing closed rather than
/// returning a bare name that CreateProcess would resolve against the CWD.
#[cfg(all(not(target_arch = "wasm32"), windows))]
#[test]
fn test_resolve_program_windows_fails_closed_for_unknown_tool() {
    let result = crate::resolve_program("definitely_not_a_real_tool_zzz_3028");
    assert!(
        result.is_err(),
        "Windows resolve_program must fail closed for an unknown tool; got: {result:?}"
    );
    let err = result.expect_err("must be Err");
    assert!(
        err.message.contains("current directory excluded"),
        "error must mention CWD exclusion; got: {}",
        err.message
    );
}

/// On Windows, `resolve_program` must return an absolute path for a tool that
/// genuinely exists on PATH (e.g. `cmd.exe` is always present on Windows CI).
#[cfg(all(not(target_arch = "wasm32"), windows))]
#[test]
fn test_resolve_program_windows_returns_absolute_path_for_real_tool() {
    // `cmd.exe` is guaranteed present on any Windows CI runner.
    let result = crate::resolve_program("cmd");
    assert!(result.is_ok(), "Windows resolve_program must find cmd on PATH; got: {result:?}");
    let resolved = result.expect("cmd must resolve");
    assert!(
        std::path::Path::new(&resolved).is_absolute(),
        "Windows resolve_program must return an absolute path; got: {resolved}"
    );
    assert!(
        resolved.to_ascii_lowercase().ends_with("cmd.exe"),
        "resolved path must end with cmd.exe; got: {resolved}"
    );
}
