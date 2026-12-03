"""Select the existing Sublime proofs from the actual native base and group trees."""
import os
from pathlib import Path

from scripts.ci.facade_group_scope import git, group_commits


def main():
    base, group = group_commits()
    changed = set(git("diff", "--name-only", "--no-renames", "--no-ext-diff",
                      "--ignore-submodules=none", "-z", base, group, "--").split(b"\0"))
    common = (b"scripts/ci/sublime_group_scope.py" in changed
              or any(path.startswith(b"clients/sublime/") for path in changed))
    host = (common or bool(changed & {b"Cargo.lock", b"Cargo.toml",
                                      b".github/workflows/sublime-real-host.yml"})
            or any(path.startswith((b"scripts/sublime/", b"crates/perllsp/",
                                    b"crates/perl-lsp-rs/", b"crates/perl-lsp-rs-core/"))
                   for path in changed))
    package = common or bool(changed & {
        b"policy/non-rust-allowlist.toml", b".github/workflows/sublime-package-contract.yml",
        b"xtask/src/main.rs", b"xtask/src/tasks/mod.rs",
    })
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
        print(f"host={str(host).lower()}", file=output)
        print(f"package={str(package).lower()}", file=output)


if __name__ == "__main__":
    main()
