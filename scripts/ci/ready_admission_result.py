"""Authenticate the native Ready check on H from executable source on protected main."""

import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[2]
CHECK = "Perl LSP CI Result"
REPO = "EffortlessMetrics/perl-lsp-swarm"
REPO_ID = 1244101844
APP_ID = 15368
PREFIX = "/repos/" + REPO
WORKFLOW = ".github/workflows/queue-admission-request.yml"
# Both programs can execute with a repository-read token. Freeze their reviewed
# bytes independently of the moving main tip; update these pins with their owner.
POLICY = {
    "scripts/ci/hosted_queue_admission.py": "c2f455c1e58aaa0191b5e579fb0cf8e75b6f04f6",
    "scripts/ci/check-pr-semantic-review-currentness.py": "9ba85bf6784c626f74f08060d76f0922201fa5eb",
}


def require(ok, reason):
    if not ok:
        raise ValueError("Ready admission not proven: " + reason)


def git(root, *args):
    return subprocess.check_output(["git", *args], cwd=root, text=True).strip()


def protected_policy(root, source):
    require(re.fullmatch("[0-9a-f]{40}", source) and source != "0" * 40 and
            git(root, "rev-parse", "HEAD") == source, "protected checkout moved")
    for path, expected in POLICY.items():
        require(git(root, "rev-parse", source + ":" + path) == expected and
                not (root / path).is_symlink() and git(root, "hash-object", "--", path) == expected,
                "protected admission policy differs from its reviewed generation")
    spec = importlib.util.spec_from_file_location("protected_admission", root / "scripts/ci/hosted_queue_admission.py")
    policy = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(policy)
    return policy


def checked_label(pr, base, label):
    require(pr["base"]["sha"] == base, "request base changed")
    require(positive_id(label.get("id")) and label["name"] == "queue-admission" and
            any(row["name"] == label["name"] and row["id"] == label["id"] for row in pr["labels"]),
            "explicit admission label withdrawn or replaced")


def positive_id(value):
    return type(value) is int and value > 0


def native_check(api, event, env):
    p = event["pull_request"]
    n, h, b = p["number"], p["head"]["sha"], p["base"]["sha"]
    require(positive_id(n) and re.fullmatch("[0-9a-f]{40}", h) and h != "0" * 40 and
            event["number"] == n and event["repository"]["id"] == REPO_ID and
            p["base"]["repo"]["id"] == REPO_ID and p["base"]["ref"] == "main", "repository or PR mismatch")
    require(env["GITHUB_RUN_ATTEMPT"] == "1" and re.fullmatch("[1-9][0-9]*", env["GITHUB_RUN_ID"]),
            "fresh explicit label delivery required")
    run_id = int(env["GITHUB_RUN_ID"])
    root = f"{PREFIX}/actions/runs/{run_id}/attempts/1"
    wf = api.get(PREFIX + "/actions/workflows/queue-admission-request.yml")
    run = api.get(root)
    require(wf["path"] == WORKFLOW and positive_id(wf["id"]) and wf["state"] == "active" and
            run["id"] == run_id and run["run_attempt"] == 1 and run["event"] == "pull_request" and
            run["workflow_id"] == wf["id"] and run["path"] == WORKFLOW and run["repository"]["id"] == REPO_ID and
            run["status"] == "in_progress" and run.get("conclusion") is None and run["head_sha"] == h and
            positive_id(run["check_suite_id"]), "native run does not own this H")
    require(event["sender"]["type"] == "User" and positive_id(event["sender"]["id"]) and
            event["sender"]["id"] == run["actor"]["id"] == run["triggering_actor"]["id"] and
            str(event["sender"]["id"]) == env["GITHUB_ACTOR_ID"], "label actor mismatch")
    require(len(run["pull_requests"]) == 1, "native run lacks a unique PR association")
    for item in run["pull_requests"]:
        require(item["number"] == n and item["head"]["sha"] == h and item["base"]["sha"] == b
                and item["base"]["repo"]["id"] == REPO_ID and item["head"]["repo"]["id"] == REPO_ID,
                "native run cites a different PR")
    jobs = api.get(root + "/jobs?per_page=100")
    require(jobs["total_count"] == len(jobs["jobs"]) == 1, "ambiguous native publisher")
    job = jobs["jobs"][0]
    job_id = job["id"]
    match = re.fullmatch(re.escape("https://api.github.com" + PREFIX) + r"/check-runs/([1-9][0-9]*)",
                         job["check_run_url"])
    require(match is not None and positive_id(job_id) and job["name"] == CHECK and job["run_id"] == run_id and job["run_attempt"] == 1 and
            job["head_sha"] == h and job["status"] == "in_progress" and job.get("conclusion") is None, "wrong current native job")
    cid = int(match.group(1))
    check = api.get(f"{PREFIX}/check-runs/{cid}")
    require(check["id"] == cid and check["app"]["id"] == APP_ID and check["head_sha"] == h and check["name"] == CHECK and
            check["check_suite"]["id"] == run["check_suite_id"] and check["status"] == "in_progress" and
            check.get("conclusion") is None and
            check["details_url"] == f"https://github.com/{REPO}/actions/runs/{run_id}/job/{job_id}", "wrong native check")
    return cid


