"""Select PR control suites by their owned path filters on the exact native queue subject."""
import argparse
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
from time import monotonic


# These Linux jobs have only a checkout followed by ordinary Bash steps. Reuse
# their source commands on the full-history selector runner. Other
# suites keep their original toolchain actions, OS and job boundaries.
LOCAL = frozenset("""
active-authority-contract agent-authority-status composite-action-contracts
issue-mutation-readback-contract legacy-authority-banners reload-lifecycle-authority
review-disposition-replay review-receipt-retirement worked-lane-corpus
""".split())
CALLED = frozenset("""
agent-flow-control-plane authority-transfer-graph ci-gate-self-tests critic-rule-proof dap-protocol-authority
dist-shadow docs-pr-build droid-security-boundary generated-status-contract
installer-bootstrap-contract installer-checksum-contract installer-powershell-checksum-contract
installer-termux-contract issue-controller-train-contract lsp-318-claim-guard minimax-agent-compile-check
policy-validators portable-contract-tools release-settings-closeout rolling-installed-public-beta-observation
security-reconciliation standalone-contract-tests validate-ci-lane-history workflow-contracts-advisory workflow-policy
corpus-windows-reparse-proof dap-editor-transport dap-scorecard
emacs-train-context-contract emacs-train-packet-contract publish-dry-run
release-history sublime-package-contract vim-hermetic-host
vscode-prebuilt-payload-adapter zed-integration-candidate ux-regression-gate
vscode-installed-first-hour-windows
ci-security dependency-review post-merge-corpus-ratchet sublime-real-host
vscode-current-source-linux-smoke vscode-managed-binary-smoke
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
        token, re.escape(token)) for token in re.split(r"(\*\*/|\*\*|\*)", pattern)), re.DOTALL)


def selection(base, group, names=LOCAL | CALLED, protected=None):
    # With a queued predecessor, the event base can already contain changes
    # that still need qualification before main gains them.
    bases = list(dict.fromkeys((protected or base, base)))
    paths = set()
    for earlier in bases:
        changes = git("diff", "--no-renames", "--no-ext-diff", "--ignore-submodules=none",
                      "--name-only", "-z", earlier, group, "--").split(b"\0")
        paths.update(os.fsdecode(raw) for raw in changes if raw)
    chosen = set()
    for name in sorted(names):
        for ref in (*bases, group):
            doc = workflow(ref, name)
            trigger = doc.get(True, doc.get("on"))["pull_request"]
            require(isinstance(trigger, dict) and isinstance(trigger.get("paths"), list)
                    and trigger["paths"] and "paths-ignore" not in trigger, f"invalid paths for {name}")
            patterns = [path_pattern(p) for p in trigger["paths"]]
            if any(pattern.fullmatch(path) for pattern in patterns for path in paths):
                chosen.add(name)
    return sorted(chosen)


def subject():
    env = os.environ
    event = json.loads(Path(env["GITHUB_EVENT_PATH"]).read_bytes())
    group = event["merge_group"]
    base, head = group["base_sha"], group["head_sha"]
    run, attempt = env["GITHUB_RUN_ID"], env["GITHUB_RUN_ATTEMPT"]
    require(env["GITHUB_EVENT_NAME"] == "merge_group" and event["action"] == "checks_requested"
            and group["base_ref"] == "refs/heads/main" and group["head_ref"] == env["GITHUB_REF"]
            and group["head_ref"].startswith("refs/heads/gh-readonly-queue/main/")
            and all(re.fullmatch(r"[0-9a-f]{40}", sha) and sha != "0"*40 for sha in (base, head))
            and base != head and head == env["GITHUB_SHA"]
            and all(re.fullmatch(r"[1-9][0-9]*", n) for n in (run, attempt)), "wrong native group event")
    require(git("rev-parse", "HEAD").decode().strip() == head
            and git("rev-parse", "--verify", base + "^{commit}").decode().strip() == base,
            "unavailable native group base or wrong checkout")
    subprocess.run(["git", "merge-base", "--is-ancestor", base, head], check=True)
    return base, head, ":".join((base, head, run, attempt))


def local_commands(doc):
    require(doc.get("permissions") == {"contents": "read"} and not doc.get("env") and not doc.get("defaults"),
            "local workflow requires its own runner environment")
    for name, job in doc["jobs"].items():
        require(job.get("runs-on") == "ubuntu-24.04" and not any(key in job for key in
                ("if", "needs", "env", "container", "services", "strategy", "permissions", "defaults", "continue-on-error")),
                f"unsupported local job {name}")
        checkout, *steps = job["steps"]
        require(checkout.get("uses") == "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
                and set(checkout) <= {"uses", "name", "with"} and set(checkout.get("with", {})) <= {"fetch-depth", "persist-credentials"},
                f"unsupported local checkout {name}")
        require(steps and all(set(step) <= {"name", "run"} and isinstance(step.get("run"), str)
                              and "${{" not in step["run"] for step in steps), f"unsupported local steps {name}")
        minutes = job.get("timeout-minutes", 360)
        require(type(minutes) is int and 0 < minutes <= 360, f"unsupported local job timeout for {name}")
        yield minutes * 60, [step["run"] for step in steps]


def protected_main(base):
    protected = git("rev-parse", "--verify", "refs/remotes/origin/main^{commit}").decode().strip()
    subprocess.run(["git", "merge-base", "--is-ancestor", protected, base], check=True)
    return protected


def run_local(base, group, protected=None):
    protected = protected or protected_main(base)
    selected = selection(base, group, LOCAL, protected)
    if not selected:
        return
    require(git("rev-parse", "--is-shallow-repository").strip() == b"false"
            and git("rev-parse", "refs/remotes/origin/main").decode().strip() == protected,
            "full history at the exact main base required")
    failed = []
    for name in selected:
        for timeout, commands in local_commands(workflow(group, name)):
            deadline = monotonic() + timeout
            with tempfile.TemporaryDirectory() as tmp:
                checkout = Path(tmp) / "group"
                git("worktree", "add", "--quiet", "--detach", str(checkout), group)
                try:
                    for command in commands:
                        remaining = deadline - monotonic()
                        if remaining <= 0:
                            failed.append(f"{name} (timed out)")
                            break
                        with subprocess.Popen(["bash", "-e", "-o", "pipefail", "-c", command],
                                              cwd=checkout, start_new_session=True) as step:
                            try:
                                status = step.wait(timeout=remaining)
                            except subprocess.TimeoutExpired:
                                # Stop the shell and any children before removing its checkout.
                                try:
                                    os.killpg(step.pid, signal.SIGKILL)
                                except ProcessLookupError:
                                    pass
                                failed.append(f"{name} (timed out)")
                                break
                        if status:
                            failed.append(name)
                            break
                finally:
                    git("worktree", "remove", "--force", str(checkout))
    require(not failed, f"native PR contracts failed: {failed}")


def verify(needs, expected):
    parts = expected.split(":")
    require(len(parts) == 4 and parts[0] != parts[1]
            and all(re.fullmatch(r"[0-9a-f]{40}", sha) and sha != "0" * 40 for sha in parts[:2])
            and all(re.fullmatch(r"[1-9][0-9]*", n) for n in parts[2:]), "invalid native subject")
    scanner = needs["workflow-security-group"]
    require(scanner["result"] == "success" and scanner["outputs"].get("subject") == expected,
            "missing current native workflow security result")
    scope = needs["select"]
    require(scope["result"] == "success" and scope["outputs"]["pr_portfolio_subject"] == expected, "missing group path selection")
    selected = json.loads(scope["outputs"]["pr_portfolio"])
    require(isinstance(selected, list) and selected == sorted(set(selected)) and set(selected) <= CALLED,
            "invalid group path selection")
    require({key[len(PREFIX):] for key in needs if key.startswith(PREFIX)} == CALLED, "incomplete native call roster")
    sarif = None
    for name in CALLED:
        row = needs[PREFIX + name]
        field = "scan_subject" if name == "ci-security" else "subject"
        if name in selected:
            require(row["result"] == "success" and row["outputs"].get(field) == expected,
                    f"missing current native result from {name}")
            if name == "dependency-review":
                policy = scope["outputs"].get("protected_main")
                require(isinstance(policy, str) and re.fullmatch(r"[0-9a-f]{40}", policy)
                        and policy != "0" * 40 and row["outputs"].get("policy_sha") == policy,
                        "dependency review used a different protected policy or comparison base")
            if name == "ci-security":
                sarif_id = row["outputs"].get("sarif_artifact_id")
                digest = row["outputs"].get("sarif_sha256")
                require(row["outputs"].get("sarif_subject") == expected
                        and isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest)
                        and isinstance(sarif_id, str) and re.fullmatch(r"[1-9][0-9]{0,19}", sarif_id)
                        and row["outputs"].get("publication_state") == "awaiting_protected_publisher",
                        "native security scans have no current SARIF artifact awaiting publication")
                sarif = (sarif_id, digest)
        else:
            require(row["result"] == "skipped" and not any(row["outputs"].values()),
                    f"unexpected native job {name}")
    return sarif


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=("select", "local", "verify"))
    command = parser.parse_args().command
    if command == "verify":
        sarif = verify(json.loads(os.environ["PORTFOLIO_NEEDS"]), os.environ["SUBJECT"])
        if sarif:
            artifact_id, digest = sarif
            with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf8") as summary:
                print(f"Native dependency security scans completed. SARIF artifact `{artifact_id}` "
                      f"(file SHA-256 `{digest}`) "
                      "awaits publication to GitHub code scanning by a protected publisher.", file=summary)
    else:
        base, group, identity = subject()
        if command == "local":
            run_local(base, group, protected_main(base))
        else:
            protected = protected_main(base)
            selected = selection(base, group, CALLED, protected)
            with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf8") as output:
                print("selected=" + json.dumps(selected, separators=(",", ":")), file=output)
                print("subject=" + identity, file=output)
                print("protected_main=" + protected, file=output)
