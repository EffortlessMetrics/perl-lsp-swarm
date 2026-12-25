//! Shared, non-runnable ELF and topology fixtures for the unit and CLI tests.
use serde_json::{Value, json};

pub(super) const TARGET: &str = "x86_64-unknown-linux-gnu";
pub(super) const SERVER: &str = "perllsp";
pub(super) const ADAPTER: &str = "perl-dap";

pub(super) fn topology() -> Value {
    json!({
        "schema": 1, "release": "0.17.0", "track": "public-beta",
        "frozen_product_sha": "a".repeat(40), "prepared_swarm_sha": null,
        "workspace_version": "0.17.0", "archive_count":1, "crate_count":1,
        "published_crates":[{"name":SERVER,"package_path":"crates/perllsp","version":"0.17.0",
            "publish_order":1,"internal_dependencies":[]}],
        "binary_targets":[{
            "target":TARGET,"architecture":"x86_64","os":"linux","libc":"gnu","runner":"test",
            "archive_name":format!("perllsp-0.17.0-{TARGET}.tar.gz"),
            "required_members":[SERVER,ADAPTER,"README.md"]
        }],
        "vsix":{"version":"0.17.0","asset_name":"perl-lsp-rs-0.17.0.vsix",
            "package_path":"vscode-extension","managed_targets":[TARGET],"bundled_targets":[]},
        "primary_channels":["github_release","crates_io","vscode_marketplace","open_vsx"],
        "secondary_channels":{"docker":"deferred","homebrew":"deferred"},
        "sources":{"Cargo.lock":{"path":"Cargo.lock",
            "sha256":"0".repeat(64)}}
    })
}

// A 64-bit little-endian x86 image with a single executable PT_LOAD.
// The marker distinguishes members without making an execution claim.
pub(super) fn elf(marker: u8) -> Vec<u8> {
    let mut data = vec![0; 128];
    data[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    data[16] = 2; // ET_EXEC
    data[18] = 62; // EM_X86_64
    data[20] = 1;
    data[24] = 120; // entry lies in the file-backed part of this segment
    data[32] = 64;
    data[52] = 64;
    data[54] = 56;
    data[56] = 1;
    data[64] = 1;
    data[68] = 5;
    data[96] = 128;
    data[104] = 128;
    data[120] = marker;
    data
}
