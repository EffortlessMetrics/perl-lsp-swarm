"""Select PR control suites by their owned path filters on the exact native queue subject."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile



# These Linux jobs have only a checkout followed by ordinary Bash steps. Reuse
# their source commands on the existing full-history Compile runner. Other
# suites keep their original toolchain actions, OS and job boundaries.
LOCAL = frozenset("""
active-authority-contract agent-authority-status composite-action-contracts
issue-mutation-readback-contract legacy-authority-banners reload-lifecycle-authority
review-disposition-replay review-receipt-retirement worked-lane-corpus
""".split())
CALLED = frozenset("""
agent-flow-control-plane authority-transfer-graph critic-rule-proof dap-protocol-authority
dist-shadow docs-pr-build droid-security-boundary generated-status-contract
installer-bootstrap-contract installer-checksum-contract installer-powershell-checksum-contract
installer-termux-contract issue-controller-train-contract lsp-318-claim-guard minimax-agent-compile-check
policy-validators portable-contract-tools release-settings-closeout rolling-installed-public-beta-observation
security-reconciliation standalone-contract-tests validate-ci-lane-history workflow-contracts-advisory workflow-policy
""".split())
PREFIX = "pr-portfolio-"


def require(value, reason):
    if not value:
        raise ValueError(reason)


def git(*argv, cwd=None):
    return subprocess.check_output(["git", *argv], cwd=cwd)


def workflow(ref, name):
    import yaml

    return yaml.safe_load(git("show", f"{ref}:.github/workflows/{name}.yml"))


def path_pattern(pattern):
    # The governed trigger sets use literals, * and **. Refuse a newly
    # introduced glob primitive until its GitHub matching semantics are tested.
    require(isinstance(pattern, str) and pattern and not re.search(r"[!\[\]?+\\]", pattern),
            f"unsupported PR trigger pattern {pattern!r}")
    return re.compile("".join({"**/": "(?:.*/)?", "**": ".*", "*": "[^/]*"}.get(
        token, re.escape(token)) for token in re.split(r"(\*\*/|\*\*|\*)", pattern)))


def selection(base, group, names=LOCAL | CALLED):
    changes = git("diff", "--no-renames", "--no-ext-diff", "--ignore-submodules=none",
                  "--name-only", "-z", base, group, "--").split(b"\0")
    paths = [os.fsdecode(raw) for raw in changes if raw]
    chosen = set()
    for name in sorted(names):
        for ref in (base, group):
            doc = workflow(ref, name)
            trigger = doc.get(True, doc.get("on"))["pull_request"]
            require(isinstance(trigger, dict) and isinstance(trigger.get("paths"), list)
                    and trigger["paths"] and "paths-ignore" not in trigger, f"invalid paths for {name}")
            patterns = [path_pattern(p) for p in trigger["paths"]]
            if any(pattern.fullmatch(path) for pattern in patterns for path in paths):
                chosen.add(name)
    return sorted(chosen)


def subject():
    from scripts.ci.facade_group_scope import group_commits

    base, group = group_commits()
    return base, group, ":".join((base, group, os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_RUN_ATTEMPT"]))


def local_commands(doc):
    require(doc.get("permissions") == {"contents": "read"} and not doc.get("env") and not doc.get("defaults"),
            "local workflow requires its own runner environment")
    for name, job in doc["jobs"].items():
        require(job.get("runs-on") == "ubuntu-24.04" and not any(key in job for key in
                ("needs", "env", "container", "services", "strategy", "permissions", "defaults", "continue-on-error")),
                f"unsupported local job {name}")
        checkout, *steps = job["steps"]
        require(checkout.get("uses") == "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
                and set(checkout) <= {"uses", "name", "with"} and set(checkout.get("with", {})) <= {"fetch-depth", "persist-credentials"},
                f"unsupported local checkout {name}")
        require(steps and all(set(step) <= {"name", "run"} and isinstance(step.get("run"), str)
                              and "${{" not in step["run"] for step in steps), f"unsupported local steps {name}")
        yield [step["run"] for step in steps]


def run_local(base, group):
    selected = selection(base, group, LOCAL)
    if not selected:
        return
    require(git("rev-parse", "--is-shallow-repository").strip() == b"false"
            and git("rev-parse", "refs/remotes/origin/main").decode().strip() == base,
            "full history at the exact main base required")
    failed = []
    for name in selected:
        for commands in local_commands(workflow(group, name)):
            with tempfile.TemporaryDirectory() as tmp:
                checkout = Path(tmp) / "group"
                git("worktree", "add", "--quiet", "--detach", str(checkout), group)
                try:
                    for command in commands:
                        if subprocess.run(["bash", "-e", "-o", "pipefail", "-c", command], cwd=checkout).returncode:
                            failed.append(name)
                            break
                finally:
                    git("worktree", "remove", "--force", str(checkout))
    require(not failed, f"native PR contracts failed: {failed}")


def verify(needs, expected):
    scope = needs["public-api-pr"]
    require(scope["result"] == "success" and scope["outputs"]["pr_portfolio_subject"] == expected, "missing group path selection")
    selected = json.loads(scope["outputs"]["pr_portfolio"])
    require(isinstance(selected, list) and selected == sorted(set(selected)) and set(selected) <= CALLED,
            "invalid group path selection")
    require({key[len(PREFIX):] for key in needs if key.startswith(PREFIX)} == CALLED, "incomplete native call roster")
    for name in CALLED:
        row = needs[PREFIX + name]
        if name in selected:
            require(row["result"] == "success" and row["outputs"].get("subject") == expected,
                    f"missing current native result from {name}")
        else:
            require(row["result"] == "skipped" and not row["outputs"].get("subject"), f"unexpected native job {name}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=("select", "local", "verify"))
    command = parser.parse_args().command
    if command == "verify":
        verify(json.loads(os.environ["PORTFOLIO_NEEDS"]), os.environ["SUBJECT"])
    else:
        base, group, identity = subject()
        if command == "local":
            run_local(base, group)
        else:
            selected = selection(base, group, CALLED)
            with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf8") as output:
                print("selected=" + json.dumps(selected, separators=(",", ":")), file=output)
                print("subject=" + identity, file=output)
