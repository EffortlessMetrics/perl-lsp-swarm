"""Read a merge-group member's latest protected Ready receipt without queue transport."""

from scripts.ci import queue_eligibility as ready


# Bound job lookups for label activity on one exact head. A noisy or unreadable
# history holds the group for a fresh explicit request.
MAX_JOB_LOOKUPS = 16


def verify_member(api, root, number, base, head):
    """Return the still-current Ready witness for this independently identified member.

    The caller owns exact group membership and runs this code from protected B.
    No enqueue acknowledgment or controller-only state is needed for UI entries.
    """
    ready.require(ready.integer(number) and ready.oid(base) and ready.oid(head) and base != head,
                  "invalid group member subject")
    wf = api.get(ready.PREFIX + "/actions/workflows/queue-admission-request.yml")
    ready.require(wf["path"] == ready.WORKFLOW and wf["state"] == "active" and ready.integer(wf["id"]),
                  "wrong protected Ready publisher")
    runs = ready.page_object(api, f"{ready.PREFIX}/actions/workflows/{wf['id']}/runs"
                             f"?event=pull_request&head_sha={head}", "workflow_runs")
    relevant = []
    for run in runs:
        prs = run["pull_requests"]
        ready.require(run["workflow_id"] == wf["id"] and run["path"] == ready.WORKFLOW
                      and run["repository"]["id"] == ready.REPO_ID and run["event"] == "pull_request"
                      and run["head_sha"] == head and ready.integer(run["run_number"]) and isinstance(prs, list)
                      and all(ready.integer(pr["number"]) for pr in prs), "ambiguous Ready workflow history")
        # An unassociated newer run may belong to this H. Do not skip it during
        # discovery; the selected publisher must positively identify this PR.
        if not prs or any(pr["number"] == number for pr in prs):
            relevant.append(run)
    ready.require(len({r["run_number"] for r in relevant}) == len(relevant), "duplicate Ready run number")
    for run in sorted(relevant, key=lambda r: r["run_number"], reverse=True)[:MAX_JOB_LOOKUPS]:
        rid, attempt = run["id"], run["run_attempt"]
        ready.require(ready.integer(rid) and ready.integer(attempt) and run["status"] == "completed",
                      "latest Ready request not settled")
        jobs = ready.page_object(api, f"{ready.PREFIX}/actions/runs/{rid}/attempts/{attempt}/jobs", "jobs")
        ready.require(len(jobs) == 1, "ambiguous Ready job roster")
        job = jobs[0]
        ready.require(job["run_id"] == rid and job["run_attempt"] == attempt and job["head_sha"] == head
                      and job["status"] == "completed", "wrong or unfinished Ready job")
        if job["name"] == ready.INACTIVE and job["conclusion"] == "skipped":
            continue
        ready.require(job["name"] == ready.CHECK, "unexpected Ready job")
        # This verifies the application/check identity, reruns, latest eligible
        # decision, exact review, label history, mergeability and issuing digest.
        # A failed or stale eligible run must preclude any older green receipt.
        return ready.verify_current(api, root, number, base, head, rid, attempt)
    raise ValueError("Group member eligibility NOT_PROVEN: no Ready receipt in bounded latest history")
