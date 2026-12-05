"""Read native PR admission evidence. All GitHub operations here are reads."""
from functools import lru_cache
import re

REPO = "/repos/EffortlessMetrics/perl-lsp-swarm"
CI = ".github/workflows/ci.yml"
AGGREGATE = "CI Gate (Advisory Aggregate)"
OID = re.compile(r"[0-9a-f]{40}")
POLICY_FILES = {
    # The protected Ready publisher independently checks the first canary's
    # group caller and member-verification generation on both H and preview.
    "scripts/ci/group_pr_portfolio.py",
    "scripts/ci/merge_group_dap_runtime.py", "scripts/ci/required_merge_group_suites.py",
    ".github/workflows/active-authority-contract.yml",
    ".github/workflows/agent-authority-status.yml",
    ".github/workflows/agent-flow-control-plane.yml",
    ".github/workflows/authority-transfer-graph.yml",
    ".github/workflows/composite-action-contracts.yml",
    ".github/workflows/critic-rule-proof.yml",
    ".github/workflows/dap-protocol-authority.yml",
    ".github/workflows/dist-shadow.yml",
    ".github/workflows/docs-pr-build.yml",
    ".github/workflows/droid-security-boundary.yml",
    ".github/workflows/generated-status-contract.yml",
    ".github/workflows/installer-bootstrap-contract.yml",
    ".github/workflows/installer-checksum-contract.yml",
    ".github/workflows/installer-powershell-checksum-contract.yml",
    ".github/workflows/installer-termux-contract.yml",
    ".github/workflows/issue-controller-train-contract.yml",
    ".github/workflows/issue-mutation-readback-contract.yml",
    ".github/workflows/legacy-authority-banners.yml",
    ".github/workflows/lsp-318-claim-guard.yml",
    ".github/workflows/minimax-agent-compile-check.yml",
    ".github/workflows/policy-validators.yml",
    ".github/workflows/portable-contract-tools.yml",
    ".github/workflows/release-settings-closeout.yml",
    ".github/workflows/reload-lifecycle-authority.yml",
    ".github/workflows/review-disposition-replay.yml",
    ".github/workflows/review-receipt-retirement.yml",
    ".github/workflows/rolling-installed-public-beta-observation.yml",
    ".github/workflows/security-reconciliation.yml",
    ".github/workflows/standalone-contract-tests.yml",
    ".github/workflows/validate-ci-lane-history.yml",
    ".github/workflows/worked-lane-corpus.yml",
    ".github/workflows/workflow-contracts-advisory.yml",
    ".github/workflows/workflow-policy.yml",
    ".github/workflows/ci-group.yml", ".github/workflows/workflow-security-group.yml",
    "scripts/ci/workflow_security_ratchet.py", "scripts/ci/test_workflow_security_ratchet.py",
    ".ci/workflow-security-baseline.json", "scripts/ci/native_group_members.py",
    ".github/workflows/authority-transfer-review.yml", ".github/workflows/semantic-close-containment.yml",
    ".github/workflows/changelog-advisory.yml", ".github/workflows/ci-security.yml",
    ".github/workflows/dependency-review.yml", "scripts/ci/group_review_subject.py",
    "scripts/ci/security_delta_group.py",
    "scripts/ci/group_member_eligibility.py", "scripts/ci/verify_group_eligibility.py",
    "scripts/ci/queue_eligibility.py", "scripts/ci/ready_admission_result.py",
    "scripts/ci/ready_pr_obligation.py", "scripts/ci/hosted_queue_admission.py",
    "scripts/ci/check-pr-semantic-review-currentness.py",
    CI, "scripts/ci/editor_group_scope.py", "scripts/ci/evaluate_ci_gate.py",
    "scripts/ci/rustfmt_check.py", "scripts/ci/verify_rustfmt_receipt.py",
    "scripts/ci/replacement_run_filter.jq", "rust-toolchain.toml", "rust-toolchain",
}
REQUIRED_STEPS = {
    "Draft PR guard": ["Verify native PR or queue subject", "Defer PR product proof to the queue"],
    "Conflict marker check": ["Check for conflict markers"],
    "Rust formatting": ["Checkout exact formatter subject", "Bind formatter evidence to the checked-out tree",
                        "Run candidate-bound rustfmt check", "Verify candidate-bound rustfmt receipt",
                        "Upload candidate-bound rustfmt receipt"],
    AGGREGATE: ["Resolve the tested head, the live head, and the replacement run",
                "Verify selected editor workflow results on the checked-out group", "Gate summary"],
}


