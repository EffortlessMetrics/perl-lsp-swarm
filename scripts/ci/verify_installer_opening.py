"""Recheck the single pre-reviewed #19326 installation opening using read-only GitHub data."""

import datetime
import json
import os
from pathlib import Path
import re
import subprocess
from urllib.parse import urlencode

REPO = "EffortlessMetrics/perl-lsp-swarm"
REPO_ID = 1244101844
BASE = "c0f1524410e458fc11ecfcec447d89f3155cb3bd"
BRANCH_PREFIX = "codex/19326-native-queue-bootstrap-"
ISSUE = "https://github.com/" + REPO + "/issues/19326"
REVIEWER_ID = 15812269
REVIEWER_NODE = "MDQ6VXNlcjE1ODEyMjY5"
REVIEW = re.compile(r"^<!-- installer-review: " + re.escape(ISSUE) + r"#issuecomment-([1-9][0-9]{0,18}) -->$", re.M)
OID = re.compile(r"(?!0{40}$)[0-9a-f]{40}")


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def github(path):
    data = subprocess.check_output(["gh", "api", "repos/" + REPO + "/" + path], timeout=20)
    return json.loads(data)


def instant(text):
    return datetime.datetime.strptime(text, "%Y-%m-%dT%H:%M:%SZ")


def verify(event, env, get):
    number = event["number"]
    pr = event["pull_request"]
    head, preview = pr["head"]["sha"], env["GITHUB_SHA"]
    require(env["GITHUB_EVENT_NAME"] == "pull_request" and event["action"] == "opened"
            and env["GITHUB_RUN_ATTEMPT"] == "1"
            and env["GITHUB_REPOSITORY"] == REPO and env["GITHUB_REPOSITORY_ID"] == str(REPO_ID)
            and event["repository"]["id"] == REPO_ID and event["repository"]["full_name"] == REPO
            and type(number) is int and number > 0 and env["GITHUB_REF"] == f"refs/pull/{number}/merge"
            and OID.fullmatch(head) and OID.fullmatch(preview)
            and len({BASE, head, preview}) == 3, "wrong installation event or subject")
    branch = BRANCH_PREFIX + head
    matches = REVIEW.findall(pr["body"] or "")
    require(len(matches) == 1, "expected exactly one pre-opening issue review link")
    review_id = int(matches[0])
    review = get(f"issues/comments/{review_id}")
    issued = review["created_at"]
    require(review["id"] == review_id and review["html_url"] == f"{ISSUE}#issuecomment-{review_id}"
            and review["issue_url"] == "https://api.github.com/repos/" + REPO + "/issues/19326"
            and review["user"]["type"] == "User" and review["user"]["id"] == REVIEWER_ID
            and review["user"]["node_id"] == REVIEWER_NODE and review["author_association"] in ("MEMBER", "OWNER")
            and issued == review["updated_at"] and instant(issued) < instant(pr["created_at"])
            and review["body"] == f"Approve native queue installer v1\nrepository {REPO_ID}\nbase {BASE}\nhead {head}",
            "missing or changed coordinator review for this installation head")
    history = get("pulls?" + urlencode({"state": "all", "base": "main",
                                        "head": f"EffortlessMetrics:{branch}", "per_page": 2}))
    require([row["node_id"] for row in history] == [pr["node_id"]], "reused installation opening")
    changes = get(f"issues/{number}/timeline?per_page=100")
    require(isinstance(changes, list) and len(changes) < 100
            and all(row["event"] not in {"closed", "reopened", "convert_to_draft", "ready_for_review",
                                         "base_ref_changed", "head_ref_force_pushed", "head_ref_deleted",
                                         "head_ref_restored"} for row in changes),
            "superseded installation opening or incomplete timeline")
    main = get("branches/main")
    require(main["protected"] is True and main["name"] == "main"
            and main["commit"]["sha"] == BASE, "protected main moved")
    parents = get("git/commits/" + preview)
    require(parents["sha"] == preview and [p["sha"] for p in parents["parents"]] == [BASE, head],
            "preview is not the exact base/head integration")
    # Finish with the live PR, after the review, history and commit reads.
    live = get(f"pulls/{number}")
    for record in (pr, live):
        require(record["number"] == number and record["node_id"] == pr["node_id"] and bool(pr["node_id"])
                and record["state"] == "open" and record["draft"] is False
                and record["created_at"] == pr["created_at"] and REVIEW.findall(record["body"] or "") == matches
                and all(record[k]["repo"]["id"] == REPO_ID and record[k]["repo"]["full_name"] == REPO
                        for k in ("base", "head"))
                and record["base"]["ref"] == "main" and record["base"]["sha"] == BASE
                and record["head"]["ref"] == branch and record["head"]["sha"] == head
                and record["merge_commit_sha"] == preview, "stale or foreign installation PR")
    return BASE, head, preview


if __name__ == "__main__":
    subject = verify(json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes()), os.environ, github)
    print("Verified installation B/H/P", *subject)
