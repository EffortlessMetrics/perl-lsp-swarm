"""Read the protected exact-H Ready decision and its still-current authorization."""

import hashlib
import importlib.util
import json
from pathlib import Path
from textwrap import dedent
import re
import subprocess
import shutil
from datetime import datetime

REPO = "EffortlessMetrics/perl-lsp-swarm"
PREFIX = "/repos/" + REPO
REPO_ID = 1244101844
WORKFLOW = ".github/workflows/queue-admission-request.yml"
CHECK = "Perl LSP CI Result"
MARKER = "Ready metadata eligibility v2 "
INACTIVE = "Queue admission (inactive)"
TITLE_WORKFLOW = ".github/workflows/pr-title-check.yml"
TITLE_PURE_SHA256 = "ccf085d5bf32880edd399b25915157fdd17bf63fafa4aca34ed41cb93c1d9fd0"
GENERATION = (WORKFLOW, "scripts/ci/queue_eligibility.py", "scripts/ci/ready_admission_result.py",
              "scripts/ci/ready_pr_obligation.py", "scripts/ci/hosted_queue_admission.py",
              "scripts/ci/check-pr-semantic-review-currentness.py", TITLE_WORKFLOW)
STEPS = ("Authenticate protected caller generation", "Load only the authenticated admission source",
         "Verify exact Ready admission and native check on H", "Require the completed current admission")
TRANSITIONS = {"labeled", "unlabeled", "review_dismissed", "ready_for_review", "convert_to_draft",
               "converted_to_draft", "closed", "reopened", "base_ref_changed", "head_ref_force_pushed"}


def require(condition, reason):
    if not condition:
        raise ValueError("Enqueue eligibility NOT_PROVEN: " + reason)


def integer(value):
    return type(value) is int and value > 0


def node(value):
    return isinstance(value,str) and 0 < len(value) <= 512 and not any(c.isspace() for c in value)


def oid(value):
    return isinstance(value, str) and re.fullmatch("[0-9a-f]{40}", value) and value != "0" * 40


def digest(value):
    data = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True, allow_nan=False)
    return hashlib.sha256(data.encode("ascii")).hexdigest()


