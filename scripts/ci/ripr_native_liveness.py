"""Read the RIPR part of a native group without treating other CI jobs as RIPR."""
import json
import subprocess

NATIVE = "ci-group.yml"
CALLS = {"RIPR proof", "RIPR recovery"}
LEAVES = {
    "Route ripr runner", "ripr+ on Self-Hosted (rust-standard)", "ripr+ on GitHub Hosted",
    "ripr+ (Disk-Full Fallback)", "Seed ripr rust cache", "ripr+ New Gap Gate",
}
TERMINAL = "ripr+ New Gap Gate"


def api(endpoint, paginate=False):
    args = ["gh", "api", endpoint]
    if paginate:
        args.extend(["--paginate", "--slurp"])
    return json.loads(subprocess.check_output(args, text=True))


def native_runs(repo, read=api):
    """Retain the existing three-page window independently for each source."""
    path = f"repos/{repo}/actions/workflows/{NATIVE}/runs?event=merge_group&per_page=100"
    seen = {}
    for page in range(1, 4):
        rows = read(f"{path}&page={page}")["workflow_runs"]
        for source in rows:
            if source["event"] != "merge_group" or source["path"] != f".github/workflows/{NATIVE}":
                raise ValueError("unexpected native group run source")
            run = {k: source[k] for k in ("id", "status", "conclusion", "run_attempt", "event",
                                         "created_at", "updated_at", "head_sha", "head_branch")}
            run.update(head_repository=source["head_repository"]["full_name"], pull_requests=[],
                       liveness_source=NATIVE)
            seen.setdefault(run["id"], run)
        if len(rows) < 100:
            break
    return list(seen.values())


def attempt_jobs(repo, run, read=api):
    rid, attempt = run["id"], run.get("run_attempt")
    if type(rid) is not int or type(attempt) is not int or min(rid, attempt) < 1:
        raise ValueError("missing native attempt")
    pages = read(f"repos/{repo}/actions/runs/{rid}/attempts/{attempt}/jobs?per_page=100", True)
    jobs = [job for page in pages for job in page["jobs"]]
    if (not pages or any(page["total_count"] != len(jobs) for page in pages)
            or len({job["id"] for job in jobs}) != len(jobs)
            or any(job["run_id"] != rid or job["run_attempt"] != attempt
                   or job["head_sha"] != run["head_sha"] for job in jobs)):
        raise ValueError("incomplete or mismatched native attempt jobs")
    return jobs


def observe(run, jobs):
    names = {}
    for job in jobs:
        name = job["name"]
        parts = name.split(" / ")
        relevant = name in {TERMINAL, "Draft PR guard"} or (parts[0] in CALLS)
        if not relevant:
            continue
        if (name in names or (len(parts) == 1 and name in CALLS and job["conclusion"] != "skipped")
                or (len(parts) > 1 and (len(parts) != 2 or parts[1] not in LEAVES))
                or job["status"] not in {"queued", "pending", "waiting", "requested", "in_progress",
                                         "completed"}):
            raise ValueError("unrecognized or duplicate native RIPR job")
        names[name] = job
    leaves = [j for name, j in names.items() if " / " in name and j["conclusion"] != "skipped"]
    active = [j for j in leaves if j["status"] == "in_progress"]
    run["job_count"] = len(leaves)
    terminal = names.get(TERMINAL, {})
    if terminal.get("status") == "completed" and terminal.get("conclusion") in {"success","failure"}:
        run.update(status="completed", conclusion=terminal["conclusion"])
    elif run["status"] == "completed" and run["conclusion"] == "cancelled":
        pass  # The classifier needs the attempt-specific leaf count even on parent cancellation.
    elif active:
        steps = [step["name"] for job in active for step in job["steps"] if step["status"] == "in_progress"]
        run.update(status="in_progress", conclusion=None,
                   progress=dict(total_count=len(leaves), completed_count=sum(
                       j["status"] == "completed" for j in leaves), in_progress_steps=steps))
    elif run["status"] == "completed":
        run["native_observation_error"] = "terminal native RIPR job unavailable"
    else:
        guard = names.get("Draft PR guard", {})
        if jobs and not leaves and guard.get("conclusion") != "success":
            run["native_observation_error"] = "RIPR prerequisite has not succeeded"
        run.update(status="queued", conclusion=None)


def snapshot(repo, run, as_of, retains_memory, read=api, *, observed=False):
    if run["status"] == "completed":
        if not retains_memory(run, as_of):
            return
        if run["conclusion"] != "cancelled" and not observed:
            return
    try:
        observe(run, attempt_jobs(repo, run, read))
    except (KeyError, TypeError, ValueError, subprocess.CalledProcessError) as exc:
        run.update(status="unknown", job_count=None,
                   native_observation_error=f"unreadable RIPR jobs ({type(exc).__name__})")
