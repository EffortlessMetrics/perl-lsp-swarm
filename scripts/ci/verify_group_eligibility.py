"""Verify the current Ready receipt of each authoritative native group member."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

# The G job invokes this file with -I from a sparse checkout of authenticated
# B. Import only from that checkout and the isolated system interpreter.
ROOT = Path(__file__).resolve().parents[2]
if __name__ == "__main__":
    sys.path.insert(0, str(ROOT))

from scripts.ci import queue_eligibility as ready
from scripts.ci.group_member_eligibility import verify_member
from scripts.ci.native_group_members import GroupReader, event_subject, read_members


def require(test, reason):
    if not test:
        raise ValueError("Group eligibility NOT_PROVEN: " + reason)


def verify_enqueued_head(api, manifest, member, proof):
    # A current PR head is not an immutable field of a native queue entry.
    # Anchor H before enqueue and exclude any subsequent ref rewinds, including
    # H -> another head -> H. Ordinary forward-only pushes cannot return to H.
    check = api.get(f"{ready.PREFIX}/check-runs/{proof['ready_check_id']}")
    require(check["id"] == proof["ready_check_id"] and check["app"]["id"] == 15368
            and check["head_sha"] == member["head"] and check["name"] == ready.CHECK
            and check["check_suite"]["id"] == proof["ready_suite_id"]
            and check["status"] == "completed" and check["conclusion"] == "success",
            "Ready check provenance changed")
    require(ready.instant(check["started_at"]) <= ready.instant(check["completed_at"])
            < ready.instant(member["enqueued_at"]), "Ready check did not precede native enqueue")
    repo = api.ref_history(member["number"], check["started_at"])
    pr = repo["pullRequest"]
    # totalCount includes unrelated PR timeline items even when the filter
    # matched nothing. The filtered count and materialized page must agree.
    changes = pr["timelineItems"]
    require(repo["id"] == manifest["repo_node_id"] and pr["id"] == member["pr_id"]
            and pr["number"] == member["number"] and pr["baseRefName"] == "main"
            and pr["headRefOid"] == member["head"] and pr["reviewDecision"] in (None, "APPROVED")
            and type(changes["totalCount"]) is int
            and changes["totalCount"] >= 0
            and all(type(changes[k]) is int and changes[k] == 0 for k in ("filteredCount", "pageCount"))
            and changes["nodes"] == []
            and changes["pageInfo"]["hasNextPage"] is False,
            "PR ref changed after Ready proof or its history is incomplete")


def recheck_mutable_evidence(api, proof):
    number, base, head = proof["number"], proof["base"], proof["head"]
    run, job, check, digest = ready.publisher(api, number, base, head, proof["ready_run_id"],
                                              proof["ready_attempt"], complete=True)
    require((job, check, digest) == (proof["ready_job_id"], proof["ready_check_id"], proof["receipt_sha256"]),
            "Ready job changed during the group check")
    require(ready.review_rows(api, number)[1] == proof["review_history_digest"], "review changed during group check")
    for actor in ("requester", "reviewer"):
        ready.authority(api, {"id": proof[actor + "_id"], "login": proof[actor]})
    request = ready.current_request(api, number, base, head, run, complete=True, expected_preview=proof["preview"])
    require(request[:4] == (proof["label_id"], proof["label_event_id"], proof["transition_digest"], proof["pr_node_id"]) and ready.digest(request[4]) == proof["title_sha256"],
            "label or current PR changed during group check")


def verify(api, root, event, env):
    subject = event_subject(event, env)
    group = event["merge_group"]
    base, head = group["base_sha"], group["head_sha"]
    local = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    require(local == base, "reader must execute at protected group base")
    manifest = read_members(api, subject)
    require(manifest["base_sha"] == base and manifest["head_sha"] == head
            and manifest["head_ref"] == group["head_ref"]
            and str(manifest["run_id"]) == env["GITHUB_RUN_ID"]
            and str(manifest["run_attempt"]) == env["GITHUB_RUN_ATTEMPT"],
            "membership belongs to a different group attempt")
    members = manifest["members"]
    require(isinstance(members, list) and members, "empty group")
    proofs = []
    for member in members:
        proof = verify_member(api, root, member["number"], base, member["head"])
        require(proof["repository_id"] == manifest["repository_id"]
                and proof["repository_node_id"] == manifest["repo_node_id"]
                and proof["pr_node_id"] == member["pr_id"] and proof["number"] == member["number"]
                and proof["base"] == base and proof["head"] == member["head"]
                and proof["preview"] == member["preview"] and proof["phase"] == "ready_metadata_admission"
                and proof["schema"] == "native-enqueue-eligibility.v2"
                and re.fullmatch(r"[0-9a-f]{64}", proof["receipt_sha256"]),
                "member and protected Ready receipt disagree")
        proofs.append(proof)
    require(read_members(api, subject) == manifest, "queue membership changed during validation")
    for member, proof in zip(members, proofs):
        verify_enqueued_head(api, manifest, member, proof)
        recheck_mutable_evidence(api, proof)
    receipts = [proof["receipt_sha256"] for proof in proofs]
    data = json.dumps([manifest, receipts], sort_keys=True, separators=(",", ":"), allow_nan=False)
    return {
        "subject": ":".join([base, head, env["GITHUB_RUN_ID"], env["GITHUB_RUN_ATTEMPT"]]),
        "members": len(members),
        "receipt": hashlib.sha256(data.encode("utf-8")).hexdigest(),
    }


def main():
    env = os.environ
    event = json.loads(Path(env["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))
    result = verify(GroupReader(), ROOT, event, env)
    with open(env["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        for key, value in result.items():
            print(f"{key}={value}", file=output)


if __name__ == "__main__":
    main()
