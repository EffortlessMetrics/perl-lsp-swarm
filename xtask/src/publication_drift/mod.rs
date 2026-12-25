mod authority;
mod classify;
mod model;
mod path;

#[cfg(test)]
mod authorization_tests;
#[cfg(test)]
mod schema_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

use authority::load_authority;
use clap::Parser;
use classify::classify;
use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use model::{Observation, Receipt, Verdict};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

#[derive(Debug, Parser)]
#[command(about = "Classify an exact-SHA publication drift observation")]
struct Args {
    /// Comparison observation JSON.
    #[arg(long)]
    input: PathBuf,

    /// Repository root used to resolve the authority manifest's repository-relative path.
    #[arg(long, default_value = ".")]
    repo_root: PathBuf,

    /// Receipt JSON written even when the verdict blocks promotion.
    #[arg(long, default_value = "target/receipts/publication-drift.json")]
    out: PathBuf,
}

pub fn run_from_env() -> Result<()> {
    color_eyre::install()?;
    let args = Args::parse();
    run_with_paths(args.input, args.repo_root, args.out)
}

pub fn run_with_paths(input: PathBuf, repo_root: PathBuf, out: PathBuf) -> Result<()> {
    let observation = load_observation(&input)?;
    let authority_path =
        observation.manifest.as_ref().map(|manifest| repo_root.join(&manifest.path));
    ensure_safe_output(&out, &input, authority_path.as_deref())?;
    prepare_output_parent(&out)?;

    let authority = load_authority(&repo_root, observation.manifest.as_ref());
    let receipt = classify(observation, authority);
    write_receipt(&out, &receipt)?;

    match receipt.verdict {
        Verdict::Clean => {
            let stdout = std::io::stdout();
            let mut handle = stdout.lock();
            writeln!(
                handle,
                "publication-drift: clean comparison {} -> {} at version {}",
                receipt.swarm.sha,
                receipt.public.sha,
                receipt.comparison_version.as_deref().unwrap_or("not-proven")
            )?;
            Ok(())
        }
        Verdict::Drift => bail!("publication-drift: product drift detected; see {}", out.display()),
        Verdict::NotProven => {
            bail!("publication-drift: comparison not proven; see {}", out.display())
        }
    }
}

fn load_observation(path: &Path) -> Result<Observation> {
    let raw = fs::read_to_string(path)
        .wrap_err_with(|| format!("reading publication drift observation {}", path.display()))?;
    serde_json::from_str(&raw)
        .wrap_err_with(|| format!("parsing publication drift observation {}", path.display()))
}

fn prepare_output_parent(path: &Path) -> Result<()> {
    let parent =
        path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .wrap_err_with(|| format!("creating publication drift output {}", parent.display()))
}

fn ensure_safe_output(out: &Path, input: &Path, authority: Option<&Path>) -> Result<()> {
    match authority {
        Some(authority) => crate::file_identity::ensure_distinct_output(out, &[input, authority]),
        None => crate::file_identity::ensure_distinct_output(out, &[input]),
    }
}

fn write_receipt(path: &Path, receipt: &Receipt) -> Result<()> {
    let parent =
        path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let raw = serde_json::to_string_pretty(receipt).wrap_err("serializing drift receipt")?;
    let mut temporary = NamedTempFile::new_in(parent).wrap_err_with(|| {
        format!("creating atomic publication drift receipt in {}", parent.display())
    })?;
    temporary.write_all(format!("{raw}\n").as_bytes()).wrap_err_with(|| {
        format!("writing temporary publication drift receipt for {}", path.display())
    })?;
    temporary.as_file_mut().sync_all().wrap_err_with(|| {
        format!("syncing temporary publication drift receipt for {}", path.display())
    })?;
    temporary.persist(path).map_err(|error| {
        eyre!("atomically persisting publication drift receipt {}: {}", path.display(), error.error)
    })?;
    Ok(())
}

#[cfg(test)]
mod output_tests {
    use super::ensure_safe_output;
    use color_eyre::eyre::{Result, bail};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn receipt_creation_never_materializes_a_missing_authority_path() -> Result<()> {
        let temp = TempDir::new()?;
        let input = temp.path().join("observation.json");
        fs::write(&input, super::test_support::CLEAN)?;
        let missing = temp.path().join("fixtures/publication_drift/publication_manifest.v1.json");
        for out in [missing.join("receipt.json"), temp.path().join("fixtures")] {
            let result = super::run_with_paths(input.clone(), temp.path().into(), out);
            if !result.is_err_and(|error| error.to_string().contains("protected evidence source"))
                || temp.path().join("fixtures").exists()
            {
                bail!("unsafe receipt path altered a missing authority path");
            }
        }
        Ok(())
    }

