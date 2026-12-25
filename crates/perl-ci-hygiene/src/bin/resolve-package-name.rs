//! Product-independent Cargo package-name resolver.
//!
//! This binary intentionally lives in `perl-ci-hygiene` rather than `xtask`
//! so hooks and other compiler-light control-plane callers do not select the
//! parser/LSP product graph merely to map a crate directory to its Cargo
//! package identity.

#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.

use std::io::Write;

use clap::Parser;
use color_eyre::eyre::{Context, Result};

#[derive(Debug, Parser)]
#[command(
    name = "resolve-package-name",
    about = "Resolve a workspace crate directory to its Cargo package name"
)]
struct Args {
    /// Workspace-relative crate directory, for example `crates/perl-lsp-rs`.
    #[arg(value_name = "CRATE_DIR")]
    crate_dir: String,
}

fn main() -> Result<()> {
    color_eyre::install()?;
    let args = Args::parse();
    let root = std::env::current_dir().context("failed to read the current workspace root")?;
    let name =
        perl_ci_hygiene::package_resolver::resolve_single_package_name(&root, &args.crate_dir)?;
    // Write through a locked handle instead of `println!`: the workspace denies
    // `clippy::print_stdout`, and a closed reader (a hook piping into `head`)
    // becomes a reported error rather than a panic.
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{name}").context("failed to write the resolved package name")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_exactly_one_crate_directory() -> Result<()> {
        let args = Args::try_parse_from(["resolve-package-name", "crates/perl-token"])?;
        assert_eq!(args.crate_dir, "crates/perl-token");
        assert!(Args::try_parse_from(["resolve-package-name"]).is_err());
        assert!(Args::try_parse_from(["resolve-package-name", "a", "b"]).is_err());
        Ok(())
    }
}
