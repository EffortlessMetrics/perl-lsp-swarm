#!/usr/bin/env python3
"""Evaluate-only installation probe for the reviewed parser-driver foundation."""

import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = "EffortlessMetrics/perl-lsp-swarm"
REPO_ID = 1244101844
BASE = "725f865198ec968408106ca7ac74046f7d6f6165"
HEAD = "fac709db01c9e801f5bdadf1ef17e60944807420"
TREE = "54b6a0fd19395aec2150b280c4d47e3fd42cd8fd"
FILES = {
    ".ci/parser-integration-targets.lock.json": "751f29e3e2ac64575007ad02f7fdd194c1c18be5",
    ".ci/gate-policy.yaml": "74750e88cd1d00ad86b62d243deef5b5c40ab853",
    ".ci/parser-integration-targets.json": "95c2edb8ec6b7e2d63da32f3ed3d772171725c26",
    "scripts/ci/run_parser_integration.py": "4075c8725d3739bae0ba1624082f4f7924a12641",
    "scripts/ci/test_run_parser_integration.py": "5e5c8d3ca53b5250500882e721078ae02ecd8eae",
}
SHA = re.compile("[0-9a-f]{40}")
QUEUE = re.compile(r"refs/heads/gh-readonly-queue/main/pr-([1-9][0-9]*)-([0-9a-f]{7,40})")
MEMBERS = """
query($number:Int!) {
  repository(owner:"EffortlessMetrics",name:"perl-lsp-swarm") {
    pullRequest(number:$number) {
      mergeQueueEntry {
        id
        mergeQueue { entries(first:2) {
          totalCount nodes { id pullRequest { number headRefOid } }
        } }
      }
    }
  }
}
"""


def require(ok, message):
    if not ok:
        raise ValueError(message)


def api(path, *args):
    # Fixed GH_HOST and repository. Never print headers, response bodies or credentials.
    result = subprocess.run(["gh", "api", "--hostname", "github.com", path, *args],
                            capture_output=True, timeout=15, check=False)
    require(result.returncode == 0, "GitHub identity lookup failed")
    return json.loads(result.stdout)


def identity(env, event, read):
    require(env["GITHUB_REPOSITORY"] == REPO and env["GITHUB_REPOSITORY_ID"] == str(REPO_ID)
            and event["repository"]["id"] == REPO_ID, "repository mismatch")
    require(SHA.fullmatch(env["GITHUB_SHA"]), "invalid event SHA")
    require(read(f"repos/{REPO}/branches/main")["commit"]["sha"] == BASE, "base moved")
    phase = env["GITHUB_EVENT_NAME"]
    group = phase == "merge_group"
    if group:
        g = event["merge_group"]
        match = QUEUE.fullmatch(g["head_ref"])
        require(event["action"] == "checks_requested" and match and g["head_ref"] == env["GITHUB_REF"]
                and g["base_ref"] == "refs/heads/main" and g["base_sha"] == BASE
                and g["head_sha"] == env["GITHUB_SHA"], "group event mismatch")
        number = int(match[1])
    else:
        require(phase == "pull_request" and event["action"] in {"opened", "synchronize", "reopened"},
                "unsupported admission event")
        number = event["number"]
        require(type(number) is int and number > 0 and env["GITHUB_REF"] == f"refs/pull/{number}/merge",
                "PR preview ref mismatch")
    pr = read(f"repos/{REPO}/pulls/{number}")
    head = pr["head"]["sha"]
    require(pr["number"] == number and pr["state"] == "open" and SHA.fullmatch(head)
            and pr["head"]["repo"]["id"] == REPO_ID and pr["base"]["repo"]["id"] == REPO_ID
            and pr["base"]["ref"] == "main" and pr["base"]["sha"] == BASE, "current PR mismatch")
    subject = {"phase": phase, "repository_id": REPO_ID, "number": number, "base": BASE,
               "head": head, "subject": env["GITHUB_SHA"], "run": env["GITHUB_RUN_ID"],
               "attempt": env["GITHUB_RUN_ATTEMPT"]}
    if not group:
        require(event["pull_request"]["head"]["sha"] == head and event["pull_request"]["base"]["sha"] == BASE
                and pr["merge_commit_sha"] == env["GITHUB_SHA"], "stale PR head or preview")
        return subject

    require(head == HEAD and pr["draft"] is False and env["GITHUB_SHA"] not in {HEAD, BASE},
            "unsupported singleton")
    ref = g["head_ref"].removeprefix("refs/")
    require(read(f"repos/{REPO}/git/ref/{ref}")["object"]["sha"] == g["head_sha"], "stale group ref")
    commit = read(f"repos/{REPO}/git/commits/{g['head_sha']}")
    require(commit["sha"] == g["head_sha"] and [p["sha"] for p in commit["parents"]] == [BASE]
            and commit["tree"]["sha"] == TREE, "unreviewed group tree or parent")
    data = read("graphql", "-f", f"query={MEMBERS}", "-F", f"number={number}")
    require(not data.get("errors"), "queue query failed")
    entry = data["data"]["repository"]["pullRequest"]["mergeQueueEntry"]
    require(entry and entry["id"], "missing queue entry")
    members = entry["mergeQueue"]["entries"]
    expected = {"id": entry["id"], "pullRequest": {"number": number, "headRefOid": HEAD}}
    require(members["totalCount"] == 1 and members["nodes"] == [expected], "queue membership changed")
    return dict(subject, tree=TREE, entry=entry["id"])


def parser_driver():
    # The reviewed group's root tree fixes every selected blob. Run identical bytes from
    # the separately pinned policy checkout in an empty directory without Actions credentials.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        target = root / "scripts/ci"
        for name, oid in FILES.items():
            data = (Path(__file__).resolve().parents[2] / name).read_bytes()
            header = ("blob " + str(len(data))).encode() + b"\0"
            require(hashlib.sha1(header + data).hexdigest() == oid, "foundation source mismatch")
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_bytes(data)
        proc = subprocess.run([sys.executable, "-IB", str(target / "test_run_parser_integration.py")],
                              cwd=root, env={"HOME": directory, "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8"},
                              capture_output=True, text=True, timeout=35)
        require(proc.returncode == 0 and re.search(r"\nRan 35 tests in [0-9.]+s\n\nOK\s*\Z", proc.stderr),
                "parser-driver obligations incomplete or failed")
        return {"parser_driver_tests": 35}


def run(mode, receipt, env, event, read=api, suite=parser_driver):
    subject = identity(env, event, read)
    expected = {"head_current": True} if subject["phase"] == "pull_request" else {"parser_driver_tests": 35}
    if mode == "verify":
        require(env.get("EXECUTION_OUTCOME") == "success", "upstream execution failed or skipped")
        require(json.loads(receipt.read_bytes()) == {"subject": subject, "results": expected},
                "receipt mismatch")
    elif mode == "execute":
        results = {"head_current": True} if subject["phase"] == "pull_request" else suite()
        require(results == expected, "missing selected evidence")
        with receipt.open("x") as output:
            json.dump({"subject": subject, "results": results}, output, sort_keys=True)
    else:
        raise ValueError("unknown operation")


if __name__ == "__main__":
    try:
        run(sys.argv[1], Path(sys.argv[2]), os.environ, json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes()))
    except (ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError, IndexError) as exc:
        print("Independent setup probe refused:", type(exc).__name__, file=sys.stderr)
        sys.exit(1)
