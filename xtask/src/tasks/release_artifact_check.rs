//! Validate that produced release archives ship the binaries downstream DAP
//! consumers depend on (notably `perl-dap` alongside `perllsp`).
//!
//! The release workflow (`.github/workflows/release.yml`) builds and packages
//! both binaries, but nothing proves that contract holds for a given `dist/`
//! before the release is published. This check closes that gap: it reads the
//! contract from `docs/reference/downstream-dap-integrations.json` and verifies
//! every archive against it.
//!
//! Archive layout produced by `release.yml` (mirrored by the fixtures):
//! each `perllsp-<version>-<triple>{.tar.gz,.zip}` unpacks to a
//! `perllsp-<version>-<triple>/` directory containing the LSP and DAP binaries,
//! a per-archive `SHA256SUMS.txt`, and the license/readme files. A consolidated
//! top-level `SHA256SUMS` lists every archive by basename.

use color_eyre::eyre::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::utils::project_root;

const DEFAULT_CONTRACT_REL: &str = "docs/reference/downstream-dap-integrations.json";

/// CLI configuration for `cargo xtask release artifact-check`.
pub struct Config {
    /// Directory holding the release archives and consolidated `SHA256SUMS`.
    pub dist: PathBuf,
    /// Optional override for the contract JSON (defaults to the in-repo file).
    pub contract: Option<PathBuf>,
    /// If set, every archive name must contain this version string.
    pub version: Option<String>,
    /// Permit a `dist/` that does not cover every contract target triple.
    pub allow_partial: bool,
}

#[derive(Debug, Deserialize)]
struct Contract {
    archive_name_pattern: String,
    consolidated_checksums_file: String,
    platforms: BTreeMap<String, PlatformSpec>,
    targets: Vec<TargetSpec>,
}

#[derive(Debug, Deserialize)]
struct PlatformSpec {
    required_binaries: Vec<String>,
    ext: String,
    require_executable_bit: bool,
}

#[derive(Debug, Deserialize)]
struct TargetSpec {
    triple: String,
    platform: String,
}

/// A single file entry inside an archive (directories are filtered out).
#[derive(Debug, Clone)]
struct ArchiveEntry {
    /// Final path component, e.g. `perl-dap` from `perllsp-1.2.3-.../perl-dap`.
    base_name: String,
    /// Normalized (forward-slash) path within the archive, e.g.
    /// `perllsp-1.2.3-x86_64-unknown-linux-gnu/perl-dap`. Used by the
    /// native-stack negative check to match nested module payloads such as
    /// `.../Perl/LanguageServer.pm`.
    path: String,
    /// Unix permission bits (0 when the archive does not record them, e.g. zip
    /// produced on Windows).
    mode: u32,
}

#[derive(Debug, PartialEq, Eq)]
struct Violation {
    location: String,
    message: String,
}

pub fn run(cfg: Config) -> Result<()> {
    let root = project_root()?;
    let contract_path = cfg.contract.clone().unwrap_or_else(|| root.join(DEFAULT_CONTRACT_REL));
    let contract = load_contract(&contract_path)?;

    let violations =
        validate_dist(&cfg.dist, &contract, cfg.version.as_deref(), cfg.allow_partial)?;

    if violations.is_empty() {
        println!(
            "Release artifact check passed: every archive in {} ships the required binaries.",
            cfg.dist.display()
        );
        return Ok(());
    }

    eprintln!("RELEASE ARTIFACT VIOLATIONS:");
    eprintln!("{}", "=".repeat(60));
    for v in &violations {
        eprintln!("  {}: {}", v.location, v.message);
    }
    eprintln!("{}", "=".repeat(60));
    bail!("release artifact check failed with {} violation(s)", violations.len())
}

fn load_contract(path: &Path) -> Result<Contract> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading DAP integration contract {}", path.display()))?;
    let contract: Contract = serde_json::from_str(&text)
        .with_context(|| format!("parsing DAP integration contract {}", path.display()))?;
    Ok(contract)
}

/// Validate every archive in `dist` against `contract`. Returns the list of
/// violations (empty == pass). Returns `Err` only when validation cannot run
/// at all (missing `dist`, unreadable archive).
fn validate_dist(
    dist: &Path,
    contract: &Contract,
    expected_version: Option<&str>,
    allow_partial: bool,
) -> Result<Vec<Violation>> {
    if !dist.is_dir() {
        bail!("dist directory does not exist: {}", dist.display());
    }

    let mut violations = Vec::new();

    // Known extensions, longest first, so `.tar.gz` wins over a hypothetical `.gz`.
    let mut exts: Vec<&str> = contract.platforms.values().map(|p| p.ext.as_str()).collect();
    exts.sort_by_key(|e| std::cmp::Reverse(e.len()));
    exts.dedup();

    let triples: Vec<&str> = contract.targets.iter().map(|t| t.triple.as_str()).collect();
    // Single source of truth: the archive prefix comes from the contract's
    // declared `archive_name_pattern`, not a hardcoded literal.
    let prefix = archive_name_prefix(&contract.archive_name_pattern);

    // Collect the archives present in dist, tracked by triple.
    let mut seen_triples: BTreeSet<String> = BTreeSet::new();
    let mut archive_basenames: Vec<String> = Vec::new();

    let entries =
        fs::read_dir(dist).with_context(|| format!("reading dist directory {}", dist.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading entry in {}", dist.display()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((triple, ext, version)) = parse_archive_name(file_name, prefix, &triples, &exts)
        else {
            // A file that looks like one of our release archives (the contract's
            // declared prefix + a known archive extension) but does not map to a
            // declared target triple is a contract gap: a new release target was
            // added to release.yml without updating the contract. Fail closed
            // rather than letting an unvalidated, un-checksummed archive ship.
            if file_name.starts_with(prefix) && exts.iter().any(|e| file_name.ends_with(e)) {
                violations.push(Violation {
                    location: file_name.to_string(),
                    message:
                        "archive name does not match any target triple declared in the contract"
                            .to_string(),
                });
            }
            continue;
        };
        archive_basenames.push(file_name.to_string());

        if let Some(expected) = expected_version
            && version != expected
        {
            violations.push(Violation {
                location: file_name.to_string(),
                message: format!(
                    "archive version `{version}` does not match expected release version `{expected}`"
                ),
            });
        }

        let Some(platform) = platform_for_triple(contract, &triple) else {
            violations.push(Violation {
                location: file_name.to_string(),
                message: format!("triple `{triple}` is not declared in the contract"),
            });
            continue;
        };
        let Some(spec) = contract.platforms.get(platform) else {
            violations.push(Violation {
                location: file_name.to_string(),
                message: format!("platform `{platform}` is not declared in the contract"),
            });
            continue;
        };

        if ext != spec.ext {
            violations.push(Violation {
                location: file_name.to_string(),
                message: format!(
                    "archive extension `{ext}` does not match expected `{}` for {platform}",
                    spec.ext
                ),
            });
        }

        let archive_entries = if platform == "windows" && ext == ".zip" {
            let member = format!("perllsp-{version}-{triple}/perllsp.exe");
            read_zip_entries(&path, Some((&member, &mut violations)))
        } else {
            read_archive_entries(&path, &ext)
        }
        .with_context(|| format!("reading archive {}", path.display()))?;
        check_required_binaries(file_name, &archive_entries, spec, &mut violations);
        check_no_external_tooling(file_name, &archive_entries, &mut violations);

        seen_triples.insert(triple);
    }

    // Completeness: every contract target should have an archive.
    if !allow_partial {
        for target in &contract.targets {
            if !seen_triples.contains(&target.triple) {
                let pattern = contract
                    .archive_name_pattern
                    .replace("{version}", expected_version.unwrap_or("<version>"))
                    .replace("{triple}", &target.triple)
                    .replace(
                        "{ext}",
                        contract
                            .platforms
                            .get(&target.platform)
                            .map(|p| p.ext.as_str())
                            .unwrap_or(""),
                    );
                violations.push(Violation {
                    location: dist.display().to_string(),
                    message: format!(
                        "no archive found for target `{}` (expected `{pattern}`)",
                        target.triple
                    ),
                });
            }
        }
    }

    if archive_basenames.is_empty() {
        violations.push(Violation {
            location: dist.display().to_string(),
            message: "no release archives found (expected perllsp-<version>-<triple>.{tar.gz,zip})"
                .to_string(),
        });
        return Ok(violations);
    }

    // Consolidated checksums: every archive must be listed (and, when the
    // digest is present, it must match the file on disk).
    check_consolidated_checksums(dist, contract, &archive_basenames, &mut violations)?;

    Ok(violations)
}

/// Parse `perllsp-<version>-<triple><ext>` into `(triple, ext, version)`.
/// Returns `None` for files that are not release archives.
/// The literal prefix of `archive_name_pattern` — everything before the first
/// `{...}` placeholder (e.g. `perllsp-` from `perllsp-{version}-{triple}{ext}`).
/// Derived from the contract so the validator stays single-source-of-truth.
fn archive_name_prefix(pattern: &str) -> &str {
    match pattern.find('{') {
        Some(idx) => &pattern[..idx],
        None => pattern,
    }
}

fn parse_archive_name(
    file_name: &str,
    prefix: &str,
    triples: &[&str],
    exts: &[&str],
) -> Option<(String, String, String)> {
    let ext = exts.iter().copied().find(|e| file_name.ends_with(*e))?;
    let core = file_name.strip_suffix(ext)?;
    let rest = core.strip_prefix(prefix)?; // "<version>-<triple>"

    // Triples contain hyphens, so match the longest known triple suffix that is
    // preceded by a `-`.
    let mut best: Option<&str> = None;
    for triple in triples {
        if let Some(version_part) = rest.strip_suffix(triple)
            && version_part.ends_with('-')
            && best.is_none_or(|b| triple.len() > b.len())
        {
            best = Some(triple);
        }
    }
    let triple = best?;
    let version = rest.strip_suffix(triple)?.strip_suffix('-')?;
    if version.is_empty() {
        return None;
    }
    Some((triple.to_string(), ext.to_string(), version.to_string()))
}

fn platform_for_triple<'a>(contract: &'a Contract, triple: &str) -> Option<&'a str> {
    contract.targets.iter().find(|t| t.triple == triple).map(|t| t.platform.as_str())
}

