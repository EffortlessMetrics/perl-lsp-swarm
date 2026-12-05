"""Bind trusted advisory evaluators to the singleton native queue member."""
import hashlib
import json
import os
from pathlib import Path
import sys

from scripts.ci.native_group_members import GroupReader, PREFIX, REPO, event_subject, read_members, require


def bind(api, event, env):
    subject = event_subject(event, env)
    branch = api.get(f"{PREFIX}/branches/main")
    require(branch["protected"] is True and branch["commit"]["sha"] == subject["base_sha"],
            "source is no longer protected main")
    manifest = read_members(api, subject)
    member, = manifest["members"]
    number, head = member["number"], member["head"]
    pr = api.get(f"{PREFIX}/pulls/{number}")
    require(pr["number"] == number and pr["node_id"] == member["pr_id"]
            and pr["head"]["sha"] == head and pr["base"]["sha"] == subject["base_sha"]
            and pr["state"] == "open" and pr["draft"] is False, "member changed during metadata read")
    title, body, updated = pr["title"], pr["body"], pr["updated_at"]
    require(isinstance(title, str) and (body is None or isinstance(body, str))
            and isinstance(updated, str) and updated, "incomplete PR snapshot")
    digest = hashlib.sha256(title.encode() + b"\0" + (body or "").encode()).hexdigest()
    return {"number": str(number), "head": head,
            "subject": f"{subject['base_sha']}:{subject['head_sha']}:{subject['run_id']}:{subject['run_attempt']}",
            "snapshot": {"source": "pulls_api", "event_head_sha": head, "head_sha": head,
                         "pr_updated_at": updated, "title_body_sha256": digest},
            "manifest": manifest}


def verify(observed, env):
    require(all(observed[k] == env[v] for k, v in
                (("number", "MEMBER_NUMBER"), ("head", "MEMBER_HEAD"), ("subject", "MEMBER_SUBJECT"))),
            "stale inherited group member or attempt")


def verify_semantic(record, report):
    require(report["repository"] == REPO and str(report["pull_request_number"]) == record["number"]
            and all(report["subject_snapshot"][k] == v for k, v in record["snapshot"].items()),
            "semantic evaluator used a different live PR snapshot")


def main(mode):
    env = os.environ
    scratch = Path(env["RUNNER_TEMP"])
    record = bind(GroupReader(), json.loads(Path(env["GITHUB_EVENT_PATH"]).read_bytes()), env)
    if mode == "resolve":
        with open(env["GITHUB_OUTPUT"], "a") as out:
            for key in ("number", "head", "subject"):
                print(f"{key}={record[key]}", file=out)
        return
    verify(record, env)
    state = scratch / "native-review-member.json"
    if mode == "begin":
        state.write_text(json.dumps(record))
        locator = {"repository": {"full_name": REPO}, "pull_request": {
            "number": int(record["number"]), "base": {"repo": {"full_name": REPO}},
            "head": {"sha": record["head"]}}}
        (scratch / "native-semantic-locator.json").write_text(json.dumps(locator))
        return
    require(mode in ("finish-authority", "finish-semantic"), "unknown metadata operation")
    require(record == json.loads(state.read_bytes()), "group member or live PR changed during review")
    if mode == "finish-semantic":
        verify_semantic(record, json.loads((scratch / "scc-report.json").read_bytes()))
    else:
        report = json.loads(Path("target/receipts/authority-transfer-review.json").read_bytes())
        require(report["schema_version"] == "authority-transfer-review.v1" and report["repository"] == REPO
                and str(report["pr_number"]) == record["number"] and report["base_sha"] == record["manifest"]["base_sha"]
                and report["evaluated_head_sha"] == record["head"] and report["result"],
                "authority evaluator used a different review subject")
        print(f"Advisory authority disposition: {report['result']}")
    print(f"Verified advisory subject {record['subject']}, PR #{record['number']} at {record['head']}")


if __name__ == "__main__":
    main(*sys.argv[1:])