def require(ok, reason):
    if not ok:
        raise ValueError("PR admission NOT_PROVEN: " + reason)


def oid(s):
    return isinstance(s, str) and OID.fullmatch(s) and s != "0" * 40


def watched_files(metadata):
    if metadata:
        return (POLICY_FILES - {CI}) | {".github/workflows/queue-admission-request.yml", ".github/workflows/pr-title-check.yml"}
    return POLICY_FILES


def policy_path(path, metadata=False):
    return (path in watched_files(metadata) or path.split("/")[-1] in {"rustfmt.toml", ".rustfmt.toml"}
            or path.startswith(".cargo/") or path.endswith(("/.cargo/config", "/.cargo/config.toml")))


@lru_cache(maxsize=8)
def policy_tree(api, sha, metadata=False):
    revision = api.get(f"{REPO}/git/commits/{sha}")
    tree = revision["tree"]["sha"]
    require(revision["sha"] == sha and oid(tree), "wrong commit or tree")
    content = api.get(f"{REPO}/git/trees/{tree}?recursive=1")
    require(content["truncated"] is False and content["sha"] == tree, "incomplete policy tree")
    watched = {}
    for row in content["tree"]:
        path = row["path"]
        if policy_path(path, metadata):
            require(path not in watched and oid(row["sha"]), "ambiguous policy input")
            watched[path] = row["mode"], row["type"], row["sha"]
    for path in watched_files(metadata) - {"rust-toolchain"}:
        require(watched.get(path, ())[:2] == ("100644", "blob") or
                watched.get(path, ())[:2] == ("100755", "blob"), "missing policy file " + path)
    return watched


@lru_cache(maxsize=8)
def same_policy(api, base, other, metadata=False):
    # First-page compare supplies all changed names up to GitHub's 300-file cap.
    # A divergent base, a policy edit, or a capped diff needs exact Git trees.
    delta = api.get(f"{REPO}/compare/{base}...{other}?per_page=1&page=1")
    require(delta["base_commit"]["sha"] == base and isinstance(delta["files"], list), "wrong comparison")
    if delta["merge_base_commit"]["sha"] == base and len(delta["files"]) < 300:
        changed = {row["filename"] for row in delta["files"]}
        changed.update(row["previous_filename"] for row in delta["files"] if row["status"] == "renamed")
        if not any(policy_path(path, metadata) for path in changed):
            return True
    return policy_tree(api, base, metadata) == policy_tree(api, other, metadata)


def list_rows(api, url, key):
    rows = []
    for page in range(1, 11):
        sep = "&" if "?" in url else "?"
        obj = api.get(f"{url}{sep}per_page=100&page={page}")
        batch = obj[key]
        require(isinstance(batch, list), "unreadable " + key)
        rows.extend(batch)
        if len(rows) == obj["total_count"]:
            require(len({r["id"] for r in rows}) == len(rows), "duplicate " + key)
            return rows
        require(len(batch) == 100 and len(rows) < obj["total_count"], "incomplete " + key)
    raise ValueError("PR admission NOT_PROVEN: pagination bound exceeded")


