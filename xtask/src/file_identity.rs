//! Kernel-level file identity helpers shared across xtask targets.
//!
//! Hard-link-accurate identity is not available from stable `std` on Windows
//! (`windows_by_handle` metadata APIs remain unstable), so the one primitive
//! here reads it through the already-vendored `winapi` dependency instead.

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

/// The collision-resistant identity returned by Windows `FileIdInfo`.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsFileIdentity {
    volume_serial_number: u64,
    file_id: [u8; 16],
}

/// Read the kernel-level identity of an existing file on Windows.
///
/// The identity contains the volume serial number and the complete 128-bit
/// file identifier returned by `GetFileInformationByHandleEx`. An unsupported
/// filesystem, unavailable API, or incomplete identifier is reported as an
/// error so callers fail closed instead of treating an unknown identity as a
/// safe mismatch.
///
/// Returns `Ok(None)` only when `path` does not exist; other failures are
/// reported as errors.
#[cfg(windows)]
pub fn windows_file_identity(path: &Path) -> Result<Option<WindowsFileIdentity>> {
    use std::mem::size_of;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use winapi::um::fileapi::FILE_ID_INFO;
    use winapi::um::minwinbase::FileIdInfo;
    use winapi::um::winbase::{FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandleEx};
    use winapi::um::winnt::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, HANDLE};

    let display_path = path.display().to_string();
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .wrap_err_with(|| format!("reading file identity metadata {display_path}"));
        }
    }

    let file = match std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
    {
        Ok(file) => file,
        // `symlink_metadata` above proved that the path itself existed. A
        // subsequent NotFound therefore means that the target disappeared or
        // that this is a dangling symlink, so the identity is unknown and the
        // caller must fail closed instead of treating it as an absent source.
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("opening file identity {display_path}"));
        }
    };

    // SAFETY: `file` owns a valid Windows handle for the duration of this
    // call, and the zeroed information struct is a plain FFI out-parameter.
    let mut information: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    let handle = file.as_raw_handle() as HANDLE;
    let result = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            &mut information as *mut FILE_ID_INFO as *mut _,
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error())
            .wrap_err_with(|| format!("reading Windows FileIdInfo identity {display_path}"));
    }

    let file_id = information.FileId.Identifier;
    if information.VolumeSerialNumber == 0 || file_id == [0; 16] {
        return Err(color_eyre::eyre::eyre!(
            "Windows FileIdInfo identity is unsupported or incomplete for {display_path}"
        ));
    }

    Ok(Some(WindowsFileIdentity { volume_serial_number: information.VolumeSerialNumber, file_id }))
}

/// Reject receipt paths that would overwrite or create a protected input.
/// Check before creating output directories. An absent file still has a name,
/// including when it is reached through a symlinked parent.
///
/// # Errors
///
/// Returns an error if an identity cannot be established, an output is not a
/// regular file, or the output path aliases any input.
pub fn ensure_distinct_output(out: &Path, protected: &[&Path]) -> Result<()> {
    let (output, out_suffix) = resolved_path(out)?;
    let output_exists = out_suffix.is_empty();
    for &source in protected {
        let (input, in_suffix) = resolved_path(source).wrap_err_with(|| {
            format!("inspecting protected evidence source {}", source.display())
        })?;
        let input_exists = in_suffix.is_empty();
        // Creating the receipt or its parent must not supply an absent input
        // or turn an absent input directory into a regular file.
        if (output_exists && input_exists && output == input)
            || (!output_exists
                && !input_exists
                && (output == input || same_file_identity(&output, &input)?)
                && missing_paths_overlap(&output, &out_suffix, &in_suffix)?)
        {
            bail!(
                "receipt output {} aliases protected evidence source {}",
                out.display(),
                source.display()
            );
        }
        if output_exists && input_exists && same_file_identity(out, source)? {
            bail!(
                "receipt output {} is a hard-link alias of protected evidence source {}",
                out.display(),
                source.display()
            );
        }
    }
    if output_exists && !fs::symlink_metadata(out)?.file_type().is_file() {
        bail!("receipt output {} must be a regular file and must not be a symlink", out.display());
    }
    Ok(())
}

// Canonicalize the deepest existing ancestor. A dangling symlink is an
// existing path with unknown identity and must not be treated as absent.
fn resolved_path(path: &Path) -> Result<(PathBuf, Vec<OsString>)> {
    if path.as_os_str().is_empty() {
        bail!("evidence path must not be empty");
    }
    let absolute = std::path::absolute(path)?;
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                suffix.push(
                    ancestor
                        .file_name()
                        .ok_or_else(|| eyre!("invalid path {}", path.display()))?
                        .to_owned(),
                );
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| eyre!("missing parent of {}", path.display()))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let canonical = fs::canonicalize(ancestor)
        .wrap_err_with(|| format!("canonicalizing {}", ancestor.display()))?;
    suffix.reverse();
    Ok((canonical, suffix))
}

