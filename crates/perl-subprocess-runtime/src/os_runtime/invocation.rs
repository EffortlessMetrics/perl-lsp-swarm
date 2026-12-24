#[cfg(windows)]
use super::windows::{resolve_cmd_exe, resolve_windows_program, windows_requires_cmd_shell};
use crate::SubprocessError;
use std::process::Command;

/// Names cmd.exe expands on the `/C` command line even when they are absent
/// from the parent environment, so the environment lookup cannot see them
/// (#17437). Every name except `COMSPEC` was probed against real cmd.exe (see
/// the issue and the reviews on #18571 and #19016); `COMSPEC` is listed from
/// cmd.exe's documented behaviour of defining it when absent, not from a probe.
///
/// - Documented dynamic variables (command extensions are on by default; we
///   never pass `/E:OFF`): `CD`, `DATE`, `TIME`, `RANDOM`, `ERRORLEVEL`,
///   `CMDEXTVERSION`, `CMDCMDLINE`, `HIGHESTNUMANODENUMBER`.
/// - Undocumented pseudo-variables that cmd.exe never exports to the
///   environment block: `__CD__`, `__APPDIR__`.
/// - Variables cmd.exe defines itself when the parent has none, as when an
///   editor launches the language server directly: `PROMPT` (`$P$G`),
///   `PATHEXT` and `COMSPEC`.
///
/// Names that begin with `=` (`%=C:%`, `%=ExitCode%`) are handled by a prefix
/// rule in [`is_cmd_defined`], because the per-drive set is open-ended and
/// `std::env::var_os` cannot look such names up.
#[cfg(any(windows, test))]
const CMD_SUPPLIED_VARIABLES: &[&str] = &[
    "CD",
    "DATE",
    "TIME",
    "RANDOM",
    "ERRORLEVEL",
    "CMDEXTVERSION",
    "CMDCMDLINE",
    "HIGHESTNUMANODENUMBER",
    "__CD__",
    "__APPDIR__",
    "PROMPT",
    "PATHEXT",
    "COMSPEC",
];

/// Whether cmd.exe would treat `name` as defined for `%NAME%` command-line expansion.
///
/// `env_lookup` mirrors `std::env::var_os(name).is_some()` at the production call
/// site. Names cmd.exe supplies itself ([`CMD_SUPPLIED_VARIABLES`], compared
/// case-insensitively) and any name beginning with `=` are accepted in addition,
/// so the guard fails closed on them (#17437).
#[cfg(any(windows, test))]
fn is_cmd_defined(name: &str, env_lookup: impl Fn(&str) -> bool) -> bool {
    name.starts_with('=')
        || env_lookup(name)
        || CMD_SUPPLIED_VARIABLES.iter().any(|supplied| supplied.eq_ignore_ascii_case(name))
}

/// Whether cmd.exe would substitute some `%NAME%` span in `arg` on the `/C`
/// line, given `env_lookup` for the parent environment.
///
/// This is the exact predicate the production guard in
/// [`resolve_command_invocation`] applies, so the cross-platform tests below
/// exercise the shipped composition rather than a test-local copy.
#[cfg(any(windows, test))]
fn cmd_would_expand(arg: &str, env_lookup: impl Fn(&str) -> bool) -> bool {
    super::cmd_quote::windows_has_expandable_percent_ref(arg, |name| {
        is_cmd_defined(name, &env_lookup)
    })
}