fn check_required_binaries(
    location: &str,
    entries: &[ArchiveEntry],
    spec: &PlatformSpec,
    violations: &mut Vec<Violation>,
) {
    for required in &spec.required_binaries {
        let matches: Vec<&ArchiveEntry> =
            entries.iter().filter(|e| &e.base_name == required).collect();
        if matches.is_empty() {
            violations.push(Violation {
                location: location.to_string(),
                message: format!("missing required binary `{required}`"),
            });
            continue;
        }
        if spec.require_executable_bit && !matches.iter().any(|e| e.mode & 0o111 != 0) {
            violations.push(Violation {
                location: location.to_string(),
                message: format!("binary `{required}` is present but not marked executable"),
            });
        }
    }
}

/// Executable payloads (matched by final component, with or without a Windows
/// executable suffix) that must never be bundled in a native-stack release
/// archive.
const FORBIDDEN_EXTERNAL_BINARIES: &[&str] = &["perltidy", "perlcritic", "cover"];

/// Windows executable/launcher suffixes stripped before matching a payload's
/// final component against [`FORBIDDEN_EXTERNAL_BINARIES`]. `.bat`/`.cmd`
/// wrappers are as executable as `.exe`, so `perltidy.bat` must be flagged the
/// same as `perltidy.exe`. Matched case-insensitively (archives may store
/// `PERLTIDY.EXE`).
const WINDOWS_EXECUTABLE_SUFFIXES: &[&str] = &[".exe", ".bat", ".cmd"];

/// Strip a single trailing Windows executable suffix from `base_name`,
/// case-insensitively, returning the bare stem. Returns `base_name` unchanged
/// when no known suffix matches (e.g. a bare Unix `perltidy`).
fn strip_windows_executable_suffix(base_name: &str) -> &str {
    let lower = base_name.to_ascii_lowercase();
    for suffix in WINDOWS_EXECUTABLE_SUFFIXES {
        if lower.ends_with(suffix) {
            return &base_name[..base_name.len() - suffix.len()];
        }
    }
    base_name
}

/// Path markers for legacy conformance / external-tool module payloads that
/// must never appear anywhere inside a native-stack release archive.
/// Matched case-insensitively so a Windows ZIP cannot hide `devel/cover.pm`.
const FORBIDDEN_EXTERNAL_PATH_MARKERS: &[&str] = &[
    "Perl/LanguageServer",
    "Perl::LanguageServer",
    "Devel/TSPerlDAP",
    "TSPerlDAP.pm",
    "Devel/Cover.pm",
    "Devel/Cover/",
    "Devel::Cover",
];

/// Native-stack policy: release archives ship the native binaries only. They
/// must NOT bundle external Perl tooling (`perltidy`, `perlcritic`, `cover`) or
/// legacy conformance payloads (`Perl::LanguageServer`, `Devel::TSPerlDAP`,
/// `Devel::Cover`). Their mere presence would reintroduce the "install external
/// tools" product story the native stack exists to remove. This is the negative
/// half of the contract; `check_required_binaries` is the positive half.
fn check_no_external_tooling(
    location: &str,
    entries: &[ArchiveEntry],
    violations: &mut Vec<Violation>,
) {
    for entry in entries {
        let stem = strip_windows_executable_suffix(&entry.base_name).to_ascii_lowercase();
        if FORBIDDEN_EXTERNAL_BINARIES.contains(&stem.as_str()) {
            violations.push(Violation {
                location: location.to_string(),
                message: format!(
                    "external conformance tool unexpectedly present in release archive: {}",
                    entry.path
                ),
            });
            continue;
        }
        let path_lower = entry.path.to_ascii_lowercase();
        if let Some(marker) = FORBIDDEN_EXTERNAL_PATH_MARKERS
            .iter()
            .find(|m| path_lower.contains(&m.to_ascii_lowercase()))
        {
            violations.push(Violation {
                location: location.to_string(),
                message: format!(
                    "external conformance tool unexpectedly present in release archive: {} (matched `{marker}`)",
                    entry.path
                ),
            });
        }
    }
}