def complete_history(root, base, head):
    require(all(re.fullmatch("[0-9a-f]{40}", x) and x != "0"*40 for x in (base,head)), "invalid review tips")
    if git(root, "rev-parse", "--is-shallow-repository") != "true" and all(
            subprocess.run(["git","cat-file","-e",sha + "^{commit}"],cwd=root, capture_output=True).returncode == 0
            for sha in (base,head)):
        return
    # The simplest proof is B as a known ancestor of H. A divergent pair is
    # also complete for this review when every reachable shallow boundary lies
    # behind the single visible merge base. Further history there cannot change
    # the best common ancestor. Never unshallow the entire repository on Ready.
    for depth in (32, 128):
        subprocess.run(["git","fetch","--no-tags","--no-recurse-submodules","--no-write-fetch-head","--filter=blob:none",
                        f"--depth={depth}","origin",base,head], cwd=root,check=True,timeout=30)
        if git(root, "rev-parse", "--is-shallow-repository") != "true":
            return
        ancestor = subprocess.run(["git","merge-base","--is-ancestor",base,head],cwd=root)
        if ancestor.returncode == 0:
            return
        require(ancestor.returncode == 1, "cannot establish review ancestry")
        merge = subprocess.run(["git","merge-base","--all",base,head],cwd=root,capture_output=True,text=True)
        require(merge.returncode in (0,1), "cannot read cumulative merge base")
        bases = merge.stdout.splitlines()
        if merge.returncode == 0 and len(bases) == 1:
            shallow = Path(git(root, "rev-parse", "--path-format=absolute", "--git-path", "shallow"))
            boundaries = set(shallow.read_text().splitlines()) & set(git(root,"rev-list","--max-parents=0",base,head).splitlines())
            below = set(git(root, "rev-list", "--max-parents=0", bases[0]).splitlines())
            if boundaries <= below:
                return
    raise ValueError("Ready admission not proven: cumulative ancestry exceeds bounded history")


def _admit(policy, api, event, env, root, verify_pr):
    p = event["pull_request"]
    source = env["ADMISSION_SOURCE_SHA"]
    preview = env["GITHUB_WORKFLOW_SHA"]
    require(source == p["base"]["sha"] and preview == env["GITHUB_SHA"] == p["merge_commit_sha"]
            and len({source, p["head"]["sha"], preview}) == 3, "wrong B/H/P")
    checked_label(p, source, event["label"])
    cid = native_check(api, event, env)
    pr_path = f"{PREFIX}/pulls/{p['number']}"

    read_reviews = []

    class LiveAuthority:
        def get(self, path):
            data = api.get(path)
            if path == pr_path:
                checked_label(data, source, event["label"])
            return data

        def pages(self, path):
            rows = api.pages(path)
            if path == pr_path + "/reviews":
                read_reviews[:] = rows
            return rows

        threads = api.threads

    def review(root, number, head, base, reviews):
        complete_history(root, base, head)
        return policy.canonical_review(root, number, head, base, reviews)

    # Native metadata on both sides of authority acquisition binds the same
    # current merge preview. Product verdicts are produced only on G.
    def current_pr_proof():
        proof = verify_pr(api, p["number"], source, p["head"]["sha"])
        require(proof["phase"] == "pr_preview_metadata" and proof["base"] == source and proof["head"] == p["head"]["sha"]
                and all(isinstance(proof[key], str) and re.fullmatch("[0-9a-f]{40}", proof[key])
                        and proof[key] != "0" * 40 for key in ("preview", "preview_tree"))
                and proof["preview"] == preview, "missing exact PR preview metadata")
        return proof

    proof = current_pr_proof()
    observed = policy.observe(LiveAuthority(), event, env, root, review=review)
    require(observed["phase"] == "admission_only" and observed["product_tests_executed"] is False and
            observed["head_sha"] == p["head"]["sha"] and observed["trusted_source_sha"] == source and
            observed["run_id"] == int(env["GITHUB_RUN_ID"]) and observed["run_attempt"] == 1 and
            cid == native_check(api, event, env) and current_pr_proof() == proof,
            "native subject changed during admission")
    latest = api.get(pr_path)
    checked_label(latest, source, event["label"])
    require(latest["number"] == p["number"] and latest["state"] == "open" and latest["draft"] is False and
            latest["head"]["sha"] == p["head"]["sha"] and latest["base"]["ref"] == "main" and
            latest["base"]["repo"]["id"] == REPO_ID, "Ready H changed after verification")
    result = {"phase": "ready_metadata_admission", "check_id": cid, "preview_tree": proof["preview_tree"],
            "preview": proof["preview"],
            "subject": f"{source}:{p['head']['sha']}:{env['GITHUB_RUN_ID']}:1"}

    return result, observed, read_reviews, proof


def admit(policy, api, event, env, root, verify_pr):
    """Preserve the existing in-process admission observation contract."""
    return _admit(policy, api, event, env, root, verify_pr)[0]


def main():
    env = os.environ
    policy = protected_policy(ROOT, env["ADMISSION_SOURCE_SHA"])
    event = json.loads(Path(env["GITHUB_EVENT_PATH"]).read_bytes())
    # This helper and the presenter are checked out together from authenticated B.
    spec = importlib.util.spec_from_file_location("pr_obligation", ROOT / "scripts/ci/ready_pr_obligation.py")
    pr_obligation = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(pr_obligation)
    api = policy.API()
    result, accepted, rows, proof = _admit(policy, api, event, env, ROOT, pr_obligation.verify_metadata)
    spec = importlib.util.spec_from_file_location("eligibility", ROOT / "scripts/ci/queue_eligibility.py")
    eligibility = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(eligibility)
    receipt = eligibility.record_current(api, ROOT, event["number"], env["ADMISSION_SOURCE_SHA"],
                                         accepted["head_sha"], accepted["run_id"], accepted["run_attempt"],
                                         accepted, rows, proof)
    result["eligibility_digest"] = receipt["receipt_sha256"]
    with open(env["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        for key, value in result.items():
            print(f"{key}={value}", file=out)


if __name__ == "__main__":
    main()