    #[test]
    fn output_cannot_equal_the_observation() -> Result<()> {
        let temp = TempDir::new()?;
        let input = temp.path().join("observation.json");
        fs::write(&input, "{}")?;
        expect_rejection(&input, &input, None, "aliases protected evidence source")
    }

    #[cfg(windows)]
    #[test]
    fn dangling_protected_source_rejects_before_publication_write() -> Result<()> {
        use perl_tdd_support::try_create_file_symlink;

        // Typed skip when the Windows session lacks the symlink privilege
        // (os error 1314): the environment gap is not a product defect. With
        // the privilege present the test runs in full below.
        if perl_tdd_support::symlink_test_decision().skip_visibly() {
            return Ok(());
        }

        let temp = TempDir::new()?;
        let out = temp.path().join("receipt.json");
        let input = temp.path().join("observation.json");
        let dangling = temp.path().join("dangling-source.json");
        let missing_target = temp.path().join("missing-target.json");
        let original = b"existing receipt\n";
        fs::write(&out, original)?;
        fs::write(&input, "{}")?;
        if try_create_file_symlink(&missing_target, &dangling)?.is_none() {
            // Unprivileged Windows session: the typed skip is the honest
            // outcome; junction/copy fixtures cannot prove reparse rejection.
            return Ok(());
        }

        let error = ensure_safe_output(&out, &input, Some(&dangling))
            .expect_err("dangling protected source must fail closed");
        let message = format!("{error:#}");
        if !message.contains("protected evidence source")
            || !message.contains("dangling-source.json")
        {
            bail!("unexpected dangling-source error: {message}");
        }
        if fs::read(&out)? != original {
            bail!("publication output changed after rejecting dangling protected source");
        }

        Ok(())
    }

    #[test]
    fn absent_protected_source_does_not_block_a_regular_output() -> Result<()> {
        let temp = TempDir::new()?;
        let input = temp.path().join("observation.json");
        let authority = temp.path().join("authority.json");
        let out = temp.path().join("receipt.json");
        fs::write(&input, "{}")?;
        fs::write(&out, "{}")?;
        ensure_safe_output(&out, &input, Some(&authority))
    }

    #[cfg(unix)]
    #[test]
    fn output_symlink_cannot_alias_the_observation() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new()?;
        let input = temp.path().join("observation.json");
        let out = temp.path().join("receipt.json");
        fs::write(&input, "{}")?;
        symlink(&input, &out)?;
        expect_rejection(&out, &input, None, "aliases protected evidence source")
    }

    #[cfg(unix)]
    #[test]
    fn output_hard_link_cannot_alias_the_authority() -> Result<()> {
        let temp = TempDir::new()?;
        let input = temp.path().join("observation.json");
        let authority = temp.path().join("authority.json");
        let out = temp.path().join("receipt.json");
        fs::write(&input, "{}")?;
        fs::write(&authority, "{}")?;
        fs::hard_link(&authority, &out)?;
        expect_rejection(&out, &input, Some(&authority), "hard-link alias")
    }

    #[cfg(windows)]
    #[test]
    fn output_hard_link_cannot_alias_the_authority() -> Result<()> {
        let temp = TempDir::new()?;
        let input = temp.path().join("observation.json");
        let authority = temp.path().join("authority.json");
        let out = temp.path().join("receipt.json");
        fs::write(&input, "{}")?;
        fs::write(&authority, "{}")?;
        fs::hard_link(&authority, &out)?;
        expect_rejection(&out, &input, Some(&authority), "hard-link alias")
    }

    fn expect_rejection(
        out: &std::path::Path,
        input: &std::path::Path,
        authority: Option<&std::path::Path>,
        expected: &str,
    ) -> Result<()> {
        let error = match ensure_safe_output(out, input, authority) {
            Ok(()) => bail!("unsafe output alias should be rejected"),
            Err(error) => error,
        };
        if !format!("{error:#}").contains(expected) {
            bail!("unexpected output safety error: {error:#}");
        }
        Ok(())
    }
}
