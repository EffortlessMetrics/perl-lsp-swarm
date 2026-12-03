"""Select editor workflows on the native group and verify their same-run job results."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess


LANES = (
    "ux-regression-gate",
    "corpus-windows-reparse-proof",
    "vim-hermetic-host",
    "vscode-managed-binary-smoke",
    "vscode-current-source-linux-smoke",
    "vscode-installed-first-hour-windows",
    "dap-editor-transport",
    "dap-scorecard",
    "zed-integration-candidate",
    "emacs-train-context-contract",
    "emacs-train-packet-contract",
    "vscode-prebuilt-payload-adapter",
)
POLICY = Path(".ci/editor-clients/group-paths")


def selected(base, group):
    result = {}
    for lane in LANES:
        policy = POLICY / (lane + ".paths")
        paths = policy.read_text(encoding="utf-8").splitlines()
        if not paths or any(not p or p.startswith(("/", "!", ":")) or p != p.strip() for p in paths):
            raise ValueError(f"invalid positive path filters in {policy}")
        # Changes to the selector and the caller exercise every route. A changed
        # lane inventory must exercise its own job, even if it removes a pattern.
        paths.extend((str(policy), "scripts/ci/editor_group_scope.py", ".github/workflows/ci.yml", ".github/workflows/ci-group.yml"))
        status = subprocess.run([
            "git", "diff", "--quiet", "--no-renames", "--no-ext-diff", "--ignore-submodules=none",
            base, group, "--", *(":(top,glob)" + path for path in paths),
        ])
        if status.returncode not in (0, 1):
            status.check_returncode()
        result[lane] = status.returncode == 1
    return result


def remaining_needs(needs):
    """Consume only validated editor results. Preserve every other aggregate dependency."""
    api = needs["public-api-pr"]
    event = os.environ["GITHUB_EVENT_NAME"]
    if event == "merge_group":
        group = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
        sha = os.environ["GITHUB_SHA"]
        base = group["merge_group"]["base_sha"]
        run = os.environ["GITHUB_RUN_ID"]
        attempt = os.environ["GITHUB_RUN_ATTEMPT"]
        if (not isinstance(base, str) or not re.fullmatch(r"[0-9a-f]{40}", base)
                or base in ("0" * 40, sha)
                or not all(re.fullmatch(r"[1-9][0-9]*", value) for value in (run, attempt))):
            raise ValueError("invalid native group base, run or attempt")
        expected = f"{base}:{sha}:{run}:{attempt}"
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
        if (group.get("action") != "checks_requested" or not re.fullmatch(r"[0-9a-f]{40}", sha)
                or head != sha or group["merge_group"]["head_sha"] != sha or api["result"] != "success"
                or api["outputs"]["tested_sha"] != sha
                or api["outputs"].get("perimeter_subject") != expected):
            raise ValueError("editor selection did not succeed on this checked-out group")
        # The full-history selector checked B, G and ancestry. Reuse its exhaustive
        # decision so the two-minute aggregate need not fetch another copy of B.
        decisions = json.loads(api["outputs"]["editor_lanes"])
        if not isinstance(decisions, dict) or set(decisions) != set(LANES) or any(
            type(value) is not bool for value in decisions.values()
        ):
            raise ValueError("incomplete editor selection on the native group")
    elif event in {"pull_request", "workflow_dispatch"} and api["result"] == "skipped":
        decisions = dict.fromkeys(LANES, False)
        # The PR/manual caller omits this group-only dependency. If a caller
        # supplies it, the same skipped-result requirement still applies.
        if "corpus-windows-reparse-proof" not in needs:
            del decisions["corpus-windows-reparse-proof"]
    else:
        raise ValueError(f"unexpected editor selector result on {event}")
    for lane, chosen in decisions.items():
        required = "success" if chosen else "skipped"
        if needs[lane]["result"] != required:
            raise ValueError(f"{lane}: expected {required}, found {needs[lane]['result']}")
        if (chosen and lane == "corpus-windows-reparse-proof"
                and needs[lane].get("outputs", {}).get("group_subject") != expected):
            raise ValueError(f"{lane}: missing or stale native group attempt")
    return {key: row for key, row in needs.items() if key not in LANES and key != "public-api-pr"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify", action="store_true")
    args = parser.parse_args()
    if args.verify:
        key, result = "remaining_needs", remaining_needs(json.loads(os.environ["EDITOR_NEEDS"]))
    else:
        from scripts.ci.facade_group_scope import group_commits
        key, result = "selected", selected(*group_commits())
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
        print(key + "=" + json.dumps(result, separators=(",", ":")), file=output)


if __name__ == "__main__":
    main()
