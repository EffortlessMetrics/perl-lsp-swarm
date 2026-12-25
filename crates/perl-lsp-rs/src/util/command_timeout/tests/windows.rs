//! Short command fixtures should measure pipe handling, not PowerShell startup.

use std::os::windows::process::CommandExt;
use std::process::Command;

fn output_command(script: &'static str) -> Command {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut cmd = Command::new(std::path::PathBuf::from(root).join(r"System32\cmd.exe"));
    // Only fixed test literals reach raw_arg. /S strips the outer quotes,
    // leaving the prompt quotes intact. /D disables user AutoRun commands.
    cmd.args(["/D", "/Q", "/A", "/E:ON", "/V:OFF", "/S", "/C"]).raw_arg(script);
    cmd
}

// Unlike echo, set /p writes its prompt without CRLF. The empty input
// returns a nonzero status, so explicitly finish the command successfully.
pub(super) fn fast_command() -> Command {
    output_command(r#""<nul set /p "=hello" & exit /b 0""#)
}

pub(super) fn stderr_command() -> Command {
    output_command(r#""1>&2 <nul set /p "=diagnostic" & exit /b 0""#)
}