/// The per-token-quoted `/C` command line for `tokens` (program first).
#[cfg(any(windows, test))]
fn cmd_command_line(tokens: &[&str]) -> String {
    tokens
        .iter()
        .map(|token| super::cmd_quote::windows_quote_for_cmd(token))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The text the guard refuses, if any: the first token that cmd.exe would
/// expand, or else the assembled `command_line`.
///
/// The assembled line is checked as well because cmd.exe's `%` pass ignores
/// quotes, so a span can pair across tokens: `x%TEMP:` and `=%` are each
/// harmless, but `"x%TEMP:" "=%"` is a replacement-form span on `TEMP`.
#[cfg(any(windows, test))]
fn cmd_percent_refusal(
    tokens: &[&str],
    command_line: &str,
    env_lookup: impl Fn(&str) -> bool,
) -> Option<String> {
    tokens
        .iter()
        .find(|token| cmd_would_expand(token, &env_lookup))
        .map(|token| format!("{token:?}"))
        .or_else(|| {
            cmd_would_expand(command_line, &env_lookup)
                .then(|| format!("the assembled command line {command_line:?}"))
        })
}

/// Resolve `(program, args)` into a spawnable [`Command`], failing closed on
/// Windows when the program cannot be resolved to a safe absolute path.
///
/// # Security: never fall back to the bare program name
///
/// On Windows, `Command::new(bare_name)` triggers CreateProcess's CWD-first
/// executable search, so a binary planted in the LSP workspace root would run in
/// preference to the real tool (binary-planting RCE — #2764).  The selector
/// `resolve_windows_program` already searches only absolute PATH directories and
/// excludes the CWD, returning `None` when nothing safe is found.  The hole this
/// closes is the *caller's* old `unwrap_or_else(|| program.to_string())`, which
/// restored the bare name on that `None` and re-armed the exact RCE the selector
/// had just prevented.  We now propagate an error instead — the tool is reported
/// missing rather than risking execution of a planted binary.  The same rule
/// applies to the `cmd.exe` used for `.bat`/`.cmd` wrappers (see
/// [`resolve_cmd_exe`]): it is resolved to an absolute path or refused.
///
/// # Windows `.bat`/`.cmd` wrappers: the `/C` payload must escape std's quoting
///
/// Batch wrappers are launched as `cmd.exe /D /V:OFF /S /C <payload>` where
/// `<payload>` is composed in *cmd.exe* quoting conventions
/// ([`windows_quote_for_cmd`](super::cmd_quote::windows_quote_for_cmd):
/// per-token `"…"`, `""` doubling, `%` verbatim).
/// It is therefore appended with `CommandExt::raw_arg` — std's default MSVC
/// escaping would rewrite the payload's `"` into `\"`, which cmd.exe does not
/// understand, and after `/S` quote-stripping the program token became
/// `\"C:\…\tool.bat\"` → "is not recognized" (#17371).  The payload is wrapped
/// in one extra outer quote pair because `/S` mode strips the first character
/// (a `"`) and the last quote on the line, leaving exactly the per-token-quoted
/// command line cmd.exe must execute.  This is verified end-to-end by
/// `bat_wrapper_arguments_round_trip_through_real_cmd_spawn` in `crate::tests`.
///
/// `%` has no command-line escape in cmd.exe: a `%NAME%` span naming a defined
/// environment variable, or a name cmd.exe supplies itself, would be silently
/// substituted before the child sees it, so such arguments are refused (fail
/// closed) rather than corrupted.
pub(crate) fn resolve_command_invocation(
    program: &str,
    args: &[&str],
) -> Result<Command, SubprocessError> {
    #[cfg(windows)]
    {
        let resolved_program = resolve_windows_program(program).ok_or_else(|| {
            SubprocessError::new(format!(
                "command not found in any absolute PATH directory \
                 (current directory excluded for security): {program}"
            ))
        })?;
        if windows_requires_cmd_shell(&resolved_program) {
            let cmd_exe = resolve_cmd_exe().ok_or_else(|| {
                SubprocessError::new(format!(
                    "cmd.exe not found via %SystemRoot%\\System32 or %ComSpec%; \
                     refusing to execute batch wrapper via a CWD-searchable bare \
                     name: {resolved_program}"
                ))
            })?;
            // cmd.exe expands a `%NAME%` span on the /C line when NAME is defined
            // in the environment or is a name cmd.exe supplies itself, and `%`
            // has no command-line escape. Pass such arguments through and the tool
            // silently receives the substituted text — fail closed, naming the
            // offending argument, or the assembled line when a span pairs across
            // tokens (#17371, #17437).
            let tokens: Vec<&str> =
                std::iter::once(resolved_program.as_str()).chain(args.iter().copied()).collect();
            let command_line = cmd_command_line(&tokens);
            if let Some(refused) =
                cmd_percent_refusal(&tokens, &command_line, |name| std::env::var_os(name).is_some())
            {
                return Err(SubprocessError::new(format!(
                    "argument contains a %...% reference that cmd.exe would substitute, \
                     and % has no command-line escape: {refused}"
                )));
            }
            // /D    - disable AutoRun registry commands.
            // /V:OFF  disable delayed expansion so that !VAR! patterns in
            //       arguments are not expanded even when the caller's
            //       environment has delayed expansion enabled.
            // /S    - strip the first character of the /C payload (a `"`) and
            //       the last quote on the line.  The payload therefore carries
            //       one extra outer quote pair around the per-token-quoted
            //       command line, and must be appended with `raw_arg` so the
            //       inner quotes reach cmd.exe unescaped (#17371).
            let mut cmd = Command::new(&cmd_exe);
            cmd.args(["/D", "/V:OFF", "/S", "/C"]);
            use std::os::windows::process::CommandExt as _;
            cmd.raw_arg(format!("\"{command_line}\""));
            // The absolute cmd.exe path — never the bare "cmd.exe", which would
            // itself be subject to the CWD-first CreateProcess search.
            return Ok(cmd);
        }
        let mut cmd = Command::new(&resolved_program);
        cmd.args(args);
        Ok(cmd)
    }
    #[cfg(not(windows))]
    {
        // Non-Windows: CreateProcess CWD-search semantics do not apply; the OS
        // resolves `program` via PATH (or as an explicit path) without a
        // CWD-first lookup, so pass through unchanged.
        let mut cmd = Command::new(program);
        cmd.args(args);
        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CMD_SUPPLIED_VARIABLES, cmd_command_line, cmd_percent_refusal, cmd_would_expand,
        is_cmd_defined,
    };

    /// An empty parent environment: the case of an editor that launches the
    /// language server directly, so cmd.exe is the only source of these names.
    fn no_env(_name: &str) -> bool {
        false
    }

    #[test]
    fn is_cmd_defined_accepts_environment_via_lookup() {
        let env = ["MY_TOOL", "other"];
        let lookup = |name: &str| env.iter().any(|e| e.eq_ignore_ascii_case(name));
        assert!(is_cmd_defined("MY_TOOL", lookup));
        assert!(is_cmd_defined("my_tool", lookup));
        assert!(!is_cmd_defined("NOT_SET", lookup));
    }

    /// Every name cmd.exe supplies itself is refused with no environment entry,
    /// in upper, lower and mixed case, bare and in the `:~` substring and `:a=b`
    /// replacement forms (#17437).
    #[test]
    fn guard_refuses_every_cmd_supplied_name_without_env_entry() {
        let names = [
            "CD",
            "DATE",
            "TIME",
            "RANDOM",
            "ERRORLEVEL",
            "CMDEXTVERSION",
            "CMDCMDLINE",
            "HIGHESTNUMANODENUMBER",
            "__CD__",
            "__APPDIR__",
            "PROMPT",
            "PATHEXT",
            "COMSPEC",
        ];
        assert_eq!(
            names.len(),
            CMD_SUPPLIED_VARIABLES.len(),
            "this test must name every entry of CMD_SUPPLIED_VARIABLES"
        );
        for name in names {
            let lower = name.to_ascii_lowercase();
            let mixed: String = name
                .chars()
                .enumerate()
                .map(|(i, c)| if i % 2 == 0 { c } else { c.to_ascii_lowercase() })
                .collect();
            for spelling in [name.to_string(), lower, mixed] {
                for arg in [
                    format!("--label=%{spelling}%"),
                    format!("--label=%{spelling}:~0,3%"),
                    format!("--label=%{spelling}:a=b%"),
                ] {
                    assert!(
                        cmd_would_expand(&arg, no_env),
                        "{arg:?} must fail closed: cmd.exe expands {name} with no env entry"
                    );
                }
            }
        }
    }

    /// `%=C:%` (per-drive current directory) and `%=ExitCode%` expand in cmd.exe
    /// and cannot be looked up with `std::env::var_os`, so any `=`-prefixed
    /// name is refused (#17437).
    #[test]
    fn guard_refuses_equals_prefixed_names() {
        for arg in ["--drive=%=C:%", "--drive=%=d:%", "--code=%=ExitCode%", "%=ExitCodeAscii%"] {
            assert!(cmd_would_expand(arg, no_env), "{arg:?} must fail closed");
        }
    }

    /// Text that names nothing cmd.exe would expand still passes: perlcritic's
    /// `--verbose` format directives and an unpaired `%`.
    #[test]
    fn guard_allows_undefined_and_unpaired_percent_text() {
        for arg in [
            "--verbose=%f:%l:%c:%s:%p:%m\\n",
            "--label=%NOT_A_CMD_NAME%",
            "100%",
            "--label=%CDX%",
            "--label=%PROMPTS%",
        ] {
            assert!(!cmd_would_expand(arg, no_env), "{arg:?} must pass the guard");
        }
    }

    /// The environment branch still applies through the production predicate.
    #[test]
    fn guard_refuses_names_defined_in_the_environment() {
        let lookup = |name: &str| name.eq_ignore_ascii_case("TEMP");
        assert!(cmd_would_expand(r"--out=%TEMP%\x", lookup));
        assert!(cmd_would_expand(r"--out=%temp%\x", lookup));
        assert!(!cmd_would_expand(r"--out=%TEMP%\x", no_env));
    }

    /// The production refusal names the first offending token.
    #[test]
    fn refusal_names_the_offending_token() {
        let tokens = [r"C:\tools\wrapper.bat", "--ok", "--label=%__CD__%"];
        let line = cmd_command_line(&tokens);
        assert_eq!(
            cmd_percent_refusal(&tokens, &line, no_env),
            Some("\"--label=%__CD__%\"".to_string())
        );
    }

    /// cmd.exe's `%` pass ignores quotes, so two tokens that are each harmless
    /// can pair into a replacement-form span on a defined name.
    #[test]
    fn refusal_catches_spans_that_pair_across_tokens() {
        let lookup = |name: &str| name.eq_ignore_ascii_case("TEMP");
        let tokens = [r"C:\tools\wrapper.bat", "x%TEMP:", "=%"];
        let line = cmd_command_line(&tokens);
        assert!(tokens.iter().all(|token| !cmd_would_expand(token, lookup)));
        let refused = cmd_percent_refusal(&tokens, &line, lookup);
        assert!(
            refused.as_deref().is_some_and(|text| text.starts_with("the assembled command line")),
            "cross-token span must be refused; got {refused:?}"
        );
    }

    /// A perlcritic invocation with a format string and a file path passes.
    #[test]
    fn refusal_allows_perlcritic_format_with_other_tokens() {
        let tokens = [
            r"C:\Strawberry\perl\bin\perlcritic.bat",
            "--verbose=%f:%l:%c:%s:%p:%m\\n",
            r"C:\work\lib\Foo.pm",
        ];
        let line = cmd_command_line(&tokens);
        assert_eq!(cmd_percent_refusal(&tokens, &line, no_env), None);
    }
}