// Neither missing name has an inode. Ask the destination filesystem how it
// compares different spellings, including Unicode case and normalization.
// Never probe at either protected path. Ambiguous or failed probes propagate.
fn missing_paths_overlap(parent: &Path, output: &[OsString], input: &[OsString]) -> Result<bool> {
    for (left, right) in output.iter().zip(input) {
        if left == right {
            continue;
        }
        // A Windows drive prefix must never redirect a join out of the probe.
        for name in [left, right] {
            if Path::new(name).file_name() != Some(name.as_os_str()) {
                bail!("ambiguous evidence path component {name:?}");
            }
        }
        let probe = tempfile::tempdir_in(parent)?;
        fs::create_dir(probe.path().join(left))?;
        let aliases = probe.path().join(right).try_exists()?;
        probe.close()?;
        if !aliases {
            return Ok(false);
        }
    }
    // All common components match. Equal paths and either prefix are unsafe.
    Ok(true)
}

#[cfg(unix)]
fn same_file_identity(output: &Path, source: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    // Deliberate proceed-with-evidence: an absent source cannot be hard-link
    // aliased at this instant, so treating it as distinct is proven by direct
    // observation rather than assumed; every other metadata failure propagates
    // and blocks the run. The caller resolves absence before this comparison.
    let output = fs::metadata(output)
        .wrap_err_with(|| format!("reading receipt output metadata {}", output.display()))?;
    let source = match fs::metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).wrap_err_with(|| {
                format!("reading protected evidence metadata {}", source.display())
            });
        }
    };
    Ok(output.dev() == source.dev() && output.ino() == source.ino())
}

/// Decide whether two existing paths denote the same underlying Windows file.
///
/// Fail closed: when either kernel identity cannot be established, the output
/// guard refuses to classify the pair as distinct, because proceeding toward an
/// overwrite without identity proof could clobber protected evidence through an
/// unproven alias. Callers resolve absence first (a nonexistent source cannot
/// be aliased at that instant); this comparison only accepts proven answers.
#[cfg(windows)]
fn same_file_identity(output: &Path, source: &Path) -> Result<bool> {
    let output_identity = windows_file_identity(output)
        .wrap_err_with(|| format!("reading receipt output identity {}", output.display()))?;
    let source_identity = windows_file_identity(source).wrap_err_with(|| {
        format!("reading protected evidence source identity {}", source.display())
    })?;
    let (Some(output_identity), Some(source_identity)) = (output_identity, source_identity) else {
        bail!(
            "receipt cannot prove {} is distinct from protected evidence source {}; \
             Windows file identity is unavailable",
            output.display(),
            source.display()
        );
    };
    Ok(output_identity == source_identity)
}

#[cfg(not(any(unix, windows)))]
fn same_file_identity(_output: &Path, _source: &Path) -> Result<bool> {
    // Canonical path equality above covers direct paths and symlink aliases on every platform.
    // Stable hard-link identities are not exposed by the standard library on this platform.
    Ok(false)
}

#[cfg(all(test, windows))]
mod tests {
    use super::windows_file_identity;
    use color_eyre::eyre::{Result, bail};
    use std::fs;

    #[test]
    fn missing_file_identity_is_none() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let missing = directory.path().join("missing.pl");

        if windows_file_identity(&missing)?.is_some() {
            bail!("missing file unexpectedly had a Windows identity: {}", missing.display());
        }

        Ok(())
    }

    #[test]
    fn identity_uses_std_extended_length_path_handling_and_distinguishes_files() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut nested = directory.path().to_path_buf();
        while nested.to_string_lossy().chars().count() <= 260 {
            nested.push("long-path-segment-012345678901234567890123456789");
        }
        fs::create_dir_all(&nested)?;
        let file = nested.join("fixture.pl");
        let alias = nested.join("fixture-alias.pl");
        let distinct = nested.join("distinct.pl");
        fs::write(&file, b"1;\n")?;
        fs::write(&distinct, b"2;\n")?;
        fs::hard_link(&file, &alias)?;

        let path_length = file.to_string_lossy().chars().count();
        if path_length <= 260 {
            bail!("test path did not exceed MAX_PATH: {path_length}");
        }
        let file_identity = windows_file_identity(&file)?
            .ok_or_else(|| color_eyre::eyre::eyre!("fixture had no Windows identity"))?;
        let alias_identity = windows_file_identity(&alias)?
            .ok_or_else(|| color_eyre::eyre::eyre!("hard-link alias had no Windows identity"))?;
        let distinct_identity = windows_file_identity(&distinct)?
            .ok_or_else(|| color_eyre::eyre::eyre!("distinct file had no Windows identity"))?;

        if file_identity != alias_identity {
            bail!("hard-link alias did not preserve Windows file identity");
        }
        if file_identity == distinct_identity {
            bail!("distinct files unexpectedly shared Windows file identity");
        }

        Ok(())
    }
}
