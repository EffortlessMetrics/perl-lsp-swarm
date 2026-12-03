"""Select and validate the bounded CPAN sweep under the existing native group gate."""
import json
import os
import re
from pathlib import Path
import subprocess
import sys

from scripts.ci.facade_group_scope import group_commits


PATHS = (
    ".ci/cpan-top-1000-distributions.txt",
    ".ci/cpan-top-50-distributions.txt",
    ".github/workflows/ci-group.yml",
    ".github/workflows/post-merge-corpus-ratchet.yml",
    "scripts/ci/cpan_bounded_group.py",
    "scripts/ci/test_cpan_bounded_group.py",
    "xtask/src/main.rs",
    "xtask/src/tasks/cpan_corpus.rs",
    "xtask/src/tasks/mod.rs",
    "xtask/tests/corpus_ratchet_checkpoint_policy.rs",
)


def paths_changed(paths):
    base, head = group_commits()
    group = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())["merge_group"]
    if group["base_ref"] not in {"refs/heads/main", "refs/heads/master"}:
        raise ValueError("unexpected group base ref")
    changes = subprocess.run([
        "git", "diff", "--quiet", "--no-renames", "--no-ext-diff", "--ignore-submodules=none",
        base, head, "--", *(":(top,glob)" + pattern for pattern in paths),
    ])
    if changes.returncode not in (0, 1):
        changes.check_returncode()
    return changes.returncode == 1


def select():
    base, head = group_commits()
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())["merge_group"]
    if event["base_ref"] not in ("refs/heads/main", "refs/heads/master"):
        raise ValueError("unexpected CPAN group base ref")
    result = subprocess.run(["git", "diff", "--quiet", "--no-renames", "--no-ext-diff",
                             "--ignore-submodules=none", base, head, "--", *PATHS])
    if result.returncode not in (0, 1):
        result.check_returncode()
    return "true" if result.returncode else "false"


def verify(needs, *, selector_env="CPAN_SELECTOR", output="cpan_bounded", lane="cpan-corpus-bounded"):
    """Consume one path-selected result, after checking the exact selector and leaf attempts."""
    # editor_group_scope validates the same-run selector before this step,
    # removing it from remaining_needs. Read the original dependencies separately.
    selector = json.loads(os.environ[selector_env])
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    group = event["merge_group"]
    head = os.environ["GITHUB_SHA"]
    if (os.environ["GITHUB_EVENT_NAME"] != "merge_group" or group["head_sha"] != head
            or event.get("action") != "checks_requested" or group.get("base_ref") not in ("refs/heads/main", "refs/heads/master")
            or not all(re.fullmatch(r"[0-9a-f]{40}", s) and s != "0" * 40 for s in (group["base_sha"], head))
            or group["base_sha"] == head or not all(re.fullmatch(r"[1-9][0-9]*", os.environ[k]) for k in ("GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT"))
            or selector["result"] != "success" or selector["outputs"]["tested_sha"] != head):
        raise ValueError(f"incomplete native group selector for {lane}")
    expected = ":".join((group["base_sha"], head, os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_RUN_ATTEMPT"]))
    if selector["outputs"].get("perimeter_subject") != expected:
        raise ValueError(f"{lane} scope did not prove this group attempt")
    choice = selector["outputs"][output]
    job = needs.pop(lane)
    if choice == "false" and job["result"] == "skipped":
        return needs
    if choice != "true" or job["result"] != "success" or job["outputs"]["group_subject"] != expected:
        raise ValueError(f"{lane} did not prove this selected group attempt")
    return needs


if __name__ == "__main__":
    if sys.argv[1:] == ["--verify"]:
        print(json.dumps(verify(json.loads(os.environ["NEEDS_JSON"])), separators=(",", ":")))
    elif not sys.argv[1:]:
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print("selected=" + select(), file=output)
    else:
        raise SystemExit("unexpected arguments")
