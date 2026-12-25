//! Exercise the command with synthetic images, never by running a fixture binary.
use super::*;
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "../../../tests/support/release_executable_budget.rs"]
mod fixture;
use fixture::{ADAPTER, SERVER, TARGET, elf, topology};

struct Fixture {
    dir: TempDir,
    args: BudgetArgs,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let args = BudgetArgs {
            topology: root.join("topology.json"),
            target: TARGET.to_owned(),
            artifact_dir: root.to_owned(),
            capability_manifest: None,
            archive: None,
            vsix: None,
            hard_cap_bytes: None,
            json: root.join("nested/receipt.json"),
        };
        fs::write(&args.topology, serde_json::to_vec(&topology())?)?;
        fs::write(root.join(SERVER), elf(1))?;
        fs::write(root.join(ADAPTER), elf(2))?;
        Ok(Self { dir, args })
    }

    fn receipt(&self) -> Result<Value> {
        let error =
            run_budget(self.args.clone()).err().ok_or_else(|| eyre!("local measurement passed"))?;
        assert!(error.to_string().contains("NotProven"), "unexpected error: {error:#}");
        Ok(serde_json::from_slice(&fs::read(&self.args.json)?)?)
    }
}

#[test]
fn a_same_length_rewrite_cannot_supply_a_mixed_measurement() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join(SERVER);
    let first = vec![0; 16_385];
    fs::write(&path, &first)?;
    let before = fs::symlink_metadata(&path)?;

    // Simulate the reader seeing the old first chunk and the new final byte.
    let mut rewritten = first.clone();
    rewritten[0] = 1;
    rewritten[16_384] = 1;
    fs::write(&path, &rewritten)?;
    fs::OpenOptions::new().write(true).open(&path)?.set_modified(before.modified()?)?;
    assert_eq!(fs::metadata(&path)?.modified()?, before.modified()?);
    for offset in [0, 16_384] {
        let mut mixed = rewritten.clone();
        mixed[offset] = 0;
        let err = verify_snapshot(&path, &before, &mixed)
            .err()
            .ok_or_else(|| eyre!("mixed snapshot accepted at {offset}"))?;
        assert_eq!(unavailable(&err), BudgetState::InstrumentFailed);
    }
    assert!(verify_snapshot(&path, &before, &first[..8192]).is_err());
    assert_eq!(read_input(&path)?, rewritten);
    Ok(())
}

#[test]
fn exact_bytes_drive_the_guard_and_a_caller_cannot_grant_a_pass() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let cap = 10_485_760_usize;
    for bytes in [cap - 1, cap, cap + 1] {
        let mut image = elf(1);
        image.resize(bytes, 0);
        fs::write(fixture.dir.path().join(SERVER), &image)?;
        fixture.args.hard_cap_bytes = Some(999_999_999);
        let receipt = fixture.receipt()?;
        assert_eq!(receipt["state"], "not_proven");
        assert_eq!(receipt["hard_cap_bytes"], Value::Null);
        assert_eq!(receipt["engineering_cap_bytes"], cap);
        assert_eq!(receipt["total_executable_bytes"], bytes + 128);
        let row = &receipt["artifacts"][SERVER];
        assert_eq!(row["bytes"], bytes);
        assert_eq!(row["sha256"], measure::hex_lower(&Sha256::digest(&image)));
        assert_eq!(row["within_engineering_cap"], bytes <= cap);
        assert_eq!(row["within_hard_cap"], Value::Null);
        assert_eq!(row["state"], "not_proven");
    }
    Ok(())
}

#[test]
fn incomplete_or_duplicate_denominators_never_report_a_complete_sum() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut t = topology();
    t["binary_targets"][0]["required_members"] = json!([SERVER, ADAPTER, "helper", "README.md"]);
    fs::write(&fixture.args.topology, serde_json::to_vec(&t)?)?;
    let missing = fixture.receipt()?;
    assert_eq!(missing["topology"]["executable_members"], json!([SERVER, ADAPTER, "helper"]));
    assert_eq!(missing["artifacts"]["helper"]["bytes"], Value::Null);
    assert_eq!(missing["total_executable_bytes"], Value::Null);
    let helper = fixture.dir.path().join("helper");
    fs::write(&helper, elf(1))?;
    assert_eq!(fixture.receipt()?["total_executable_bytes"], Value::Null);
    fs::write(&helper, elf(3))?;
    assert_eq!(fixture.receipt()?["total_executable_bytes"], 384);
    fs::write(&helper, b"text with an executable name")?;
    let text = fixture.receipt()?;
    assert_eq!(text["artifacts"]["helper"]["format_architecture_matches"], false);
    assert_eq!(text["artifacts"]["helper"]["within_engineering_cap"], Value::Null);
    assert_eq!(text["total_executable_bytes"], Value::Null);
    Ok(())
}

