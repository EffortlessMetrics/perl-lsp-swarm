#!/usr/bin/env python3
"""Verify a one-use maintainer request for an exact product PR preview."""
import json
import os
import re
import subprocess
from pathlib import Path
from urllib.parse import quote

REPO = "EffortlessMetrics/perl-lsp-swarm"
ID = 1244101844
STOCK = "c0f1524410e458fc11ecfcec447d89f3155cb3bd"
INSTALL = 19705
INSTALL_BRANCH = "ci/19326-native-qualification-source"
ROUTES = {"ci.yml", "em-ci-routed-rust.yml", "ripr.yml"}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def api(path):
    return json.loads(subprocess.check_output(["gh", "api", "repos/" + REPO + "/" + path]))


def verify(env, event, get):
    actor = env["GITHUB_ACTOR"]
    n = event["number"]
    pr = event["pull_request"]
    b, h, p = pr["base"]["sha"], pr["head"]["sha"], env["GITHUB_SHA"]
    ref = f"refs/pull/{n}/merge"
    label = event["label"]
    head_ref = pr["head"]["ref"]
    require(env["GITHUB_EVENT_NAME"] == "pull_request" and event["action"] == "labeled"
            and env["GITHUB_REPOSITORY"] == REPO and env["GITHUB_REPOSITORY_ID"] == str(ID)
            and env["GITHUB_RUN_ATTEMPT"] == "1" and event["repository"]["id"] == ID
            and event["repository"]["full_name"] == REPO and env["GITHUB_REF"] == ref
            and env["GITHUB_WORKFLOW_SHA"] == p and type(n) is int and n > 0
            and env["GITHUB_HEAD_REF"] == head_ref and env["GITHUB_BASE_REF"] == "main"
            and (b != STOCK or (n == INSTALL and head_ref == INSTALL_BRANCH))
            and env["GITHUB_WORKFLOW_REF"] in {f"{REPO}/.github/workflows/{w}@{ref}" for w in ROUTES},
            "Wrong first-attempt product PR workflow or merge ref")
    require(isinstance(head_ref, str) and bool(head_ref)
            and all(part not in {"", ".", ".."} for part in head_ref.split("/")),
            "Invalid source branch")
    require(all(re.fullmatch("[0-9a-f]{40}", sha) and sha != "0" * 40 for sha in (b, h, p))
            and len({b, h, p}) == 3 and re.fullmatch(f"boot-{p}-[0-9a-f]{{4}}", label["name"])
            and type(label["id"]) is int and label["id"] > 0
            and re.fullmatch("[A-Za-z0-9-]+", actor)
            and event["sender"]["login"] == env["GITHUB_TRIGGERING_ACTOR"] == actor,
            "Opt-in must be applied by this actor to this preview")

    def current(row):
        require(row["state"] == "open" and row["draft"] is False and row["number"] == n
                and row["base"]["ref"] == "main" and row["base"]["sha"] == b
                and row["head"]["ref"] == pr["head"]["ref"] and row["head"]["sha"] == h
                and all(row[key]["repo"]["id"] == ID and row[key]["repo"]["full_name"] == REPO
                        for key in ("head", "base"))
                and row["merge_commit_sha"] == p
                and [x["id"] for x in row["labels"] if x["name"].startswith(f"boot-{p}-")] == [label["id"]]
                and any(x["name"] == label["name"] and x["id"] == label["id"] for x in row["labels"]),
                "The labeled subject changed or the maintainer withdrew consent")

    current(pr)
    perm = get(f"collaborators/{actor}/permission")
    require(perm["user"]["login"] == actor and
            (perm["permission"] == "admin" or perm.get("role_name") == "maintain"),
            "The label actor must currently maintain this repository")
    branch = get("branches/main")
    require(branch["name"] == "main" and branch["protected"] is True and branch["commit"]["sha"] == b,
            "Protected main moved")
    live_ref = get(f"git/ref/pull/{n}/merge")
    require(live_ref["ref"] == ref and live_ref["object"]["type"] == "commit"
            and live_ref["object"]["sha"] == p, "Current generated preview moved")
    live_head = get("git/ref/heads/" + quote(head_ref, safe="/"))
    require(live_head["ref"] == "refs/heads/" + head_ref and live_head["object"]["type"] == "commit"
            and live_head["object"]["sha"] == h, "Current source branch moved")
    commit = get("git/commits/" + p)
    require(commit["sha"] == p and [v["sha"] for v in commit["parents"]] == [b, h],
            "Wrong generated preview parents")
    # Webhooks do not carry an issue-event ID. A one-use, preview-specific label
    # disambiguates deliveries even if multiple events share the same timestamp.
    # A removed label can never authorize work again, even if a different actor
    # reattaches it. A fresh decision on the same preview uses another nonce.
    def labeling_event_id():
        events = []
        page = 1
        while True:
            rows = get(f"issues/{n}/events?per_page=100&page={page}")
            require(isinstance(rows, list), "Cannot verify opt-in history")
            events.extend(row for row in rows if row.get("event") in {"labeled", "unlabeled"}
                          and row.get("label", {}).get("name") == label["name"])
            if len(rows) < 100:
                break
            page += 1
        require(len(events) == 1 and events[0]["event"] == "labeled"
                and type(events[0]["id"]) is int and events[0]["id"] > 0
                and events[0]["actor"]["login"] == actor,
                "Opt-in occurrence is missing, withdrawn, or has been reused")
        return events[0]["id"]

    occurrence = labeling_event_id()
    current(get(f"pulls/{n}"))
    final_base = get("branches/main")
    require(final_base["name"] == "main" and final_base["protected"] is True
            and final_base["commit"]["sha"] == b, "Protected main moved during verification")
    # A PR snapshot cannot distinguish a still-attached label from the same
    # label removed and reattached. Finish with a fresh history walk. Changes
    # after that observation require another verification at the point of use.
    require(labeling_event_id() == occurrence, "Opt-in occurrence changed during verification")
    return f"{b}:{h}:{p}:{env['GITHUB_RUN_ID']}:{env['GITHUB_RUN_ATTEMPT']}"


if __name__ == "__main__":
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    receipt = verify(os.environ, event, api)
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        print("subject=" + receipt, file=output)
