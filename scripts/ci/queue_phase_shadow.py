"""Reconcile one product-only shadow check from the current protected default branch."""
import json
import os
import re
import subprocess
from pathlib import Path
from urllib.parse import urlencode

REPO = "EffortlessMetrics/perl-lsp-swarm"
ID = 1244101844
APP = 15368
SHA = r"[a-f0-9]{40}"
SITE = "https://github.com/" + REPO
NAME = "Queue phase result"
PUBLISHER = ".github/workflows/queue-phase-shadow.yml"
SELECT = "Select the GitHub-hosted native group worker"
RECORD = "Bind completed product proof to the native group attempt"
VERIFY = "Require complete current GitHub-hosted group proof"

# Each job must finish successfully and its listed production steps must actually run.
# The selected Rust and RIPR terminals verify their native receipt and exact attempt.
ROOTS = {
    "ci.yml": {
        "Verify CI subject": ["Validate CI event", "Select facade checks on cumulative protected branch changes"],
        "Bind CI to the current run": [],
        "Conflict marker check": ["Require the exact CI subject and both prerequisites", "Check for conflict markers"],
        "Compile All Targets (bit-rot guard)": ["Verify checkout before compiling",
            "Compile all targets (catches integration-test + bench bit-rot)", "Required merge surface"],
    },
    "em-ci-routed-rust.yml": {
        "Route Perl LSP Rust Small": [SELECT],
        "Perl LSP Rust Small on GitHub Hosted": ["Verify native Rust Small checkout", "Run Rust small lane", RECORD],
        "Perl LSP Rust Small Result": ["Evaluate routed result", VERIFY],
    },
    "ripr.yml": {
        "Route ripr runner": [SELECT],
        "ripr+ on GitHub Hosted": ["Verify native RIPR checkout", "Generate PR evidence",
            "Generate repo-wide RIPR+ baseline receipt", "Enforce new RIPR gap quality gate",
            "Upload ripr PR evidence", RECORD],
        "ripr+ New Gap Gate": ["Evaluate routed result", VERIFY],
    },
    "merge-group-title-check.yml": {"validate-title": ["Validate merge-group title"]},
}
REQUIRED = {"Compile All Targets (bit-rot guard)", "Conflict marker check",
            "Perl LSP Rust Small Result", "ripr+ New Gap Gate", "validate-title"}
CONTROLS = [".github", ".ci", ".cargo", "ci", "scripts", "xtask", "policy", "justfile",
            "Cargo.lock", "Cargo.toml", "rust-toolchain.toml", "rustfmt.toml", ":(glob)crates/xtask*/**"]


TIMEOUT_TITLE = "Native evidence read timed out"


class Refused(ValueError):
    pass


class Pending(Refused):
    pass


def require(ok, message):
    if not ok:
        raise Refused(message)


def api(path, method="GET", body=None):
    cmd = ["gh", "api", "--method", method, "repos/" + REPO + "/" + path]
    if body is not None:
        cmd += ["--input", "-"]
    return json.loads(subprocess.check_output(cmd, text=True,
                      input=json.dumps(body) if body is not None else None, timeout=12))


def sole(rows, message):
    require(len(rows) == 1, message)
    return rows[0]


def current(get, base, group, branch):
    main = get("branches/main")
    ref = get("git/ref/heads/" + branch)
    commit = get("git/commits/" + group)
    require(commit["sha"] == group and [parent["sha"] for parent in commit["parents"]] == [base],
            "native squash commit must have exactly the current protected base as parent")
    require(main["protected"] is True and main["name"] == "main" and main["commit"]["sha"] == base
            and ref["ref"] == "refs/heads/" + branch and ref["object"]["type"] == "commit" and ref["object"]["sha"] == group, "protected main or queue ref changed")


def compare_sources(base, group):
    require(subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip() == base,
            "observer checkout differs from protected main")
    origin = subprocess.check_output(["git", "remote", "get-url", "origin"], text=True).strip()
    require(origin in (SITE, SITE + ".git"), "group fetch requires the protected product remote")
    subprocess.run(["git", "fetch", "--no-tags", "--depth=1", "--filter=blob:none", "origin", group],
                   check=True, timeout=50)
    diff = subprocess.run(["git", "diff", "--quiet", "--no-renames", "--no-ext-diff", "--no-textconv", base, group, "--", *CONTROLS])
    require(diff.returncode == 0, "group changed the reviewed product CI controls")


def matching_checks(get, group, name):
    rows = get(f"commits/{group}/check-runs?" + urlencode({"filter":"all", "check_name":name, "per_page":100}))
    require(rows["total_count"] == len(rows["check_runs"]) <= 100, "incomplete check list")
    return rows["check_runs"]


