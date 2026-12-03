"""Select the gate self-tests and verify every leaf of the protected group attempt."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from scripts.ci.cpan_bounded_group import verify
from scripts.ci.facade_group_scope import group_commits


WORKFLOW = ".github/workflows/ci-gate-self-tests.yml"
POLICY = ".ci/ci-gate-self-tests/group.paths"
VERDICT = "self-test-verdict"
ROSTER_JOB = "check-pr-review-convergence-self-test"
CORE = {
    "publish-dry-run-self-test", "install-target-selection-self-test", "installer-zero-args-self-test",
    "installer-path-contract-self-test", "installer-source-version-binding-self-test",
    "windows-fresh-path-oracle-self-test", "distribution-manifest-consistency-self-test",
    "rebuild-11983-reject-identity-self-test", "check-pr-review-convergence-self-test",
    "review-lease-self-test", "review-threads-inline-self-test", "worktree-manager-self-test",
    "worktree-hook-provisioning-self-test", "hookspath-isolation-self-test", "agent-preflight-self-test",
    "target-isolation-self-test", "parser-policy-self-test", "cargo-admitted-storage-self-test",
    "cargo-toolchain-guard-self-test", "release-turnkey-handoff-self-test", "fuzz-bounded-discovery-self-test",
    "ripr-lane-termination-classifier-self-test", "pr-plan-head-name-guard-self-test",
    "cargo-deny-unmatched-skip-self-test", "security-scan-receipt-self-test", "flake-extractor-contract-self-test",
}


def select():
    base, head = group_commits()
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    if event["merge_group"]["base_ref"] not in {"refs/heads/main", "refs/heads/master"}:
        raise ValueError("unexpected self-test group base")
    paths = [line for line in Path(POLICY).read_text().splitlines() if line and not line.startswith("#")]
    if not paths or any(p.startswith(("/", "!", ":")) or p != p.strip() for p in paths):
        raise ValueError("invalid self-test path policy")
    paths.extend((POLICY, WORKFLOW, ".github/workflows/ci-group.yml", "scripts/ci/self_test_group_scope.py",
                  "scripts/ci/test_self_test_group_scope.py", "scripts/ci/cpan_bounded_group.py",
                  "scripts/ci/facade_group_scope.py", "scripts/ci/required_merge_group_suites.py"))
    diff = subprocess.run(["git", "diff", "--quiet", "--no-renames", "--no-ext-diff", "--ignore-submodules=none",
                           base, head, "--", *(":(top,glob)" + p for p in paths)])
    if diff.returncode not in (0, 1):
        diff.check_returncode()
    return diff.returncode == 1


def checked_subject():
    sha = os.environ["GITHUB_SHA"]
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    group = event["merge_group"]
    base = group["base_sha"]
    run = os.environ["GITHUB_RUN_ID"]
    attempt = os.environ["GITHUB_RUN_ATTEMPT"]
    if (os.environ["GITHUB_EVENT_NAME"] != "merge_group" or event.get("action") != "checks_requested"
            or group["base_ref"] not in {"refs/heads/main", "refs/heads/master"}
            or not all(re.fullmatch(r"[0-9a-f]{40}", v) and v != "0" * 40 for v in (base, sha))
            or base == sha or group["head_sha"] != sha or not all(re.fullmatch(r"[1-9][0-9]*", v) for v in (run, attempt))
            or subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip() != sha):
        raise ValueError("self-test checkout does not match the group attempt")
    return f"{base}:{sha}:{run}:{attempt}"


def roster():
    # This runs inside the existing leaf that installs the repository's pinned PyYAML.
    import yaml
    checked_subject()
    jobs = yaml.safe_load(Path(WORKFLOW).read_bytes())["jobs"]
    edges = jobs[VERDICT]["needs"]
    leaves = set(jobs) - {VERDICT}
    if not CORE <= leaves or set(edges) != leaves or len(edges) != len(leaves):
        raise ValueError("CI gate self-test leaves differ from the complete protected verdict dependency graph")
    template = jobs["publish-dry-run-self-test"]
    for lane in leaves:
        job = jobs[lane]
        if (job.get("if") != template["if"] or job.get("outputs", {}).get("group_subject") != template["outputs"]["group_subject"]
                or job.get("continue-on-error", False) is not False
                or any(step.get("continue-on-error", False) is not False for step in job["steps"])):
            raise ValueError(f"{lane}: missing native entry guard, exact output, or unsuppressed result")
        checkouts = [step for step in job["steps"] if step.get("id") == "exact_checkout"]
        if len(checkouts) != 1 or checkouts[0].get("with", {}).get("ref") != "${{ github.sha }}":
            raise ValueError(f"{lane}: missing exact native checkout")
    return sorted(leaves)


def verdict(needs):
    expected = checked_subject()
    if os.environ["SELF_TEST_SUBJECT"] != expected:
        raise ValueError("self-test caller subject differs from this group attempt")
    leaves = json.loads(needs[ROSTER_JOB]["outputs"]["expected_leaves"])
    if (not isinstance(leaves, list) or not CORE <= set(leaves)
            or len(set(leaves)) != len(leaves) or set(leaves) != set(needs)):
        raise ValueError("self-test receipts differ from the complete roster")
    for lane in leaves:
        row = needs[lane]
        if row["result"] != "success" or row.get("outputs", {}).get("group_subject") != expected:
            raise ValueError(f"{lane}: successful proof for this group attempt is missing")
    return expected


def emit(name, value):
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as out:
        print(f"{name}={value}", file=out)


if __name__ == "__main__":
    if sys.argv[1:] == ["--roster"]:
        emit("leaves", json.dumps(roster(), separators=(",", ":")))
    elif sys.argv[1:] == ["--verdict"]:
        emit("group_subject", verdict(json.loads(os.environ["SELF_TEST_NEEDS"])))
    elif sys.argv[1:] == ["--verify"]:
        needs = json.loads(os.environ["NEEDS_JSON"])
        remaining = verify(needs, selector_env="SELF_TEST_SELECTOR", output="self_tests", lane="ci-gate-self-tests")
        print(json.dumps(remaining, separators=(",", ":")))
    elif not sys.argv[1:]:
        emit("selected", str(select()).lower())
    else:
        raise SystemExit("unexpected CI gate self-test argument")