def verify(api, number, base, head):
    require(type(number) is int and number > 0 and oid(head) and oid(base) and head != base, "bad PR subject")
    workflow = api.get(REPO + "/actions/workflows/ci.yml")
    require(workflow["path"] == CI and workflow["state"] == "active", "wrong native PR workflow")
    wid = workflow["id"]
    require(type(wid) is int and wid > 0, "missing workflow id")
    url = f"{REPO}/actions/workflows/{wid}/runs?event=pull_request&head_sha={head}"
    def latest():
        candidates = []
        for r in list_rows(api, url, "workflow_runs"):
            require(r["path"] == CI and r["workflow_id"] == wid and r["event"] == "pull_request" and
                    r["head_sha"] == head and r["repository"]["id"] == 1244101844 and
                    r["pull_requests"], "ambiguous PR run")
            prs = r["pull_requests"]
            if any(pr["number"] == number for pr in prs):
                require(len(prs) == 1 and prs[0]["head"]["sha"] == head
                        and prs[0]["base"]["ref"] == "main" and prs[0]["base"]["repo"]["id"] == 1244101844,
                        "wrong PR or base for this head")
                candidates.append(r)
        require(candidates and all(type(r["run_number"]) is int for r in candidates) and
                len({r["run_number"] for r in candidates}) == len(candidates), "missing or ambiguous PR run")
        r = max(candidates, key=lambda row: row["run_number"])
        require(r["pull_requests"][0]["base"]["sha"] == base and r["status"] == "completed" and r["conclusion"] == "success" and
                all(type(r[k]) is int and r[k] > 0 for k in ("id","run_attempt","check_suite_id")),
                "latest genuine PR run has no successful terminal result")
        return r["id"], r["run_attempt"], r["check_suite_id"]
    rid, attempt, suite = latest()
    jobs = list_rows(api, f"{REPO}/actions/runs/{rid}/attempts/{attempt}/jobs", "jobs")
    rows = {}
    for job in jobs:
        name = job["name"]
        if name not in REQUIRED_STEPS:
            continue
        require(name not in rows and job["head_sha"] == head and job["run_id"] == rid
                and job["run_attempt"] == attempt and job["status"] == "completed" and job["conclusion"] == "success",
                "wrong or unsuccessful native job " + name)
        steps = job["steps"]
        def passed(n):
            found = [s for s in steps if s["name"] == n]
            return len(found) == 1 and found[0]["status"] == "completed" and found[0]["conclusion"] == "success"
        require(all(passed(n) for n in REQUIRED_STEPS[name]), "missing actual steps for " + name)
        rows[name] = job
    require(rows.keys() == REQUIRED_STEPS.keys(), "missing required native PR job")
    aggregate = rows[AGGREGATE]
    markers = [s for s in aggregate["steps"] if s["name"].startswith("Ready admission ")]
    require(len(markers) == 1 and markers[0]["status"] == "completed" and markers[0]["conclusion"] == "success",
            "missing affirmative phase marker")
    fields = markers[0]["name"].split()
    require(len(fields) == 7 and fields[:4] == ["Ready","admission",base,head]
            and fields[5:] == [str(rid),str(attempt)] and oid(fields[4]), "marker not for this subject")
    preview = fields[4]
    require(preview not in {base,head}, "missing separate tested preview")
    jid = aggregate["id"]
    check = api.get(f"{REPO}/check-runs/{jid}")
    require(check["app"]["id"] == 15368 and check["id"] == jid and check["check_suite"]["id"] == suite
            and check["name"] == AGGREGATE and check["head_sha"] == head and check["status"] == "completed"
            and check["conclusion"] == "success" and check["details_url"] ==
            f"https://github.com/EffortlessMetrics/perl-lsp-swarm/actions/runs/{rid}/job/{jid}", "wrong native aggregate")
    commit = api.get(f"{REPO}/git/commits/{preview}")
    require(commit["sha"] == preview and [p["sha"] for p in commit["parents"]] == [base,head], "wrong preview parents")
    require(same_policy(api, base, head) and same_policy(api, base, preview),
            "PR evidence used different workflow, instruments or formatting policy")
    require(latest() == (rid, attempt, suite), "latest PR attempt changed")
    return dict(phase="admission_passed", base=base, head=head, preview=preview, run_id=rid, run_attempt=attempt)


def verify_metadata(api, number, base, head):
    """Read the live native PR preview for labeled admission. This runs no product check."""
    require(type(number) is int and number > 0 and oid(base) and oid(head) and base != head, "invalid metadata subject")
    pr = api.get(f"{REPO}/pulls/{number}")
    require(pr["number"] == number and pr["state"] == "open" and pr["draft"] is False
            and pr["mergeable"] is True and pr["base"]["ref"] == "main" and pr["base"]["repo"]["id"] == 1244101844
            and pr["base"]["sha"] == base and pr["head"]["sha"] == head and pr["head"]["repo"]["id"] == 1244101844,
            "current same-repository Ready PR or mergeability changed")
    ref = api.get(f"{REPO}/git/ref/pull%2F{number}%2Fmerge")
    preview = pr["merge_commit_sha"]
    require(oid(preview) and preview not in {base, head} and ref["ref"] == f"refs/pull/{number}/merge"
            and ref["object"]["type"] == "commit" and ref["object"]["sha"] == preview, "PR preview ref changed")
    commit = api.get(f"{REPO}/git/commits/{preview}")
    require(commit["sha"] == preview and [p["sha"] for p in commit["parents"]] == [base, head]
            and oid(commit["tree"]["sha"]), "wrong preview ancestry or tree")
    require(same_policy(api, base, head, metadata=True) and same_policy(api, base, preview, metadata=True),
            "different protected admission or group policy")
    return dict(phase="pr_preview_metadata", base=base, head=head, preview=preview, preview_tree=commit["tree"]["sha"])
