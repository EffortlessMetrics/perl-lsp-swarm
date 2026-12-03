"""Route the existing Cargo security scans from a main PR to its exact native group."""
import json
import os
from pathlib import Path
import sys

from scripts.ci.cpan_bounded_group import paths_changed, verify


PATHS = (
    "Cargo.toml", "Cargo.lock", "**/Cargo.toml", "deny.toml",
    "scripts/ci/assert-no-cargo-deny-unmatched-skip.sh",
    "scripts/ci/run-cargo-deny-check.sh",
    "scripts/tests/test-run-cargo-deny-check.sh",
    ".github/workflows/ci-security.yml", ".docker/**", "Dockerfile*",
    ".github/workflows/ci-group.yml", "scripts/ci/cargo_security_group.py",
    "scripts/ci/test_cargo_security_group.py", "scripts/ci/cpan_bounded_group.py",
    "scripts/ci/facade_group_scope.py", "scripts/ci/required_merge_group_suites.py",
)


if __name__ == "__main__":
    if sys.argv[1:] == ["--verify"]:
        needs = json.loads(os.environ["NEEDS_JSON"])
        for lane in ("cargo-audit", "cargo-deny"):
            verify(needs, selector_env="SECURITY_SELECTOR", output="cargo_security", lane=lane)
        print(json.dumps(needs, separators=(",", ":")))
    elif not sys.argv[1:]:
        with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as out:
            print("selected=" + str(paths_changed(PATHS)).lower(), file=out)
    else:
        raise SystemExit("unexpected Cargo security selector arguments")
