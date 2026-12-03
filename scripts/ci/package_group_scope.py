"""Select the publish dry-run against native B→G and verify its terminal outcome."""
import json
import os
from pathlib import Path
import sys

from scripts.ci.cpan_bounded_group import paths_changed, verify


PATHS = (
    "**/Cargo.toml",
    "Cargo.lock",
    ".github/workflows/publish-crates.yml",
    ".github/workflows/publish-dry-run.yml",
    "scripts/ci/check_perl_lsp_rs_core_package.py",
    "scripts/cargo-package-workspace-dry-run.sh",
    "scripts/publish-topo.py",
    "xtask/src/tasks/publish_manifest_check.rs",
    "xtask/src/main.rs",
    "xtask/src/tasks/mod.rs",
    ".github/workflows/ci-group.yml",
    ".github/actions/publish-dry-run/**",
    "scripts/ci/package_group_scope.py",
    "scripts/ci/test_package_group_scope.py",
    "scripts/ci/cpan_bounded_group.py",
    "scripts/ci/facade_group_scope.py",
    "scripts/ci/required_merge_group_suites.py",
    "scripts/ci/publish_crates_json.py",
    "scripts/lib/cargo-toolchain-guard.sh",
    "scripts/tests/test-publish-topo.py",
    ".ci/public-api-baselines/**",
)


if __name__ == "__main__":
    if sys.argv[1:] == ["--verify"]:
        needs = json.loads(os.environ["NEEDS_JSON"])
        remaining = verify(needs, selector_env="PACKAGE_SELECTOR", output="package_all", lane="publish-dry-run")
        print(json.dumps(remaining, separators=(",", ":")))
    elif not sys.argv[1:]:
        with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as out:
            print("selected=" + str(paths_changed(PATHS)).lower(), file=out)
    else:
        raise SystemExit("unexpected packaging selector arguments")
