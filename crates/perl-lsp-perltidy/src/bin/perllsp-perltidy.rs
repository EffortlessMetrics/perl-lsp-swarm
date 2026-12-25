//! Standalone native perltidy helper: formats Perl source from stdin to
//! stdout using the native engine, as a separate build artifact so the
//! size-capped perllsp binary does not link the formatting engine.
//!
//! Usage: `perllsp-perltidy < input.pl > output.pl`
//! Exit codes: 0 = formatted (or already formatted), 1 = read/write error,
//! 2 = formatting refused or not proven (unchanged source on stdout).

#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.

use perl_lsp_perltidy::FormatConfig;
use perl_lsp_perltidy::native::{FormatContext, FormatDisposition, NativeFormatter};
use std::io::{Read, Write};

fn main() -> std::process::ExitCode {
    let mut source = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut source) {
        let _ = writeln!(std::io::stderr(), "perllsp-perltidy: failed to read stdin: {error}");
        return std::process::ExitCode::from(1);
    }
    let typed = NativeFormatter::new().format_document_typed(
        &source,
        &FormatConfig::default(),
        &FormatContext::default(),
    );
    let result = typed.result;
    for diagnostic in &result.diagnostics {
        let _ = writeln!(std::io::stderr(), "perllsp-perltidy: {}", diagnostic.message);
    }
    if std::io::stdout().write_all(result.formatted.as_bytes()).is_err() {
        return std::process::ExitCode::from(1);
    }
    match typed.outcome.disposition {
        FormatDisposition::Applied | FormatDisposition::NoChange => std::process::ExitCode::SUCCESS,
        FormatDisposition::Refused | FormatDisposition::FailedOrNotProven => {
            std::process::ExitCode::from(2)
        }
    }
}