fn check_consolidated_checksums(
    dist: &Path,
    contract: &Contract,
    archive_basenames: &[String],
    violations: &mut Vec<Violation>,
) -> Result<()> {
    let checksums_path = dist.join(&contract.consolidated_checksums_file);
    if !checksums_path.is_file() {
        violations.push(Violation {
            location: dist.display().to_string(),
            message: format!("consolidated `{}` is missing", contract.consolidated_checksums_file),
        });
        return Ok(());
    }

    let text = fs::read_to_string(&checksums_path)
        .with_context(|| format!("reading {}", checksums_path.display()))?;
    let listed = parse_checksums(&text);

    for name in archive_basenames {
        match listed.get(name) {
            None => violations.push(Violation {
                location: contract.consolidated_checksums_file.clone(),
                message: format!("archive `{name}` is not listed in the consolidated checksums"),
            }),
            Some(expected_digest) => {
                let actual =
                    sha256_hex(&dist.join(name)).with_context(|| format!("hashing {name}"))?;
                if !expected_digest.eq_ignore_ascii_case(&actual) {
                    violations.push(Violation {
                        location: contract.consolidated_checksums_file.clone(),
                        message: format!(
                            "checksum mismatch for `{name}` (listed {expected_digest}, actual {actual})"
                        ),
                    });
                }
            }
        }
    }
    Ok(())
}

/// Parse `sha256sum`-style lines (`<hex>  <name>`) into a name -> digest map.
fn parse_checksums(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(digest) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        // Drop the binary-mode `*` marker and any leading `./`.
        let name = name.trim().trim_start_matches('*').trim_start_matches("./");
        map.insert(name.to_string(), digest.to_string());
    }
    map
}

fn sha256_hex(path: &Path) -> Result<String> {
    let mut file =
        File::open(path).with_context(|| format!("opening {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from_digit(u32::from(b >> 4), 16).unwrap_or('0'));
        s.push(char::from_digit(u32::from(b & 0x0f), 16).unwrap_or('0'));
    }
    s
}

fn read_archive_entries(path: &Path, ext: &str) -> Result<Vec<ArchiveEntry>> {
    if ext.ends_with(".zip") { read_zip_entries(path, None) } else { read_tar_gz_entries(path) }
}

fn read_tar_gz_entries(path: &Path) -> Result<Vec<ArchiveEntry>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut out = Vec::new();
    for entry in archive.entries().context("iterating tar entries")? {
        let entry = entry.context("reading tar entry")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let mode = entry.header().mode().unwrap_or(0);
        let path_in_tar = entry.path().context("decoding tar entry path")?;
        // Derive both fields from the same slash-normalized path so a tar member
        // stored with backslashes (`pkg\bin\perltidy`) cannot yield a `base_name`
        // that bypasses the native-stack negative check.
        let full_path = path_in_tar.to_string_lossy().replace('\\', "/");
        if let Some(base_name) =
            full_path.rsplit('/').next().filter(|base| !base.is_empty()).map(str::to_string)
        {
            out.push(ArchiveEntry { base_name, path: full_path, mode });
        }
    }
    Ok(out)
}

/// Read a ZIP central directory and return its file entries. Only the central
/// directory is parsed (entry names + external attributes); file data is never
/// decompressed. ZIP64 archives are not supported (release archives are small).
fn read_zip_entries(
    path: &Path,
    required: Option<(&str, &mut Vec<Violation>)>,
) -> Result<Vec<ArchiveEntry>> {
    let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];

    // Locate the End Of Central Directory record by scanning backwards.
    if data.len() < 22 {
        bail!("file too small to be a zip archive: {}", path.display());
    }
    let max_back = data.len().saturating_sub(22);
    let mut eocd: Option<usize> = None;
    for i in (0..=max_back).rev() {
        if data.get(i..i + 4) == Some(&EOCD_SIG[..]) {
            eocd = Some(i);
            break;
        }
    }
    let Some(eocd) = eocd else {
        bail!("zip End Of Central Directory record not found: {}", path.display());
    };

    let total_entries = read_u16(&data, eocd + 10)?;
    let cd_offset = read_u32(&data, eocd + 16)? as usize;

    let mut out = Vec::new();
    let required_name = required.as_ref().map(|(name, _)| name.as_bytes());
    let mut matching_attrs = Vec::new();
    let mut parsed = 0;
    let mut pos = cd_offset;
    for _ in 0..total_entries {
        // All offsets use checked arithmetic and `.get()` slicing so a malformed
        // or hostile central directory can never overflow `usize` (even on 32-bit
        // targets) into an out-of-bounds slice — it breaks the loop instead of
        // panicking. read_u16/read_u32 are likewise `.get()`-based.
        let Some(header_end) = pos.checked_add(46) else {
            break;
        };
        if data.get(pos..pos + 4) != Some(&CD_SIG[..]) {
            break;
        }
        let external_attrs = read_u32(&data, pos + 38)?;
        let name_len = read_u16(&data, pos + 28)? as usize;
        let extra_len = read_u16(&data, pos + 30)? as usize;
        let comment_len = read_u16(&data, pos + 32)? as usize;
        let name_start = header_end;
        let Some(name_end) = name_start.checked_add(name_len) else {
            break;
        };
        let Some(raw_name) = data.get(name_start..name_end) else {
            break;
        };
        // Keep literal member names and duplicate rows distinct for the Windows selector.
        if Some(raw_name) == required_name {
            matching_attrs.push(external_attrs);
        }
        let normalized = String::from_utf8_lossy(raw_name).replace('\\', "/");
        // Directory entries end in `/`.
        if !normalized.ends_with('/') {
            let base = normalized.rsplit('/').next().unwrap_or(&normalized).to_string();
            let mode = (external_attrs >> 16) & 0xffff;
            out.push(ArchiveEntry { base_name: base, path: normalized, mode });
        }
        let Some(next_pos) =
            name_end.checked_add(extra_len).and_then(|n| n.checked_add(comment_len))
        else {
            break;
        };
        pos = next_pos;
        parsed += 1;
    }

    if let Some((member, violations)) = required {
        if parsed != total_entries || pos > eocd || data[pos..eocd].starts_with(&CD_SIG) {
            bail!("cannot verify `{member}`: inconsistent ZIP central directory");
        }
        let problem = match matching_attrs.as_slice() {
            [] => Some("missing required Windows server member"),
            [attrs] if attrs & 0x10 != 0 || !matches!((attrs >> 16) & 0o170000, 0 | 0o100000) => {
                Some("expected a regular file for Windows server member")
            }
            [_] => None,
            _ => Some("duplicate Windows server member"),
        };
        if let Some(problem) = problem {
            violations.push(Violation {
                location: path.display().to_string(),
                message: format!("{problem} `{member}`"),
            });
        }
    }
    Ok(out)
}

fn read_u16(data: &[u8], at: usize) -> Result<u16> {
    match at.checked_add(2).and_then(|end| data.get(at..end)) {
        Some([a, b]) => Ok(u16::from_le_bytes([*a, *b])),
        _ => bail!("zip: truncated u16 field at offset {at}"),
    }
}

