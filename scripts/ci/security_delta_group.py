"""Select the two PR security reports on the actual native base-to-group diff."""
import os
from pathlib import Path

from scripts.ci.cpan_bounded_group import paths_changed

TRIVY_PATHS = (
    "Cargo.toml", "Cargo.lock", "**/Cargo.toml", "deny.toml",
    "scripts/ci/assert-no-cargo-deny-unmatched-skip.sh",
    "scripts/ci/run-cargo-deny-check.sh", "scripts/tests/test-run-cargo-deny-check.sh",
    ".github/workflows/ci-security.yml", ".docker/**", "Dockerfile*",
)
DEPENDENCY_PATHS = (
    "Cargo.toml", "Cargo.lock", "**/Cargo.toml", "**/Cargo.lock",
    "vscode-extension/package.json", "vscode-extension/package-lock.json",
    ".github/dependency-review-config.yml", ".github/workflows/dependency-review.yml",
)

if __name__ == "__main__":
    trivy = paths_changed(TRIVY_PATHS)
    dependency = paths_changed(DEPENDENCY_PATHS)
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as out:
        print("trivy_group=" + str(trivy).lower(), file=out)
        print("dependency_delta=" + str(dependency).lower(), file=out)