#[test]
fn require_unambiguous_schema_target_and_portable_member_names() -> Result<()> {
    let mut t = topology();
    let bytes = serde_json::to_string(&t)?;
    for ambiguity in [
        bytes.replace("\"schema\":1", "\"schema\":1.00000000000000001"),
        bytes.replace("\"schema\":1", "\"schema\":1,\"sch\\u0065ma\":1"),
        bytes.replace(
            "\"sources\":{",
            &format!(r#""sources":{{"Cargo.lock":{},"#, t["sources"]["Cargo.lock"]),
        ),
        bytes.replace("\"target\":", "\"target\":\"other\",\"target\":"),
    ] {
        assert!(ReleaseTopology::parse(ambiguity.as_bytes()).is_err());
    }
    let extra = t["binary_targets"][0].clone();
    t["binary_targets"] = json!([extra.clone(), extra]);
    t["archive_count"] = json!(2);
    let parsed = ReleaseTopology::parse(&serde_json::to_vec(&t)?)?;
    assert!(parsed.select(TARGET).is_err());
    let mut row =
        serde_json::from_value::<TopologyTarget>(topology()["binary_targets"][0].clone())?;
    for bad in ["", "../outside", "..", ".", "a\\b", "/file", "C:stream", "perllsp", "PERLLSP"] {
        row.required_members = vec![SERVER.into(), ADAPTER.into(), bad.into()];
        assert!(row.executable_members().is_err(), "unexpectedly accepted {bad:?}");
    }
    row.required_members = vec![SERVER.to_string()];
    assert!(row.executable_members().is_err());
    row.os = "windows".into();
    assert!(row.expected_image("0.17.0").is_err());
    row.required_members = vec![SERVER.into(), ADAPTER.into()];
    assert!(row.executable_members().is_err());
    Ok(())
}

#[test]
fn prepared_source_supersedes_the_frozen_checkout_for_identity() -> Result<()> {
    let mut topology = ReleaseTopology::parse(&serde_json::to_vec(&topology())?)?;
    let mut limitations = Vec::new();
    let mut subject =
        measure::subject_identity(&measure::project_root()?, TARGET, "", "", &mut limitations)?;
    subject.git_sha = topology.frozen_product_sha.clone();
    subject.cargo_lock_sha256 = "0".repeat(64);
    subject.workspace_version = topology.workspace_version.clone();
    assert!(topology.source_matches(&subject, &mut limitations));
    topology.prepared_swarm_sha = Some("b".repeat(40));
    assert!(!topology.source_matches(&subject, &mut limitations));
    subject.git_sha = "b".repeat(40);
    assert!(topology.source_matches(&subject, &mut limitations));
    let original_lock = subject.cargo_lock_sha256.clone();
    subject.cargo_lock_sha256 = "a".repeat(64);
    assert!(!topology.source_matches(&subject, &mut limitations));
    subject.cargo_lock_sha256 = original_lock;
    subject.workspace_version = "0.18.0".into();
    assert!(!topology.source_matches(&subject, &mut limitations));
    Ok(())
}

#[test]
fn requested_unavailable_inputs_are_explicit_and_repeated_receipts_are_stable() -> Result<()> {
    let mut f = Fixture::new()?;
    let root = f.dir.path();
    f.args.capability_manifest = Some(root.join("missing.json"));
    f.args.vsix = Some(root.join("extension.vsix"));
    f.args.archive = Some(root.join("archive.tar.gz"));
    let first = f.receipt()?;
    let bytes = fs::read(&f.args.json)?;
    let reasons = first["limitations"].to_string();
    for name in ["capability manifest", "vsix", "archive"] {
        assert!(reasons.contains(&format!("{name} unavailable")));
    }
    assert_eq!(first["capability_manifest"], Value::Null);
    assert_eq!(f.receipt()?, first);
    assert_eq!(fs::read(&f.args.json)?, bytes);
    Ok(())
}

#[test]
fn receipt_must_not_replace_inputs_or_supply_a_missing_member() -> Result<()> {
    let mut f = Fixture::new()?;
    let root = f.dir.path();
    let server = root.join(SERVER);
    let link = root.join("other-name");
    fs::hard_link(&server, &link)?;
    let capability = root.join("capability.json");
    fs::write(&capability, b"{}")?;
    f.args.capability_manifest = Some(capability.clone());
    f.args.vsix = Some(root.join("missing.vsix"));
    f.args.archive = Some(root.join("archive.tar.gz"));
    fs::write(root.join("archive.tar.gz"), b"archive")?;
    for path in [
        f.args.topology.clone(),
        server,
        link,
        root.join(ADAPTER),
        capability,
        root.join("archive.tar.gz"),
        root.join("missing.vsix"),
        root.join("README.md"),
        root.join("README.md/receipt.json"),
    ] {
        let prior = fs::read(&path).ok();
        f.args.json = path.clone();
        let error = run_budget(f.args.clone()).err().ok_or_else(|| eyre!("unsafe publication"))?;
        assert!(
            error.to_string().contains("protected evidence source"),
            "wrong diagnostic: {error:#}"
        );
        assert_eq!(fs::read(&path).ok(), prior);
    }
    assert!(!root.join("README.md").exists());
    Ok(())
}

#[test]
fn elf_objects_shared_libraries_and_truncated_images_are_not_executables() {
    let valid = elf(1);
    assert_eq!(
        executable::detect(&valid),
        Some(ExecutableIdentity { format: "elf", architecture: "x86_64" })
    );
    assert!(executable::detect(&valid[..120]).is_none());
    for (offset, value) in [(16, 1), (16, 3), (16, 4), (24, 0), (68, 4), (4, 1), (5, 2)] {
        let mut damaged = valid.clone();
        damaged[offset] = value;
        assert!(executable::detect(&damaged).is_none(), "offset {offset} accepted {value}");
    }
}

#[test]
fn static_pie_requires_a_dynamic_pie_flag_before_the_terminator() {
    use object::elf::{DF_1_PIE, DT_FLAGS_1, ET_DYN, PT_DYNAMIC};

    // Two program headers, PT_LOAD and PT_DYNAMIC. No PT_INTERP.
    let mut image = elf(1);
    image.resize(216, 0);
    image[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
    image[24] = 208; // entry after both dynamic entries
    image[56] = 2;
    image[96] = 216;
    image[104] = 216;
    image[120..124].copy_from_slice(&PT_DYNAMIC.to_le_bytes());
    image[124] = 4;
    image[128] = 176; // p_offset
    image[136] = 176; // p_vaddr
    image[152] = 32; // p_filesz
    image[160] = 32; // p_memsz
    image[168] = 8;
    image[176..180].copy_from_slice(&DT_FLAGS_1.to_le_bytes());
    image[184..188].copy_from_slice(&DF_1_PIE.to_le_bytes());
    assert_eq!(
        executable::detect(&image),
        Some(ExecutableIdentity { format: "elf", architecture: "x86_64" })
    );

    image.copy_within(176..192, 192);
    image[176..192].fill(0); // DT_NULL before DT_FLAGS_1
    assert!(executable::detect(&image).is_none());
}

#[test]
fn pe_at_a_declared_offset_beyond_512_bytes_needs_an_executable_image_and_section() {
    let mut bytes = vec![0; 0x800];
    bytes[..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&0x400_u32.to_le_bytes());
    let pe = 0x400;
    bytes[pe..pe + 4].copy_from_slice(b"PE\0\0");
    bytes[pe + 4..pe + 6].copy_from_slice(&0x8664_u16.to_le_bytes());
    bytes[pe + 6] = 1;
    bytes[pe + 20] = 240;
    bytes[pe + 22] = 2;
    let optional = pe + 24;
    bytes[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
    bytes[optional + 16..optional + 20].copy_from_slice(&0x1000_u32.to_le_bytes());
    bytes[optional + 32..optional + 36].copy_from_slice(&0x1000_u32.to_le_bytes());
    bytes[optional + 36..optional + 40].copy_from_slice(&0x200_u32.to_le_bytes());
    bytes[optional + 56..optional + 60].copy_from_slice(&0x2000_u32.to_le_bytes());
    bytes[optional + 60..optional + 64].copy_from_slice(&0x600_u32.to_le_bytes());
    bytes[optional + 108] = 16;
    let section = optional + 240;
    bytes[section..section + 5].copy_from_slice(b".text");
    bytes[section + 8..section + 12].copy_from_slice(&0x200_u32.to_le_bytes());
    bytes[section + 12..section + 16].copy_from_slice(&0x1000_u32.to_le_bytes());
    bytes[section + 16..section + 20].copy_from_slice(&0x200_u32.to_le_bytes());
    bytes[section + 20..section + 24].copy_from_slice(&0x600_u32.to_le_bytes());
    bytes[section + 36..section + 40].copy_from_slice(&0x60000020_u32.to_le_bytes());
    assert_eq!(
        executable::detect(&bytes),
        Some(ExecutableIdentity { format: "pe", architecture: "x86_64" })
    );
    for (offset, value) in [(pe + 22, 0), (pe + 23, 32), (pe + 23, 16), (section + 39, 64)] {
        let mut invalid = bytes.clone();
        invalid[offset] = value;
        assert!(executable::detect(&invalid).is_none());
    }
    bytes[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(executable::detect(&bytes).is_none());
}

#[test]
fn mach_o_requires_mh_execute_and_lc_main_inside_executable_file_bytes() {
    // Header, __TEXT segment and LC_MAIN, followed by 16 bytes of payload.
    let mut data = vec![0; 144];
    data[0..4].copy_from_slice(&0xfeedfacf_u32.to_le_bytes());
    data[4..8].copy_from_slice(&0x0100000c_u32.to_le_bytes());
    data[12] = 2;
    data[16] = 2;
    data[20] = 96;
    data[32] = 0x19;
    data[36] = 72;
    data[40..46].copy_from_slice(b"__TEXT");
    data[64] = 144;
    data[80] = 144;
    data[88] = 5;
    data[92] = 5;
    data[104..108].copy_from_slice(&0x80000028_u32.to_le_bytes());
    data[108] = 24;
    data[112] = 128;
    assert_eq!(
        executable::detect(&data),
        Some(ExecutableIdentity { format: "mach-o", architecture: "aarch64" })
    );
    for (offset, value) in [(12, 1), (12, 6), (112, 0), (112, 144), (92, 1)] {
        let mut bad = data.clone();
        bad[offset] = value;
        assert!(executable::detect(&bad).is_none());
    }
}

#[cfg(unix)]
#[test]
fn symlinks_cannot_supply_missing_inputs_through_an_aliased_parent() -> Result<()> {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir()?;
    let original = temp.path().join("original");
    let alias = temp.path().join("alias");
    fs::create_dir(&original)?;
    symlink(&original, &alias)?;
    let input = original.join("missing.vsix");
    let output = alias.join("missing.vsix");
    assert!(xtask::file_identity::ensure_distinct_output(&output, &[&input]).is_err());
    let dangling = original.join("dangling");
    symlink(&input, &dangling)?;
    assert!(xtask::file_identity::ensure_distinct_output(&input, &[&dangling]).is_err());
    assert!(!input.exists());
    Ok(())
}

#[test]
fn missing_evidence_names_follow_the_destination_filesystem() -> Result<()> {
    use xtask::file_identity::ensure_distinct_output;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for (name, alternate) in [
        ("Ä.json", "ä.json"),
        ("Å.json", "A\u{30a}.json"),
        ("Σ.json", "ς.json"),
        ("Receipt.json", "receipt.json"),
        ("Ä.json", "ö.json"),
    ] {
        let input = root.join(name);
        let output = root.join(alternate);
        // Establish this particular volume's lookup behavior independently.
        fs::write(&input, b"reference")?;
        let aliases = output.try_exists()?;
        fs::remove_file(&input)?;
        for (out, protected) in [
            (output.clone(), input.clone()),
            (output.join("child"), input.clone()),
            (input.clone(), output.join("child")),
        ] {
            let result = ensure_distinct_output(&out, &[&protected]);
            assert_eq!(result.is_err(), aliases, "{name} vs {alternate}: {result:?}");
        }
        ensure_distinct_output(&output.join("report"), &[&input.join("source")])?;
        assert!(fs::read_dir(root)?.next().is_none());
    }
    Ok(())
}

#[test]
fn missing_directory_cannot_become_the_receipt() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let absent = fixture.dir.path().join("artifacts");
    fixture.args.artifact_dir = absent.clone();
    fixture.args.json = absent.clone();
    let result = run_budget(fixture.args.clone());
    assert!(result.is_err_and(|error| error.to_string().contains("protected evidence source")));
    assert!(!absent.exists());
    fixture.args.json = fixture.dir.path().join("sibling/receipt.json");
    assert_eq!(fixture.receipt()?["total_executable_bytes"], Value::Null);
    assert!(!absent.exists());
    Ok(())
}

#[test]
fn a_native_archive_cannot_double_as_the_universal_vsix() -> Result<()> {
    for name in [
        "perllsp-0.17.0-x86_64-unknown-linux-gnu.tar.gz",
        "perllsp-0.17.0-x86_64-pc-windows-msvc.zip",
        "perl-lsp-rs-0.18.0.vsix",
    ] {
        let mut t = topology();
        t["vsix"]["asset_name"] = json!(name);
        assert!(ReleaseTopology::parse(&serde_json::to_vec(&t)?).is_err());
    }
    let mut t = topology();
    t["vsix"]["bundled_targets"] = json!([TARGET]);
    assert!(ReleaseTopology::parse(&serde_json::to_vec(&t)?).is_err());
    Ok(())
}

fn make_zip(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, data) in entries {
        writer.start_file(name, zip::write::SimpleFileOptions::default())?;
        writer.write_all(data)?;
    }
    Ok(writer.finish()?.into_inner())
}

#[test]
fn zip_archive_and_vsix_require_their_own_nonempty_members() -> Result<()> {
    let files = [("native/perllsp.exe", &b"server"[..]), ("native/perl-dap.exe", &b"dap"[..])];
    let names = ["perllsp.exe", "perl-dap.exe"];
    let zip = Path::new("native.zip");
    let complete = make_zip(&files)?;
    let stored = archive_binaries(zip, &complete, "native.zip", &names)?;
    for (name, (_, data)) in names.into_iter().zip(files) {
        assert_eq!(stored[name].bytes, data.len() as u64);
        assert_eq!(stored[name].sha256, measure::hex_lower(&Sha256::digest(data)));
    }
    assert!(archive_binaries(zip, &make_zip(&files[..1])?, "native.zip", &names).is_err());
    let mut fixture = Fixture::new()?;
    let vsix = fixture.dir.path().join("perl-lsp-rs-0.17.0.vsix");
    fixture.args.vsix = Some(vsix.clone());
    for invalid in [complete, make_zip(&[("extension/package.json", b"")])?, vec![1, 2]] {
        fs::write(&vsix, invalid)?;
        assert_eq!(fixture.receipt()?["vsix"], Value::Null);
    }
    let bytes = make_zip(&[("extension/package.json", b"{}")])?;
    fs::write(&vsix, &bytes)?;
    assert_eq!(fixture.receipt()?["vsix"]["bytes"], bytes.len());
    Ok(())
}

#[test]
fn tar_requires_all_selected_binaries_and_an_intact_gzip_trailer() -> Result<()> {
    use flate2::{Compression, write::GzEncoder};
    let encoder = GzEncoder::new(Vec::new(), Compression::fast());
    let mut archive = tar::Builder::new(encoder);
    for member in [SERVER, ADAPTER] {
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o755);
        header.set_cksum();
        archive.append_data(&mut header, format!("native/{member}"), &b"x"[..])?;
    }
    let bytes = archive.into_inner()?.finish()?;
    let name = "native.tar.gz";
    let path = Path::new(name);
    assert!(archive_binaries(path, &bytes, name, &BINARY_NAMES).is_ok());
    assert!(archive_binaries(path, &bytes, name, &[SERVER, ADAPTER, "helper"]).is_err());
    assert!(archive_binaries(path, &bytes[..bytes.len() - 1], name, &BINARY_NAMES).is_err());
    assert!(archive_binaries(path, &bytes[..bytes.len() / 2], name, &BINARY_NAMES).is_err());
    Ok(())
}

#[test]
fn a_large_download_is_reported_only_for_matching_executables() -> Result<()> {
    use flate2::{Compression, write::GzEncoder};
    let mut fixture = Fixture::new()?;
    let root = fixture.dir.path();
    let parent = format!("perllsp-0.17.0-{TARGET}");
    let path = root.join(format!("{parent}.tar.gz"));
    fixture.args.archive = Some(path.clone());
    // Store two half-guard executables. Tar and gzip overhead put the download
    // above the per-image engineering guard, without requiring random data.
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::none()));
    archive.sparse(false);
    for name in BINARY_NAMES {
        let member = root.join(name);
        fs::OpenOptions::new().write(true).open(&member)?.set_len(ENGINEERING_CAP_BYTES / 2)?;
        archive.append_path_with_name(&member, format!("{parent}/{name}"))?;
    }
    let bytes = archive.into_inner()?.finish()?;
    assert!(bytes.len() as u64 > ENGINEERING_CAP_BYTES);
    fs::write(&path, &bytes)?;
    let receipt = fixture.receipt()?;
    assert_eq!(receipt["archive"]["bytes"], bytes.len());
    assert_eq!(receipt["archive"]["sha256"], measure::hex_lower(&Sha256::digest(&bytes)));
    assert_eq!(receipt["total_executable_bytes"], ENGINEERING_CAP_BYTES);
    assert_eq!(receipt["hard_cap_bytes"], Value::Null);
    for name in BINARY_NAMES {
        assert_eq!(receipt["artifacts"][name]["within_engineering_cap"], true);
        assert_eq!(receipt["artifacts"][name]["within_hard_cap"], Value::Null);
    }
    assert!(!receipt["limitations"].to_string().contains("hard-cap"));
    let mut changed = fs::read(root.join(ADAPTER))?;
    changed[120] ^= 4;
    fs::write(root.join(ADAPTER), changed)?;
    let mismatched = fixture.receipt()?;
    assert_eq!(mismatched["total_executable_bytes"], ENGINEERING_CAP_BYTES);
    assert_eq!(mismatched["archive"], Value::Null);
    assert!(mismatched["limitations"].to_string().contains("member identity"));
    Ok(())
}