fn read_u32(data: &[u8], at: usize) -> Result<u32> {
    match at.checked_add(4).and_then(|end| data.get(at..end)) {
        Some([a, b, c, d]) => Ok(u32::from_le_bytes([*a, *b, *c, *d])),
        _ => bail!("zip: truncated u32 field at offset {at}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_contract() -> Result<Contract> {
        let json = r#"{
            "archive_name_pattern": "perllsp-{version}-{triple}{ext}",
            "consolidated_checksums_file": "SHA256SUMS",
            "platforms": {
                "unix": { "required_binaries": ["perllsp", "perl-dap"], "ext": ".tar.gz", "require_executable_bit": true },
                "windows": { "required_binaries": ["perllsp.exe", "perl-dap.exe"], "ext": ".zip", "require_executable_bit": false }
            },
            "targets": [
                { "triple": "x86_64-unknown-linux-gnu", "platform": "unix" },
                { "triple": "x86_64-pc-windows-msvc", "platform": "windows" }
            ]
        }"#;
        Ok(serde_json::from_str(json)?)
    }

    fn fixtures_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/release-artifacts")
    }

    // The integration-only code paths (validate_dist, the archive readers,
    // checksum verification, run, load_contract) are also exercised here as
    // in-process unit tests so they are captured by the `--bin xtask` coverage
    // run (the CLI integration tests run as a separate binary that the coverage
    // command does not instrument).

    #[test]
    fn load_contract_reads_repo_contract() -> Result<()> {
        let root = project_root()?;
        let contract = load_contract(&root.join(DEFAULT_CONTRACT_REL))?;
        assert!(!contract.targets.is_empty());
        assert!(contract.platforms.contains_key("unix"));
        Ok(())
    }

    #[test]
    fn read_tar_gz_entries_lists_binaries_with_exec_bit() -> Result<()> {
        let tar = fixtures_root().join("good/perllsp-9.9.9-x86_64-unknown-linux-gnu.tar.gz");
        let entries = read_archive_entries(&tar, ".tar.gz")?;
        assert!(entries.iter().any(|e| e.base_name == "perllsp"));
        let dap = entries.iter().find(|e| e.base_name == "perl-dap");
        assert!(dap.is_some_and(|e| e.mode & 0o111 != 0), "perl-dap should carry the exec bit");
        Ok(())
    }

    #[test]
    fn read_zip_entries_lists_windows_binaries() -> Result<()> {
        let zip = fixtures_root().join("good/perllsp-9.9.9-x86_64-pc-windows-msvc.zip");
        let entries = read_archive_entries(&zip, ".zip")?;
        assert!(entries.iter().any(|e| e.base_name == "perllsp.exe"));
        assert!(entries.iter().any(|e| e.base_name == "perl-dap.exe"));
        Ok(())
    }

    #[test]
    fn validate_dist_passes_on_good_fixture() -> Result<()> {
        let contract = test_contract()?;
        let violations =
            validate_dist(&fixtures_root().join("good"), &contract, Some("9.9.9"), true)?;
        assert!(violations.is_empty(), "good fixture should be clean: {violations:?}");
        Ok(())
    }

    #[test]
    fn validate_dist_flags_missing_required_binary() -> Result<()> {
        let contract = test_contract()?;
        let violations =
            validate_dist(&fixtures_root().join("bad-missing-dap"), &contract, None, true)?;
        assert!(violations.iter().any(|v| v.message.contains("perl-dap")));
        Ok(())
    }

    #[test]
    fn validate_dist_flags_checksum_mismatch() -> Result<()> {
        let contract = test_contract()?;
        let violations =
            validate_dist(&fixtures_root().join("bad-checksum"), &contract, None, true)?;
        assert!(violations.iter().any(|v| v.message.contains("checksum mismatch")));
        Ok(())
    }

    #[test]
    fn validate_dist_flags_version_mismatch() -> Result<()> {
        let contract = test_contract()?;
        let violations =
            validate_dist(&fixtures_root().join("good"), &contract, Some("0.0.0"), true)?;
        assert!(violations.iter().any(|v| v.message.contains("does not match expected")));
        Ok(())
    }

    #[test]
    fn validate_dist_requires_all_targets_without_allow_partial() -> Result<()> {
        // The good fixture covers only 2 of the contract's targets; with
        // completeness enforced (allow_partial = false) the missing ones fail.
        let contract = test_contract()?;
        let violations =
            validate_dist(&fixtures_root().join("good"), &contract, Some("9.9.9"), true)?;
        assert!(violations.is_empty());
        // bad-checksum has only the linux archive, so windows-msvc is missing.
        let strict = validate_dist(&fixtures_root().join("bad-checksum"), &contract, None, false)?;
        assert!(strict.iter().any(|v| v.message.contains("no archive found for target")));
        Ok(())
    }

    #[test]
    fn validate_dist_flags_undeclared_archive() -> Result<()> {
        // A contract that knows the .zip extension (so the file "looks like" a
        // release archive) but does not declare the windows triple must flag the
        // good fixture's windows zip as undeclared.
        let json = r#"{
            "archive_name_pattern": "perllsp-{version}-{triple}{ext}",
            "consolidated_checksums_file": "SHA256SUMS",
            "platforms": {
                "unix": { "required_binaries": ["perllsp", "perl-dap"], "ext": ".tar.gz", "require_executable_bit": true },
                "windows": { "required_binaries": ["perllsp.exe", "perl-dap.exe"], "ext": ".zip", "require_executable_bit": false }
            },
            "targets": [
                { "triple": "x86_64-unknown-linux-gnu", "platform": "unix" }
            ]
        }"#;
        let contract: Contract = serde_json::from_str(json)?;
        let violations = validate_dist(&fixtures_root().join("good"), &contract, None, true)?;
        assert!(
            violations.iter().any(|v| v.message.contains("does not match any target triple")),
            "undeclared windows zip should be flagged: {violations:?}"
        );
        Ok(())
    }

    #[test]
    fn run_succeeds_on_good_fixture() -> Result<()> {
        // `contract: None` resolves the in-repo contract via project_root().
        run(Config {
            dist: fixtures_root().join("good"),
            contract: None,
            version: None,
            allow_partial: true,
        })
    }

    #[test]
    fn run_fails_on_missing_dap() {
        let result = run(Config {
            dist: fixtures_root().join("bad-missing-dap"),
            contract: None,
            version: None,
            allow_partial: true,
        });
        assert!(result.is_err(), "missing perl-dap must make `run` bail");
    }

    #[test]
    fn run_errors_on_missing_dist() {
        let result = run(Config {
            dist: fixtures_root().join("does-not-exist"),
            contract: None,
            version: None,
            allow_partial: true,
        });
        assert!(result.is_err(), "a nonexistent dist must error");
    }

    // --- Defensive / error-branch coverage (tempdir-constructed dists) ---

    fn good_linux_tar() -> PathBuf {
        fixtures_root().join("good/perllsp-9.9.9-x86_64-unknown-linux-gnu.tar.gz")
    }

    fn good_windows_zip() -> PathBuf {
        fixtures_root().join("good/perllsp-9.9.9-x86_64-pc-windows-msvc.zip")
    }

    #[test]
    fn read_zip_entries_rejects_non_zip() {
        // A gzip stream has no ZIP End-Of-Central-Directory record.
        assert!(read_archive_entries(&good_linux_tar(), ".zip").is_err());
    }

    #[test]
    fn read_zip_entries_rejects_tiny_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("tiny.zip");
        fs::write(&p, b"PK")?;
        assert!(read_archive_entries(&p, ".zip").is_err());
        Ok(())
    }

    #[test]
    fn read_tar_gz_entries_rejects_non_gzip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("bad.tar.gz");
        fs::write(&p, b"this is not a gzip stream")?;
        assert!(read_archive_entries(&p, ".tar.gz").is_err());
        Ok(())
    }

    #[test]
    fn validate_dist_flags_missing_checksums_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::copy(
            good_linux_tar(),
            dir.path().join("perllsp-9.9.9-x86_64-unknown-linux-gnu.tar.gz"),
        )?;
        let contract = test_contract()?;
        let violations = validate_dist(dir.path(), &contract, None, true)?;
        assert!(violations.iter().any(|v| v.message.contains("is missing")));
        Ok(())
    }

    #[test]
    fn validate_dist_flags_archive_not_in_checksums() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::copy(
            good_linux_tar(),
            dir.path().join("perllsp-9.9.9-x86_64-unknown-linux-gnu.tar.gz"),
        )?;
        fs::write(dir.path().join("SHA256SUMS"), "deadbeef  some-other-file.tar.gz\n")?;
        let contract = test_contract()?;
        let violations = validate_dist(dir.path(), &contract, None, true)?;
        assert!(violations.iter().any(|v| v.message.contains("not listed")));
        Ok(())
    }

    #[test]
    fn validate_dist_flags_no_archives() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("README.txt"), b"nothing here")?;
        let contract = test_contract()?;
        let violations = validate_dist(dir.path(), &contract, None, true)?;
        assert!(violations.iter().any(|v| v.message.contains("no release archives found")));
        Ok(())
    }

    #[test]
    fn validate_dist_flags_extension_mismatch() -> Result<()> {
        // A .zip named for the unix (linux-gnu) triple: the name parses (known
        // triple + known .zip ext) but the unix platform declares .tar.gz.
        let dir = tempfile::tempdir()?;
        fs::copy(
            good_windows_zip(),
            dir.path().join("perllsp-9.9.9-x86_64-unknown-linux-gnu.zip"),
        )?;
        let contract = test_contract()?;
        let violations = validate_dist(dir.path(), &contract, None, true)?;
        assert!(violations.iter().any(|v| v.message.contains("extension")));
        Ok(())
    }

    #[test]
    fn validate_dist_flags_target_platform_without_spec() -> Result<()> {
        // A target referencing a platform that is not in `platforms` exercises
        // the defensive "platform is not declared" branch.
        let json = r#"{
            "archive_name_pattern": "perllsp-{version}-{triple}{ext}",
            "consolidated_checksums_file": "SHA256SUMS",
            "platforms": {
                "unix": { "required_binaries": ["perllsp"], "ext": ".tar.gz", "require_executable_bit": false }
            },
            "targets": [
                { "triple": "x86_64-unknown-linux-gnu", "platform": "ghost" }
            ]
        }"#;
        let contract: Contract = serde_json::from_str(json)?;
        let violations = validate_dist(&fixtures_root().join("good"), &contract, None, true)?;
        assert!(
            violations.iter().any(|v| v.message.contains("platform `ghost` is not declared")),
            "expected platform-not-declared violation: {violations:?}"
        );
        Ok(())
    }

    #[test]
    fn archive_name_prefix_strips_at_first_placeholder() {
        assert_eq!(archive_name_prefix("perllsp-{version}-{triple}{ext}"), "perllsp-");
        assert_eq!(archive_name_prefix("foo-bar-{version}{ext}"), "foo-bar-");
        assert_eq!(archive_name_prefix("noplaceholders"), "noplaceholders");
    }

    #[test]
    fn parses_unix_archive_name() {
        let triples = ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"];
        let exts = [".tar.gz", ".zip"];
        let parsed = parse_archive_name(
            "perllsp-0.16.0-x86_64-unknown-linux-gnu.tar.gz",
            "perllsp-",
            &triples,
            &exts,
        );
        assert_eq!(
            parsed,
            Some((
                "x86_64-unknown-linux-gnu".to_string(),
                ".tar.gz".to_string(),
                "0.16.0".to_string()
            ))
        );
    }

    #[test]
    fn parses_windows_zip_name() {
        let triples = ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"];
        let exts = [".tar.gz", ".zip"];
        let parsed = parse_archive_name(
            "perllsp-1.2.3-x86_64-pc-windows-msvc.zip",
            "perllsp-",
            &triples,
            &exts,
        );
        assert_eq!(
            parsed,
            Some(("x86_64-pc-windows-msvc".to_string(), ".zip".to_string(), "1.2.3".to_string()))
        );
    }

    #[test]
    fn ignores_non_archive_files() {
        let triples = ["x86_64-unknown-linux-gnu"];
        let exts = [".tar.gz", ".zip"];
        assert_eq!(parse_archive_name("SHA256SUMS", "perllsp-", &triples, &exts), None);
        assert_eq!(parse_archive_name("README.md", "perllsp-", &triples, &exts), None);
        assert_eq!(
            parse_archive_name("perllsp-0.1.0-unknown-triple.tar.gz", "perllsp-", &triples, &exts),
            None
        );
    }

    #[test]
    fn missing_dap_binary_is_a_violation() {
        let spec = PlatformSpec {
            required_binaries: vec!["perllsp".to_string(), "perl-dap".to_string()],
            ext: ".tar.gz".to_string(),
            require_executable_bit: true,
        };
        let entries = vec![ArchiveEntry {
            base_name: "perllsp".to_string(),
            path: "pkg/perllsp".to_string(),
            mode: 0o755,
        }];
        let mut violations = Vec::new();
        check_required_binaries("ok.tar.gz", &entries, &spec, &mut violations);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].message.contains("perl-dap"));
    }

    #[test]
    fn non_executable_unix_binary_is_a_violation() {
        let spec = PlatformSpec {
            required_binaries: vec!["perl-dap".to_string()],
            ext: ".tar.gz".to_string(),
            require_executable_bit: true,
        };
        let entries = vec![ArchiveEntry {
            base_name: "perl-dap".to_string(),
            path: "pkg/perl-dap".to_string(),
            mode: 0o644,
        }];
        let mut violations = Vec::new();
        check_required_binaries("ok.tar.gz", &entries, &spec, &mut violations);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].message.contains("not marked executable"));
    }

    #[test]
    fn windows_binary_does_not_require_exec_bit() {
        let spec = PlatformSpec {
            required_binaries: vec!["perl-dap.exe".to_string()],
            ext: ".zip".to_string(),
            require_executable_bit: false,
        };
        let entries = vec![ArchiveEntry {
            base_name: "perl-dap.exe".to_string(),
            path: "pkg/perl-dap.exe".to_string(),
            mode: 0,
        }];
        let mut violations = Vec::new();
        check_required_binaries("ok.zip", &entries, &spec, &mut violations);
        assert!(violations.is_empty());
    }

    // --- Native-stack negative check: no bundled external tooling ---

    fn entry(base: &str, path: &str, mode: u32) -> ArchiveEntry {
        ArchiveEntry { base_name: base.to_string(), path: path.to_string(), mode }
    }

    #[test]
    fn external_perltidy_binary_is_flagged() {
        let entries = vec![
            entry("perllsp", "pkg/perllsp", 0o755),
            entry("perl-dap", "pkg/perl-dap", 0o755),
            entry("perltidy", "pkg/perltidy", 0o755),
        ];
        let mut violations = Vec::new();
        check_no_external_tooling("pkg.tar.gz", &entries, &mut violations);
        assert_eq!(violations.len(), 1, "only perltidy should be flagged: {violations:?}");
        assert!(violations[0].message.contains("perltidy"));
    }

    #[test]
    fn external_cover_binary_and_devel_cover_module_are_flagged() {
        let entries = vec![
            entry("cover", "pkg/bin/cover", 0o755),
            entry("Cover.pm", "pkg/lib/Devel/Cover.pm", 0o644),
            entry("DB.pm", "pkg/lib/Devel/Cover/DB.pm", 0o644),
        ];
        let mut violations = Vec::new();
        check_no_external_tooling("pkg.tar.gz", &entries, &mut violations);
        assert!(violations.iter().any(|v| v.message.contains("cover")));
        assert!(violations.iter().any(|v| v.message.contains("Devel/Cover.pm")));
        assert!(violations.iter().any(|v| v.message.contains("Devel/Cover/")));
        assert_eq!(violations.len(), 3, "each Devel::Cover payload flagged once: {violations:?}");
    }

    #[test]
    fn cover_exe_is_flagged_but_incidental_cover_names_are_not() {
        let mut exe_violations = Vec::new();
        check_no_external_tooling(
            "pkg.zip",
            &[entry("cover.exe", "pkg/cover.exe", 0)],
            &mut exe_violations,
        );
        assert_eq!(exe_violations.len(), 1, "`cover.exe` must be flagged: {exe_violations:?}");
        assert!(exe_violations[0].message.contains("cover.exe"));

        // Exact stem `cover` is the payload; nearby names must not become
        // deny-list substrings (same rule as `pls` / `my-pls-wrapper`).
        let entries = vec![
            entry("recover", "pkg/recover", 0o755),
            entry("cover.txt", "pkg/docs/cover.txt", 0o644),
            entry("CoveredNotes.md", "pkg/docs/Devel/CoveredNotes.md", 0o644),
        ];
        let mut violations = Vec::new();
        check_no_external_tooling("pkg.tar.gz", &entries, &mut violations);
        assert!(violations.is_empty(), "no incidental cover false positives: {violations:?}");
    }

    #[test]
    fn mixed_case_devel_cover_module_paths_are_flagged() {
        // Windows ZIP entries may store `devel/cover.pm`; the binary stem
        // matcher already folds case, so module markers must too.
        let entries = vec![
            entry("cover.pm", "pkg/lib/devel/cover.pm", 0o644),
            entry("DB.pm", "pkg/lib/DEVEL/COVER/DB.pm", 0o644),
        ];
        let mut violations = Vec::new();
        check_no_external_tooling("pkg.zip", &entries, &mut violations);
        assert!(
            violations.iter().any(|v| v.message.contains("devel/cover.pm")),
            "lowercase Devel/Cover.pm must be flagged: {violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.message.contains("DEVEL/COVER/")),
            "uppercase Devel/Cover/ must be flagged: {violations:?}"
        );
        assert_eq!(violations.len(), 2, "each mixed-case payload flagged once: {violations:?}");

        let mut incidental = Vec::new();
        check_no_external_tooling(
            "pkg.zip",
            &[entry("notes.md", "pkg/docs/devel/coverednotes.md", 0o644)],
            &mut incidental,
        );
        assert!(
            incidental.is_empty(),
            "case-folding must not flag CoveredNotes.md: {incidental:?}"
        );
    }

    #[test]
    fn external_perlcritic_pls_and_tsperldap_are_flagged() {
        let entries = vec![
            entry("perlcritic", "pkg/bin/perlcritic", 0o755),
            entry("LanguageServer.pm", "pkg/lib/Perl/LanguageServer.pm", 0o644),
            entry("TSPerlDAP.pm", "pkg/lib/Devel/TSPerlDAP.pm", 0o644),
        ];
        let mut violations = Vec::new();
        check_no_external_tooling("pkg.tar.gz", &entries, &mut violations);
        assert!(violations.iter().any(|v| v.message.contains("perlcritic")));
        assert!(violations.iter().any(|v| v.message.contains("LanguageServer")));
        assert!(violations.iter().any(|v| v.message.contains("TSPerlDAP")));
        assert_eq!(violations.len(), 3, "each external payload flagged once: {violations:?}");
    }

    #[test]
    fn windows_external_tool_exe_is_flagged() {
        let entries = vec![entry("perltidy.exe", "pkg/perltidy.exe", 0)];
        let mut violations = Vec::new();
        check_no_external_tooling("pkg.zip", &entries, &mut violations);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].message.contains("perltidy.exe"));
    }

    #[test]
    fn windows_external_tool_bat_and_cmd_launchers_are_flagged() {
        // `.bat`/`.cmd` launchers are as executable as `.exe`, and archives may
        // store them with any casing — none may slip past the stem match.
        for (base, path) in [
            ("perltidy.bat", "pkg/perltidy.bat"),
            ("perlcritic.cmd", "pkg/bin/perlcritic.cmd"),
            ("PERLTIDY.EXE", "pkg/PERLTIDY.EXE"),
            ("PerlCritic.Bat", "pkg/PerlCritic.Bat"),
        ] {
            let mut violations = Vec::new();
            check_no_external_tooling("pkg.zip", &[entry(base, path, 0)], &mut violations);
            assert_eq!(violations.len(), 1, "`{base}` must be flagged: {violations:?}");
            assert!(violations[0].message.contains(path));
        }
    }

    #[test]
    fn native_binary_with_incidental_suffix_is_not_stripped_into_a_false_positive() {
        // Stripping a Windows suffix must not turn an allowed payload into a
        // forbidden stem: only the exact `.exe`/`.bat`/`.cmd` tails are removed.
        let entries = vec![
            entry("perltidyx", "pkg/perltidyx", 0o755),
            entry("perltidy.txt", "pkg/docs/perltidy.txt", 0o644),
        ];
        let mut violations = Vec::new();
        check_no_external_tooling("pkg.tar.gz", &entries, &mut violations);
        assert!(violations.is_empty(), "no false positives: {violations:?}");
    }

    #[test]
    fn native_only_archive_passes_external_tooling_check() {
        let entries = vec![
            entry("perllsp", "pkg/perllsp", 0o755),
            entry("perl-dap", "pkg/perl-dap", 0o755),
            entry("README.md", "pkg/README.md", 0o644),
            entry("SHA256SUMS.txt", "pkg/SHA256SUMS.txt", 0o644),
            // `perl-dap` must not trip a false positive against the markers.
            entry("perl-dap-notes.txt", "pkg/docs/perl-dap-notes.txt", 0o644),
        ];
        let mut violations = Vec::new();
        check_no_external_tooling("pkg.tar.gz", &entries, &mut violations);
        assert!(violations.is_empty(), "native-only archive must pass: {violations:?}");
    }

    /// Build a dist containing one otherwise-valid linux archive that also
    /// bundles `perltidy`, plus a matching consolidated `SHA256SUMS`.
    fn build_bad_dist_with_perltidy() -> Result<tempfile::TempDir> {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let dir = tempfile::tempdir()?;
        let archive_name = "perllsp-9.9.9-x86_64-unknown-linux-gnu.tar.gz";
        let top = "perllsp-9.9.9-x86_64-unknown-linux-gnu";

        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut gz);
            for name in ["perllsp", "perl-dap", "perltidy"] {
                let content: &[u8] = b"placeholder-binary";
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, format!("{top}/{name}"), content)?;
            }
            builder.finish()?;
        }
        let bytes = gz.finish()?;
        let archive_path = dir.path().join(archive_name);
        fs::write(&archive_path, &bytes)?;

        let digest = sha256_hex(&archive_path)?;
        fs::write(dir.path().join("SHA256SUMS"), format!("{digest}  {archive_name}\n"))?;
        Ok(dir)
    }

    #[test]
    fn validate_dist_flags_bundled_perltidy_end_to_end() -> Result<()> {
        let dir = build_bad_dist_with_perltidy()?;
        let contract = test_contract()?;
        let violations = validate_dist(dir.path(), &contract, Some("9.9.9"), true)?;
        assert!(
            violations.iter().any(|v| v.message.contains("external conformance tool")
                && v.message.contains("perltidy")),
            "bundled perltidy must be flagged end-to-end: {violations:?}"
        );
        // The archive is otherwise valid: no missing-binary or checksum noise.
        assert!(!violations.iter().any(|v| v.message.contains("missing required binary")));
        assert!(!violations.iter().any(|v| v.message.contains("checksum mismatch")));
        assert!(!violations.iter().any(|v| v.message.contains("not listed")));
        Ok(())
    }

    #[test]
    fn tar_entry_with_backslash_path_is_normalized_and_flagged() -> Result<()> {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("weird.tar.gz");
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut gz);
            let content: &[u8] = b"x";
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            // A member stored with backslash separators must not be able to hide
            // a forbidden binary from the base_name-based match.
            builder.append_data(&mut header, "pkg\\bin\\perltidy", content)?;
            builder.finish()?;
        }
        fs::write(&archive, gz.finish()?)?;

        let entries = read_archive_entries(&archive, ".tar.gz")?;
        assert!(
            entries.iter().any(|e| e.base_name == "perltidy" && e.path == "pkg/bin/perltidy"),
            "backslash tar member must normalize to base_name `perltidy`: {entries:?}"
        );
        let mut violations = Vec::new();
        check_no_external_tooling("weird.tar.gz", &entries, &mut violations);
        assert!(
            violations.iter().any(|v| v.message.contains("perltidy")),
            "normalized backslash member must be flagged: {violations:?}"
        );
        Ok(())
    }

    #[test]
    fn parse_checksums_handles_modes_and_prefixes() {
        let text = "abc123  perllsp-1.0.0-x86_64-unknown-linux-gnu.tar.gz\n\
                    def456 *perllsp-1.0.0-x86_64-pc-windows-msvc.zip\n";
        let map = parse_checksums(text);
        assert_eq!(
            map.get("perllsp-1.0.0-x86_64-unknown-linux-gnu.tar.gz"),
            Some(&"abc123".to_string())
        );
        assert_eq!(
            map.get("perllsp-1.0.0-x86_64-pc-windows-msvc.zip"),
            Some(&"def456".to_string())
        );
    }

    #[test]
    fn contract_platforms_present() -> Result<()> {
        let contract = test_contract()?;
        assert!(contract.platforms.contains_key("unix"));
        assert!(contract.platforms.contains_key("windows"));
        assert_eq!(platform_for_triple(&contract, "x86_64-pc-windows-msvc"), Some("windows"));
        Ok(())
    }

    // ── cargo-binstall metadata vs. what the release workflow actually ships ──
    //
    // `[package.metadata.binstall]` is published to crates.io and is what
    // `cargo binstall <crate>` obeys. Nothing else in CI reads it, so it can
    // drift from .github/workflows/release.yml silently and the only signal is
    // a user getting a 404 or "could not find binary in package". These tests
    // pin it against the workflow text — and the per-target override set is
    // *derived* from the build matrix (#8338), not hand-listed, so a target
    // entering or leaving the release topology moves the expectation with it.

    fn release_workflow() -> Result<String> {
        Ok(fs::read_to_string(project_root()?.join(".github/workflows/release.yml"))?)
    }

    fn binstall_table(manifest_rel: &str) -> Result<Option<toml::Value>> {
        let text = fs::read_to_string(project_root()?.join(manifest_rel))?;
        let manifest: toml::Value = toml::from_str(&text)?;
        Ok(manifest
            .get("package")
            .and_then(|p| p.get("metadata"))
            .and_then(|m| m.get("binstall"))
            .cloned())
    }

    /// Target triples declared in the `build` job's matrix include list.
    ///
    /// This is the declared release topology: the set of archives the "Package
    /// binaries" step produces. An empty parse is an error, not a pass — a
    /// matrix the parser can no longer see would make every derived assertion
    /// below vacuous.
    fn release_matrix_targets() -> Result<Vec<String>> {
        let yaml: serde_yaml_ng::Value = serde_yaml_ng::from_str(&release_workflow()?)?;
        let include = yaml
            .get("jobs")
            .and_then(|j| j.get("build"))
            .and_then(|b| b.get("strategy"))
            .and_then(|s| s.get("matrix"))
            .and_then(|m| m.get("include"))
            .and_then(|i| i.as_sequence())
            .ok_or_else(|| {
                color_eyre::eyre::eyre!(
                    "release.yml no longer declares jobs.build.strategy.matrix.include"
                )
            })?;
        let targets = include
            .iter()
            .filter_map(|entry| entry.get("target"))
            .filter_map(|t| t.as_str())
            .map(str::to_string)
            .collect::<Vec<_>>();
        if targets.is_empty() {
            color_eyre::eyre::bail!("release.yml matrix include has no target entries");
        }
        Ok(targets)
    }

    /// Matrix targets that ship a `.zip`, derived by the same rule the
    /// "Package binaries" step uses (`[[ "$TARGET" == *"windows"* ]]`). Their
    /// members keep the versioned package directory like the `.tar.gz`, so
    /// they need only a binstall `pkg-fmt` override (#19680). The real member
    /// layout is checked against archive bytes by `artifact-check`, not by the
    /// spelling of the 7z command.
    fn zip_matrix_targets() -> Result<Vec<String>> {
        Ok(release_matrix_targets()?.into_iter().filter(|t| t.contains("windows")).collect())
    }

    #[test]
    fn release_workflow_still_packages_the_layout_binstall_assumes() -> Result<()> {
        let workflow = release_workflow()?;

        // The three facts the perllsp binstall metadata is written against. If
        // any of them changes, the metadata below must change with it.
        assert!(
            workflow.contains(r#"PKG_NAME="${NAME}-${VERSION}-${TARGET}""#),
            "release.yml no longer names archives NAME-VERSION-TARGET; \
             update pkg-url in crates/perllsp/Cargo.toml"
        );
        assert!(
            workflow.contains(r#"tar czf "${PKG_NAME}${EXT}" "$PKG_NAME""#),
            "release.yml no longer nests the tarball under PKG_NAME; \
             update bin-dir in crates/perllsp/Cargo.toml"
        );
        // The zip/tar split must stay keyed on the target name containing
        // "windows": zip_matrix_targets() derives the expected override
        // set from that rule.
        assert!(
            workflow.contains(r#"if [[ "$TARGET" == *"windows"* ]]; then"#),
            "release.yml no longer selects the archive format by target name; \
             update zip_matrix_targets() in xtask/src/tasks/release_artifact_check.rs"
        );
        Ok(())
    }

    #[test]
    fn perllsp_binstall_matches_the_published_archive_layout() -> Result<()> {
        let binstall =
            binstall_table("crates/perllsp/Cargo.toml")?.expect("perllsp must declare binstall");

        let pkg_url = binstall.get("pkg-url").and_then(|v| v.as_str()).unwrap_or_default();
        assert!(
            pkg_url.contains("perllsp-{ version }-{ target }{ archive-suffix }"),
            "pkg-url must name the asset release.yml uploads: {pkg_url}"
        );

        // The tar entries are PKG_NAME/perllsp, so a root-relative bin-dir
        // resolves to nothing and binstall reports "could not find binary".
        let bin_dir = binstall.get("bin-dir").and_then(|v| v.as_str()).unwrap_or_default();
        assert_eq!(
            bin_dir, "perllsp-{ version }-{ target }/{ bin }{ binary-ext }",
            "default bin-dir must point inside the tarball's top-level directory"
        );
        assert_eq!(
            binstall.get("pkg-fmt").and_then(|v| v.as_str()),
            Some("tgz"),
            "default pkg-fmt must match the .tar.gz the packaging step writes for \
             every non-windows matrix target"
        );
        Ok(())
    }

    /// The per-target override table must be an exact projection of the
    /// release topology (#8338): every zip matrix target carries the
    /// zip-format override, nothing else does, and no override may name a target
    /// the matrix does not build (fail closed on both sides).
    #[test]
    fn binstall_overrides_derive_from_release_topology() -> Result<()> {
        let binstall = binstall_table("crates/perllsp/Cargo.toml")?
            .ok_or_else(|| color_eyre::eyre::eyre!("perllsp must declare binstall"))?;
        let overrides = binstall
            .get("overrides")
            .cloned()
            .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));
        let declared: Vec<&str> = overrides
            .as_table()
            .map(|t| t.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let declared_set: std::collections::BTreeSet<&str> = declared.iter().copied().collect();

        let expected = zip_matrix_targets()?;
        let expected_set: std::collections::BTreeSet<&str> =
            expected.iter().map(String::as_str).collect();

        let missing: Vec<&str> = expected_set.difference(&declared_set).copied().collect();
        assert!(
            missing.is_empty(),
            "release matrix ships a .zip for {missing:?} but \
             crates/perllsp/Cargo.toml declares no binstall override for them — \
             `cargo binstall perllsp --target <target>` would resolve the wrong \
             archive format and member layout"
        );

        let extra: Vec<&str> = declared_set.difference(&expected_set).copied().collect();
        assert!(
            extra.is_empty(),
            "binstall overrides name targets the release matrix does not build \
             ({extra:?}) — remove them, or add the target to the matrix first"
        );

        for target in &expected {
            let entry = overrides
                .get(target.as_str())
                .ok_or_else(|| color_eyre::eyre::eyre!("{target} must have an override entry"))?;
            assert_eq!(
                entry.get("pkg-fmt").and_then(|v| v.as_str()),
                Some("zip"),
                "{target} ships a .zip, so its override must set pkg-fmt = zip"
            );
            // The zip keeps the versioned package directory, so the override
            // inherits the default bin-dir checked above (#19680).
            assert!(
                entry.get("bin-dir").is_none(),
                "{target}'s override must inherit the default versioned bin-dir"
            );
            // `archive-suffix` follows pkg-fmt, so an override-local pkg-url is
            // how a stale asset spelling could hide behind a correct pkg-fmt.
            assert!(
                entry.get("pkg-url").is_none(),
                "{target}'s override must inherit the default pkg-url (pinned \
                 above); an override-local pkg-url would bypass the \
                 asset-name agreement"
            );
        }

        // Set equality above already pins the table exactly: a non-windows
        // target with an override would surface in `extra`, a windows target
        // without one in `missing`. The count check makes a vacuous pass
        // (empty matrix parse is rejected earlier) impossible to miss.
        assert_eq!(
            declared_set.len(),
            expected_set.len(),
            "override count must equal the zip target count exactly"
        );
        assert!(
            !expected.is_empty(),
            "release matrix has no windows targets; the override table should be \
             removed together with the matrix entry that made it necessary"
        );
        Ok(())
    }

    #[test]
    fn no_crate_advertises_binstall_for_an_unpublished_binary() -> Result<()> {
        let workflow = release_workflow()?;
        let root = project_root()?;

        // Scans every workspace crate, not a fixed list: the failure mode is a
        // crate promising a prebuilt binary the release matrix does not build,
        // and a hardcoded list would not catch the *next* crate to do it.
        // `perl-lsp-rs` used to promise `perl-lsp`, which has never been built,
        // so binstall 404'd instead of falling back to a source build.
        let mut checked = 0usize;
        for entry in fs::read_dir(root.join("crates"))? {
            let manifest = entry?.path().join("Cargo.toml");
            if !manifest.is_file() {
                continue;
            }
            let text = fs::read_to_string(&manifest)?;
            let parsed: toml::Value = toml::from_str(&text)?;
            let declares_binstall = parsed
                .get("package")
                .and_then(|p| p.get("metadata"))
                .and_then(|m| m.get("binstall"))
                .is_some();
            if !declares_binstall {
                continue;
            }
            checked += 1;

            let rel = manifest.strip_prefix(&root).unwrap_or(&manifest).display();
            let mut bins = parsed
                .get("bin")
                .and_then(|b| b.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|b| b.get("name").and_then(|n| n.as_str()))
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            // Cargo infers a binary from src/main.rs when no [[bin]] is
            // declared, named after the package. Reading only explicit [[bin]]
            // arrays would skip such a crate entirely — it could advertise a
            // nonexistent asset and this guard would still pass.
            if bins.is_empty()
                && manifest.with_file_name("src").join("main.rs").is_file()
                && let Some(name) =
                    parsed.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str())
            {
                bins.push(name.to_string());
            }

            assert!(
                !bins.is_empty(),
                "{rel} declares binstall metadata but has no binary target, so \
                 binstall has nothing to install"
            );
            for bin in bins {
                assert!(
                    workflow.contains(&format!("--bin {bin}")),
                    "{rel} advertises binstall for `{bin}`, but release.yml never \
                     builds it — binstall would 404. Either build it in the release \
                     matrix or drop the binstall metadata."
                );
            }
        }

        // A scan that silently matched nothing would pass forever. `perllsp` is
        // the published install path and must always be covered.
        assert!(
            checked > 0,
            "no crate declares binstall metadata; expected at least perllsp — \
             this test would otherwise pass vacuously"
        );
        Ok(())
    }
}