def app_check(row, name, group):
    return (row["app"]["id"] == APP and row["app"]["slug"] == "github-actions"
            and row["name"] == name and row["head_sha"] == group)


def jobs_for(get, run):
    prefix = f"actions/runs/{run['id']}/attempts/1/jobs?per_page=100&page="
    page = get(prefix + "1")
    total = page["total_count"]
    if total == 0 and run["status"] != "completed":
        raise Pending("native workflow has not scheduled jobs")
    require(0 < total <= 300, "invalid or not-yet-scheduled job roster")
    rows = list(page["jobs"])
    for num in range(2, (total+99)//100+1):
        more = get(prefix + str(num))
        require(more["total_count"] == total, "job roster changed")
        rows.extend(more["jobs"])
    require(len(rows) == len({j["id"] for j in rows}) == total, "incomplete job roster")
    return rows


def snapshot(get, group, branch):
    evidence = []
    for filename, demanded in ROOTS.items():
        workflow = get("actions/workflows/" + filename)
        path = ".github/workflows/" + filename
        require(workflow["path"] == path and workflow["state"] == "active", "wrong native workflow")
        runs = get(f"actions/workflows/{workflow['id']}/runs?" +
                   urlencode({"head_sha":group, "event":"merge_group", "per_page":2}))
        if runs["total_count"] == 0:
            raise Pending("awaiting native run: " + filename)
        require(runs["total_count"] == 1, "missing or duplicate native run")
        run = sole(runs["workflow_runs"], "missing or ambiguous run")
        require(run["workflow_id"] == workflow["id"] and run["path"] == path and
                run["event"] == "merge_group" and run["head_sha"] == group and run["head_branch"] == branch and
                run["repository"]["id"] == run["head_repository"]["id"] == ID and run["run_attempt"] == 1,
                "wrong native run, source or attempt")
        require(run["status"] in ("queued", "in_progress", "completed", "waiting", "requested", "pending"),
                "unknown native run state")
        if run["status"] == "completed":
            require(run["conclusion"] in ("success", "failure"), "native workflow was cancelled or inconclusive")
        # A failure outside the required jobs is advisory; check the selected jobs themselves.
        jobs = jobs_for(get, run)
        for name, steps in demanded.items():
            candidates = [j for j in jobs if j["name"] == name]
            if not candidates and run["status"] != "completed":
                raise Pending("awaiting selected job: " + name)
            job = sole(candidates, "missing or duplicate native job: " + name)
            if run["status"] != "completed" and job["status"] in ("queued", "in_progress", "waiting", "requested", "pending"):
                raise Pending("awaiting selected job: " + name)
            url = f"{SITE}/actions/runs/{run['id']}/job/{job['id']}"
            hosted = "ubuntu-24.04" if filename in ("ci.yml", "merge-group-title-check.yml") or name == "ripr+ on GitHub Hosted" else "ubuntu-latest"
            require(job["labels"] == [hosted], "wrong worker runner for " + name)
            require(job["run_id"] == run["id"] and job["run_attempt"] == 1 and job["head_sha"] == group
                    and job["html_url"] == url and job["status"] == "completed" and job["conclusion"] == "success",
                    "native job did not succeed on the current group: " + name)
            for step in steps:
                s = sole([s for s in job["steps"] if s["name"] == step], "missing or ambiguous step: " + step)
                require(s["status"] == "completed" and s["conclusion"] == "success", "incomplete step: " + step)
            if name in REQUIRED:
                check = sole(matching_checks(get, group, name), "missing or duplicate required check: " + name)
                require(app_check(check, name, group) and check["status"] == "completed" and
                        check["conclusion"] == "success" and check["check_suite"]["id"] == run["check_suite_id"] and
                        check["details_url"] == url and job["check_run_url"] ==
                        f"https://api.github.com/repos/{REPO}/check-runs/{check['id']}", "wrong check issuer or job")
            evidence.append((filename, run["id"], name, job["id"]))
    return evidence


def reconcile(env, event, call=api, compare=compare_sources):
    run = event["workflow_run"]
    group, branch = run["head_sha"], run["head_branch"]
    match = re.fullmatch(r"gh-readonly-queue/main/pr-[1-9][0-9]*-(" + SHA + r")", branch)
    require(match, "wrong singleton queue ref")
    b = match[1]
    observer = env["GITHUB_SHA"]
    require(env["GITHUB_EVENT_NAME"] == "workflow_run" and env["GITHUB_REF"] == "refs/heads/main" and
            env["GITHUB_REPOSITORY"] == REPO and env["GITHUB_REPOSITORY_ID"] == str(ID) and
            env["GITHUB_WORKFLOW_REF"] == REPO + "/" + PUBLISHER + "@refs/heads/main" and
            env["GITHUB_WORKFLOW_SHA"] == observer and re.fullmatch(SHA, observer) and event["repository"]["id"] == ID and
            event["action"] in ("in_progress", "completed") and run["event"] == "merge_group" and
            run["repository"]["id"] == run["head_repository"]["id"] == ID and
            re.fullmatch(SHA, b) and re.fullmatch(SHA, group) and group != b and "0"*40 not in (b, group) and
            run["path"] in {".github/workflows/" + name for name in ROOTS}, "wrong protected observer event")
    observed = call(f"actions/runs/{int(run['id'])}")
    require(all(observed[k] == run[k] for k in ("id","path","head_sha","head_branch","event","workflow_id"))
            and observed["repository"]["id"] == observed["head_repository"]["id"] == ID, "wrong upstream run")
    key = f"queue-phase-shadow/v1/{b}/{group}"
    url = SITE + "/actions/runs/" + str(int(env["GITHUB_RUN_ID"]))
    existing = matching_checks(call, group, NAME)
    check = None
    if existing:
        check = sole(existing, "ambiguous shadow checks")
        owner = re.fullmatch(re.escape(SITE) + r"/actions/runs/([1-9][0-9]*)", check.get("details_url") or "")
        require(app_check(check, NAME, group) and check["external_id"] == key and owner, "unrecognized shadow issuer")
        publisher = call("actions/runs/" + owner[1])
        require(publisher["path"] == PUBLISHER and publisher["event"] == "workflow_run"
                and publisher["head_sha"] == b and publisher["repository"]["id"] == ID, "unrecognized publisher")
    # Only a proven prior shadow for this exact B:G may be revoked after retirement.
    try:
        require(observer == b, "protected observer advanced beyond the group base")
        current(call, b, group, branch)
        compare(b, group)
        first = snapshot(call, group, branch)
        require(first == snapshot(call, group, branch), "native attempt or selected evidence changed")
        current(call, b, group, branch)
        for run_id in sorted({rid for _, rid, _, _ in first}):
            live = call(f"actions/runs/{run_id}")
            require(live["id"] == run_id and live["head_sha"] == group and live["run_attempt"] == 1,
                    "native run changed or was retried before publication")
    except subprocess.TimeoutExpired:
        # Invalidate an old success until a complete current read can restore it.
        if check and check["conclusion"] == "success":
            updated = call("check-runs/" + str(int(check["id"])), "PATCH", {
                "status": "completed", "conclusion": "action_required",
                "output": {"title": TIMEOUT_TITLE, "summary": "A later callback must revalidate this group."}})
            require(updated["id"] == check["id"] and updated["conclusion"] == "action_required",
                    "unexpected timeout update receipt")
        raise
    except (ValueError, KeyError, subprocess.SubprocessError) as error:
        if check and check["conclusion"] in ("success", "action_required"):
            call("check-runs/" + str(int(check["id"])), "PATCH", {"status":"completed", "conclusion":"failure"})
        if isinstance(error, Pending) and check is None:
            print(error)
            return
        raise
    output = {"title": "Verified current native product checks",
              "summary": "\n".join(f"- {name}: {SITE}/actions/runs/{rid}/job/{jid}" for _,rid,name,jid in first)}
    if check:
        require(check["status"] == "completed", "unexpected shadow check status")
        if check["conclusion"] == "success":
            return
        require(check["conclusion"] == "action_required" and (check.get("output") or {}).get("title") == TIMEOUT_TITLE,
                "previous shadow was revoked; use a new group")
        result = call("check-runs/" + str(int(check["id"])), "PATCH",
                      {"status": "completed", "conclusion": "success", "output": output})
        require(result["id"] == check["id"] and result["details_url"] == check["details_url"],
                "unexpected shadow update receipt")
    else:
        body = {"name":NAME, "head_sha":group, "status":"completed", "conclusion":"success",
                "details_url":url, "external_id":key, "output":output}
        result = call("check-runs", "POST", body)
        require(result["details_url"] == url, "unexpected shadow publication URL")
    require(app_check(result, NAME, group) and result["external_id"] == key and
            result["status"] == "completed" and result["conclusion"] == "success", "unexpected shadow publication receipt")


if __name__ == "__main__":
    reconcile(os.environ, json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text()))