#[test]
fn zip_must_not_choose_between_conflicting_entries() -> Result<()> {
    // The writer refuses duplicate names. Produce distinct entries then
    // collide just the local header, followed by the central directory.
    let mut bytes = make_zip(&[("native/unbound", b"other"), ("native/perllsp", b"server")])?;
    let offsets = bytes
        .windows(7)
        .enumerate()
        .filter_map(|(offset, window)| (window == b"unbound").then_some(offset))
        .collect::<Vec<_>>();
    assert_eq!(offsets.len(), 2);
    assert!(read_zip_members(&bytes, "native", &["unbound", SERVER]).is_ok());
    for offset in offsets {
        bytes[offset..offset + 7].copy_from_slice(b"perllsp");
        assert!(read_zip_members(&bytes, "native", &["unbound", SERVER]).is_err());
    }
    assert!(read_zip_members(&bytes, "native", &[SERVER]).is_err());
    Ok(())
}

#[test]
fn a_link_cannot_replace_a_measured_tar_member() -> Result<()> {
    use flate2::{Compression, write::GzEncoder};
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut file = tar::Header::new_gnu();
    file.set_size(1);
    file.set_mode(0o755);
    file.set_cksum();
    archive.append_data(&mut file, "native/perllsp", &b"x"[..])?;
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_size(0);
    link.set_mode(0o777);
    archive.append_link(&mut link, "native/perllsp", ADAPTER)?;
    let bytes = archive.into_inner()?.finish()?;
    assert!(measure::read_tar_binaries(&bytes[..], &[SERVER], Some("native")).is_err());
    Ok(())
}