def load(path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def instant(value):
    ts = datetime.fromisoformat(value.replace("Z", "+00:00"))
    require(ts.tzinfo is not None, "ambiguous provider timestamp")
    return ts


def protected(api, root, base):
    repo = api.get(PREFIX)
    branch = api.get(PREFIX + "/branches/main")
    ref = api.get(PREFIX + "/git/ref/heads/main")
    require(repo["id"] == REPO_ID and repo["full_name"] == REPO and repo["default_branch"] == "main" and
            branch["name"] == "main" and branch["protected"] is True and branch["commit"]["sha"] == base and
            ref["ref"] == "refs/heads/main" and ref["object"]["type"] == "commit" and ref["object"]["sha"] == base,
            "protected deployment has moved")
    def git(*args):
        return subprocess.check_output(["git", *args],cwd=root,text=True).strip()
    require(git("rev-parse","HEAD") == base, "reader is not on protected B")
    entries = {}
    for path in GENERATION:
        info = git("ls-tree",base,"--",path).split()
        require(len(info) == 4 and info[0] in {"100644","100755"} and info[1] == "blob" and
                oid(info[2]) and info[3] == path, "incomplete deployed generation")
        entries[path] = info[:3]
        if path.endswith(".py"):
            require(not (root / path).is_symlink() and git("hash-object","--",path) == info[2],
                    "executable differs from deployed generation")
    require(node(repo["node_id"]), "missing repository node identity")
    return digest(entries),repo["node_id"]


def check_caller(root, base, head, preview):
    """Independently compare the workflow's immutable mode, type and blob on B, H and P."""
    def entry(rev):
        return subprocess.check_output(["git", "ls-tree", rev, "--", WORKFLOW], cwd=root, text=True).strip()

    expected = entry(base)
    require(re.fullmatch(r"100644 blob [0-9a-f]{40}\t" + re.escape(WORKFLOW), expected),
            "invalid protected admission caller")
    # The protected reader already obtained B/H for the canonical review. Read
    # P as an inert object. Neither the issuer nor the group checks out its files.
    if subprocess.run(["git", "cat-file", "-e", preview + "^{commit}"], cwd=root,
                      capture_output=True).returncode:
        subprocess.run(["git", "fetch", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head",
                        "--depth=1", "--filter=blob:none", "origin", preview], cwd=root, check=True, timeout=30)
    require(entry(head) == expected == entry(preview), "untrusted admission workflow on H or P")


def page_object(api, url, key):
    rows = []
    for page in range(1, 11):
        sep = "&" if "?" in url else "?"
        data = api.get(url + f"{sep}per_page=100&page={page}")
        part = data[key]
        require(isinstance(part,list) and type(data["total_count"]) is int, "unreadable native catalog")
        rows.extend(part)
        if len(rows) == data["total_count"]:
            require(len({r["id"] for r in rows}) == len(rows), "duplicate native row")
            return rows
        require(len(part) == 100 and len(rows) < data["total_count"], "incomplete native catalog")
    raise ValueError("Enqueue eligibility NOT_PROVEN: native pagination limit")


def publisher(api, number, base, head, rid, attempt, complete):
    wf = api.get(PREFIX + "/actions/workflows/queue-admission-request.yml")
    require(wf["path"] == WORKFLOW and wf["state"] == "active" and integer(wf["id"]), "wrong Ready workflow")
    runs = page_object(api, f"{PREFIX}/actions/workflows/{wf['id']}/runs?event=pull_request&head_sha={head}",
                       "workflow_runs")
    def same_pr(run):
        require(run["workflow_id"] == wf["id"] and run["path"] == WORKFLOW and run["event"] == "pull_request"
                and run["head_sha"] == head and run["repository"]["id"] == REPO_ID and integer(run["run_number"]),
                "wrong Ready run provenance")
        return not run["pull_requests"] or any(p["number"] == number for p in run["pull_requests"])
    matches = [r for r in runs if same_pr(r)]
    selected = [r for r in matches if r["id"] == rid]
    require(len(selected) == 1, "Ready run is absent")
    run = selected[0]
    require(run["run_attempt"] == attempt == 1 and integer(run["check_suite_id"]) and
            integer(run["actor"]["id"]) and run["actor"]["type"] == "User" and
            run["actor"]["id"] == run["triggering_actor"]["id"], "wrong Ready attempt or actor")
    require(len(run["pull_requests"]) == 1, "Ready run lacks a unique PR association")
    p = run["pull_requests"][0]
    require(p["number"] == number and p["base"]["sha"] == base and p["head"]["sha"] == head and
            p["base"]["ref"] == "main" and p["base"]["repo"]["id"] == REPO_ID and
            p["head"]["repo"]["id"] == REPO_ID, "Ready run cites another PR")
    for other in matches:
        if other["id"] == rid or other["run_number"] < run["run_number"]:
            continue
        require(other["run_number"] > run["run_number"] and other["status"] == "completed" and integer(other["run_attempt"]),
                "newer Ready request not settled")
        jobs = page_object(api, f"{PREFIX}/actions/runs/{other['id']}/attempts/{other['run_attempt']}/jobs", "jobs")
        require(len(jobs) == 1 and jobs[0]["name"] == INACTIVE and jobs[0]["conclusion"] == "skipped" and
                jobs[0]["run_id"] == other["id"] and jobs[0]["run_attempt"] == other["run_attempt"] and
                jobs[0]["head_sha"] == head, "a newer eligible or unresolved Ready request exists")
    jobs = page_object(api, f"{PREFIX}/actions/runs/{rid}/attempts/{attempt}/jobs", "jobs")
    require(len(jobs) == 1, "unexpected Ready job roster")
    j = jobs[0]
    match = re.fullmatch(re.escape("https://api.github.com"+PREFIX)+r"/check-runs/([1-9][0-9]*)",j["check_run_url"])
    require(match and integer(j["id"]) and j["run_id"] == rid and j["run_attempt"] == attempt and
            j["head_sha"] == head and j["name"] == CHECK, "wrong Ready producer")
    cid = int(match.group(1))
    check = api.get(f"{PREFIX}/check-runs/{cid}")
    require(check["id"] == cid and check["head_sha"] == head and check["app"]["id"] == 15368 and
            check["check_suite"]["id"] == run["check_suite_id"] and check["name"] == CHECK and
            check["details_url"] == f"https://github.com/{REPO}/actions/runs/{rid}/job/{j['id']}", "wrong native Ready check")
    status,conclusion = ("completed","success") if complete else ("in_progress",None)
    require(all(row["status"] == status and row["conclusion"] == conclusion for row in (run,j,check)),
            "Ready publisher did not reach its required lifecycle")
    receipt = None
    if complete:
        for name in STEPS:
            step = [s for s in j["steps"] if s["name"] == name]
            require(len(step) == 1 and step[0]["status"] == "completed" and step[0]["conclusion"] == "success",
                    "absent or unsuccessful Ready prerequisite")
        steps = [s for s in j["steps"] if s["name"].startswith(MARKER)]
        require(len(steps) == 1 and steps[0]["status"] == "completed" and steps[0]["conclusion"] == "success",
                "missing versioned Ready receipt")
        receipt = steps[0]["name"][len(MARKER):]
        require(re.fullmatch("[0-9a-f]{64}",receipt), "invalid versioned Ready receipt")
    return run,j["id"],cid,receipt


def verify_title(root, base, inputs):
    # Read only the immutable B object. Extract the existing pure validator;
    # independently pin its complete normalized source before passing it to Node.
    contents = subprocess.check_output(["git", "show", base + ":" + TITLE_WORKFLOW], cwd=root, text=True)
    start = contents.index("            const RELEASE_STAMP =")
    function = contents.index("            const validateTitle =", start)
    end = "\n            };"
    source = dedent(contents[start:contents.index(end, function) + len(end)])
    require(hashlib.sha256(source.encode()).hexdigest() == TITLE_PURE_SHA256, "unreviewed title validator")
    title, author, skip, actor = inputs
    payload = {"pr": {"title": title, "user": {"login": author}, "labels": ["skip-title-check"] if skip else []},
               "actor": actor}
    wrapper = """
const data = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
process.exitCode = (data.actor === 'dependabot[bot]' || validateTitle(data.pr).ok === true) ? 0 : 1;
"""
    node = shutil.which("node")
    require(node, "hosted Node interpreter unavailable")
    result = subprocess.run([node, "-e", source + wrapper], input=json.dumps(payload), text=True, cwd=root,
                            env={}, capture_output=True, timeout=5)
    require(result.returncode == 0, "current PR title failed protected policy")


def current_request(api, number, base, head, run, complete, expected_preview=None):
    path = f"{PREFIX}/pulls/{number}"
    pr = api.get(path)
    require(expected_preview is None or pr["merge_commit_sha"] == expected_preview, "Ready preview changed")
    labels = [x for x in pr["labels"] if x["name"] == "queue-admission"]
    require(pr["number"] == number and pr["state"] == "open" and pr["draft"] is False and
            pr["base"]["sha"] == base and pr["head"]["sha"] == head and pr["base"]["ref"] == "main" and
            pr["base"]["repo"]["id"] == REPO_ID and len(labels) == 1 and integer(labels[0]["id"]),
            "current labeled Ready H/B missing")
    require(node(pr["node_id"]) and (not complete or pr["mergeable"] is True), "current PR not proven mergeable")
    events = api.pages(f"{PREFIX}/issues/{number}/events")
    selected = []
    for e in events:
        name = e["event"]
        if name not in TRANSITIONS or (name in {"labeled","unlabeled"} and e["label"]["name"] != "queue-admission"):
            continue
        require(integer(e["id"]) and integer(e["actor"]["id"]), "incomplete transition")
        instant(e["created_at"])
        selected.append((e["created_at"],e["id"],name,e["actor"]["id"]))
    require(len({x[1] for x in selected}) == len(selected), "duplicate transition")
    labels_history = [x for x in selected if x[2] in {"labeled","unlabeled"}]
    require(labels_history, "original label event unavailable")
    labels_history.sort(key=lambda x:(instant(x[0]),x[1]))
    last = labels_history[-1]
    require(last[2] == "labeled" and last[3] == run["actor"]["id"] and
            instant(last[0]) <= instant(run["created_at"]) and
            (len(labels_history)==1 or instant(labels_history[-2][0]) != instant(last[0])),
            "original label actor or unambiguous delivery superseded")
    title, author = pr["title"], pr["user"]["login"]
    require(isinstance(title, str) and len(title) <= 1024 and isinstance(author, str) and author, "missing PR title identity")
    title_inputs = (title, author, any(x["name"] == "skip-title-check" for x in pr["labels"]), run["actor"]["login"])
    return labels[0]["id"],last[1],digest(sorted(selected)),pr["node_id"],title_inputs


def review_rows(api, number):
    rows = api.pages(f"{PREFIX}/pulls/{number}/reviews")
    require(all(integer(r["id"]) and integer(r["user"]["id"]) for r in rows) and
            len({r["id"] for r in rows}) == len(rows), "review identity unavailable")
    require(all(t["isResolved"] is True for t in api.threads(number)), "unresolved review threads")
    fields = [(r["id"], r["user"]["id"], r["user"]["login"], r["user"]["type"], r["commit_id"], r["state"],
               r["submitted_at"], r.get("body") or "") for r in rows]
    return rows,digest(sorted(fields))


def authority(api, user):
    login = user["login"]
    require(isinstance(login,str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9-]{0,38}",login) and integer(user["id"]),
            "invalid actor")
    result = api.get(f"{PREFIX}/collaborators/{login}/permission")
    require(result["permission"] in {"write","maintain","admin"} and result["user"]["id"] == user["id"] and
            result["user"]["login"].casefold() == login.casefold(), "current actor authority unavailable")


def _observe(api, root, number, base, head, rid, attempt, issued=None):
    complete = issued is None
    root = Path(root)
    require(integer(number) and integer(rid) and type(attempt) is int and attempt == 1 and
            oid(base) and oid(head) and base != head, "invalid requested subject")
    generation = protected(api,root,base)
    ready = load(root / GENERATION[2])
    policy = ready.protected_policy(root,base)
    obligation = load(root / GENERATION[3])
    run,job_id,check_id,marker = publisher(api,number,base,head,rid,attempt,complete)
    request = current_request(api,number,base,head,run,complete)
    verify_title(root, base, request[-1])
    rows,history = review_rows(api,number)
    require(policy.review_converged(rows), "pending changes requested")
    if complete:
        ready.complete_history(root,base,head)
        review = policy.canonical_review(root,number,head,base,rows)
    else:
        # These reads were already made by the protected observer in this same
        # Python process. Bind the exact inventory it accepted before stamping.
        accepted,accepted_rows,_proof = issued
        require(rows == accepted_rows and accepted["head_sha"] == head and accepted["protected_wrapper_sha"] == base and
                accepted["run_id"] == rid and accepted["run_attempt"] == attempt and
                accepted["requester"] == run["actor"]["login"], "published observation changed")
        review = accepted["review"]
    semantic = load(root / "scripts/ci/check-pr-semantic-review-currentness.py")
    records = [semantic.Review(r["user"]["login"],r["user"]["type"],r["state"],r.get("body") or "",
                               r["commit_id"],r["submitted_at"]) for r in rows]
    chosen = semantic.latest_valid_review(records,number)
    require(chosen is not None, "substantive review unavailable")
    matching = [r for r,record in zip(rows,records) if record == chosen[0]]
    require(len(matching) == 1 and matching[0]["user"]["login"] == review["reviewer"], "ambiguous selected review")
    reviewer = matching[0]["user"]
    requester = run["actor"]
    authority(api,requester);authority(api,reviewer)
    pr = obligation.verify_metadata(api, number, base, head) if complete else issued[2]
    require(pr["phase"] == "pr_preview_metadata" and pr["head"] == head and pr["base"] == base
            and oid(pr["preview"]) and oid(pr["preview_tree"]) and pr["preview"] not in {base, head},
            "missing exact native preview metadata")
    check_caller(root, base, head, pr["preview"])
    require(request == current_request(api,number,base,head,run,complete,expected_preview=pr["preview"]) and
            history == review_rows(api,number)[1] and
            generation == protected(api,root,base), "eligibility changed during proof")
    end_run,end_job,end_check,end_marker = publisher(api,number,base,head,rid,attempt,complete)
    require(end_job == job_id and end_check == check_id and end_marker == marker and
            end_run["actor"]["id"] == requester["id"] and end_run["check_suite_id"] == run["check_suite_id"],
            "native receipt changed")
    authority(api,requester);authority(api,reviewer)
    label_id,label_event_id,transitions,pr_node_id,title_inputs = request
    witness = dict(schema="native-enqueue-eligibility.v2", phase="ready_metadata_admission", repository_id=REPO_ID, repository_node_id=generation[1], pr_node_id=pr_node_id,
                   number=number,base=base,head=head,ready_run_id=rid,ready_attempt=attempt,ready_job_id=job_id,
                   ready_check_id=check_id,ready_suite_id=run["check_suite_id"],preview_tree=pr["preview_tree"],
                   preview=pr["preview"],requester_id=requester["id"],requester=requester["login"],
                   reviewer_id=reviewer["id"],reviewer=reviewer["login"],review_id=matching[0]["id"],
                   review_digest=review["subject_sha256"],label_id=label_id,label_event_id=label_event_id,
                   transition_digest=transitions,title_sha256=digest(title_inputs),review_history_digest=history,generation_digest=generation[0])
    witness["receipt_sha256"] = digest(witness)
    if complete:
        require(marker == witness["receipt_sha256"], "Ready receipt differs from current eligibility")
    return witness


def verify_current(api, root, number, base, head, ready_run_id, ready_attempt):
    """Return the exact comparable witness only when the completed receipt still matches."""
    return _observe(api,root,number,base,head,ready_run_id,ready_attempt)


def record_current(api, root, number, base, head, ready_run_id, ready_attempt, accepted, rows, proof):
    """Publish the digest while the same protected Ready observation is still running."""
    return _observe(api,root,number,base,head,ready_run_id,ready_attempt,(accepted,rows,proof))
