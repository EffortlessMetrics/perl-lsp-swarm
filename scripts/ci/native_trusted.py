"""Run the two advisory base-owned validators on G, never on a PR event.

Use the original Rust sources. Only their direct tooling dependencies are
needed, so the protected checkout never prepares its own product or xtask.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import tempfile
import sys

SOURCES = {
    "src/main.rs": "xtask/src/bin/semantic-close-containment.rs",
    "src/file_policy.rs": "xtask/src/tasks/file_policy.rs",
    "src/git_ancestry.rs": "xtask/src/git_ancestry.rs",
    "src/git_environment.rs": "xtask/src/git_environment.rs",
}
DEPENDENCIES = (
    "chrono",
    "clap",
    "color-eyre",
    "duct",
    "glob",
    "regex",
    "serde",
    "serde_json",
    "serde_yaml_ng",
    "sha2",
    "toml",
)
ENTRY = """
pub mod git_environment;
pub mod git_ancestry;
"""
EXACT_TREE = """
mod file_policy;
fn main() -> color_eyre::Result<()> {
    let arg = |i| std::env::args().nth(i).ok_or_else(|| color_eyre::eyre::eyre!("missing argument {i}"));
    file_policy::non_rust_exact_tree(
        std::path::Path::new("."), &arg(1)?, &arg(2)?, None,
        std::path::Path::new(&arg(3)?), Some(&arg(5)?), Some(&arg(4)?),
    )
}
"""


def invoke(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def build(base: Path, work: Path):
    """Project a subset of the trusted lock. Refuse any new source before build."""
    from queue_tool_build import build_tools

    (work / "src").mkdir()
    for target, source in SOURCES.items():
        (work / target).write_bytes((base / source).read_bytes())
    (work / "src/lib.rs").write_text(ENTRY)
    (work / "src/exact_tree.rs").write_text(EXACT_TREE)
    return build_tools(
        base,
        work,
        dependencies=DEPENDENCIES,
        binaries={"containment": "src/main.rs", "exact-tree": "src/exact_tree.rs"},
    )


def security_selected(paths):
    baseline = ".ci/workflow-security-baseline.json"
    script = "scripts/ci/workflow_security_ratchet.py"
    return any(
        p.startswith((".github/workflows/", ".github/actions/"))
        or p in {baseline, script, "scripts/ci/test_workflow_security_ratchet.py"}
        for p in paths
    )


def workflow_security(trusted, output, paths):
    if not security_selected(paths):
        return
    baseline = ".ci/workflow-security-baseline.json"
    script = "scripts/ci/workflow_security_ratchet.py"
    for mode, authority in (("check", trusted), ("validate-baseline", Path.cwd())):
        invoke(
            sys.executable,
            "-IB",
            trusted / script,
            mode,
            "--root",
            Path.cwd(),
            "--baseline",
            authority / baseline,
            "--baseline-root",
            authority,
            "--report",
            output / f"workflow-security-{mode}.json",
            cwd=trusted,
        )


def exact_event(subject):
    """Retain the single-edge parent guard and prove every parent on a stacked group."""
    base, head = subject["base"], subject["head"]
    actual = subprocess.check_output(
        ["git", "rev-list", "--first-parent", "--parents", "--reverse", f"{base}..{head}"],
        text=True,
    ).splitlines()
    expected = []
    parent = base
    for member in subject["members"]:
        commit = member["commit"]
        expected.append(f"{commit} {parent}")
        parent = commit
    if not expected or actual != expected or parent != head:
        raise ValueError("missing or foreign native group edge")
    # The base evaluator's merge_group mode requires exactly one parent edge.
    # In a stack we check the whole chain above and keep its B..G policy diff.
    return "merge_group" if len(actual) == 1 else "native_queue_stack"


def validate_containment(record, member, repo):
    """Compare CP00's independent live REST snapshot with this member of G."""
    snapshot = record["subject_snapshot"]
    codes = ("PASS_NOT_APPLICABLE", "PASS_NO_HIGH_CONFIDENCE_CONTRADICTION")
    if not (
        record["schema_version"] == "semantic_close_containment_report.v1"
        and record["repository"].casefold() == repo.casefold()
        and record["pull_request_number"] == member["number"]
        and record["posture"] == "PASS"
        and record["aggregate_code"] in codes
        and all(row["code"] in codes for row in record["rows"])
        and snapshot["source"] == "pulls_api"
        and snapshot["event_head_sha"] == snapshot["head_sha"] == member["head"]
        and snapshot["title_body_sha256"] == member["title_body_sha256"]
    ):
        raise ValueError("CP00 verdict or live title/body snapshot changed")


def validate_tree(record, subject, event_name):
    base, head = subject["base"], subject["head"]
    if (
        record["outcome"] != "pass"
        or record["event_name"] != event_name
        or (
            record["base_sha"],
            record["subject_sha"],
            record["evaluator_commit"],
            record["subject_tree_sha"],
        )
        != (base, head, base, subject["tree"])
    ):
        raise ValueError("exact-tree evaluator returned a different subject")


def evaluate(subject, output: Path, token: str, paths):
    """The base is a separate worktree. Read G only via its immutable object."""
    base, head = subject["base"], subject["head"]
    event_name = exact_event(subject)
    with tempfile.TemporaryDirectory(dir=os.environ["RUNNER_TEMP"]) as scratch:
        root = Path(scratch)
        trusted = root / "base"
        invoke("git", "worktree", "add", "--detach", "--quiet", trusted, base)
        try:
            workflow_security(trusted, output, paths)
            tools = build(trusted, root)
            repo = os.environ["GITHUB_REPOSITORY"]
            receipt = output / "non-rust.json"
            invoke(tools / "exact-tree", base, head, receipt, repo, event_name, cwd=trusted)
            record = json.loads(receipt.read_text())
            validate_tree(record, subject, event_name)
            for member in subject["members"]:
                event = root / "locator.json"
                repository = {"full_name": repo}
                event.write_text(
                    json.dumps(
                        {
                            "repository": repository,
                            "pull_request": {
                                "number": member["number"],
                                "head": {"sha": member["head"]},
                                "base": {"repo": repository},
                            },
                        }
                    )
                )
                report = output / f"cp00-{member['number']}.json"
                with report.open("xb") as stream:
                    invoke(
                        tools / "containment",
                        "--event",
                        event,
                        "--format",
                        "json",
                        cwd=trusted,
                        env={**os.environ, "GH_TOKEN": token},
                        stdout=stream,
                    )
                validate_containment(json.loads(report.read_bytes()), member, repo)
        finally:
            invoke("git", "worktree", "remove", "--force", trusted)
