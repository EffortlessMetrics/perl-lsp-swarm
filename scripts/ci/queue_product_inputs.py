"""Shared selectors for the policy, editor and product parts of the same group."""

CONTROL = (
    ".github/workflows/",
    ".github/actions/",
    ".ci/policies/",
    "scripts/ci/",
    "xtask/",
    "scripts/lib/cargo-",
    "scripts/cargo",
    "scripts/bash_binary.py",
    "justfile",
    ".ci/gate-policy.yaml",
)
BUILD = ("Cargo.toml", "Cargo.lock", ".cargo/", "rust-toolchain")
STATUS = (
    "policy/generated-status-contract.toml",
    "policy/generated-status-evidence.json",
    ".ci/schemas/generated-status-cell.schema.json",
    "docs/project/status/",
    "xtask/src/bin/generated-status-contract",
    "xtask/src/tasks/update_status/",
    ".github/workflows/generated-status-contract.yml",
)
VIM_INPUTS = (
    "xtask/src/vim_",
    "xtask/tests/support/vim_host_runner.rs",
    "xtask/src/editor_client_compat",
    "xtask/src/editor_host",
    "xtask/src/tasks/editor_compat",
    "xtask/src/client_compat_fixture",
    "scripts/test/vim-",
    ".ci/editor-clients/vim-vim-lsp-",
    "docs/receipts/lsp-clients/",
    ".github/workflows/vim-hermetic-host.yml",
    "policy/lsp-client-support.toml",
    "scripts/ci/native_editors.py",
)


def requires_vim(paths):
    """Retain #12763 for every production crate, including perl-lsp-perltidy."""
    for path in paths:
        if path.startswith(BUILD + VIM_INPUTS) or path in {
            "xtask/src/lib.rs",
            "xtask/src/main.rs",
            "xtask/Cargo.toml",
            "xtask/build.rs",
        }:
            return True
        if path.startswith("crates/"):
            parts = path.split("/", 3)
            if len(parts) < 3 or parts[2] not in {"tests", "benches", "examples"}:
                return True
    return False


def requires_extension(paths):
    """Jest consumes the normal candidate for its packaged semantic-tokens smoke."""
    return any(
        path.startswith(
            ("vscode-extension/", ".github/actions/setup-vscode-toolchain/", ".github/workflows/vscode-")
        )
        or path
        in {
            "features.toml",
            ".github/workflows/ux-regression-gate.yml",
            ".github/workflows/publish-extension.yml",
            "scripts/ci/native_editors.py",
        }
        for path in paths
    )
