"""Validate independently authenticated native Rust Small run and check records."""

import re


REPOSITORY = "EffortlessMetrics/perl-lsp-swarm"
WORKFLOW = {"id": 280004607, "path": ".github/workflows/em-ci-routed-rust.yml"}
REQUIRED_CHECK = "Perl LSP Rust Small Result"
PRODUCT_JOBS = {
    "cx53": ("Perl LSP Rust Small on CX53", "Run Rust small lane"),
    "cx43": ("Perl LSP Rust Small on CX43", "Run Rust small lane"),
    "github": ("Perl LSP Rust Small on GitHub Hosted", "Run Rust small lane"),
    "fallback": ("Perl LSP Rust Small (Disk-Full Fallback)", "Run Rust small lane (fallback)"),
}
TERMINAL_STEPS = ("Evaluate routed result", "Prove rustfmt prevention contract", "Probe main-red refusal")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def exactly_one(matches, message):
    if len(matches) != 1:
        raise ValueError(message)
    return matches[0]


def has_step(job, name, conclusion):
    matches = [step for step in job["steps"] if step["name"] == name]
    return (len(matches) == 1 and matches[0]["status"] == "completed"
            and matches[0]["conclusion"] == conclusion)


def verify_selected_work(job_named, run_conclusion):
    router = job_named("Route Perl LSP Rust Small")
    require(router["conclusion"] == "success" and has_step(router, "Decide target runner", "success"),
            "router did not execute")

    lanes = {key: job_named(job) for key, (job, _) in PRODUCT_JOBS.items()}
    passed = [key for key, job in lanes.items() if job["conclusion"] == "success"]
    selected = exactly_one(passed, "absent or duplicate successful Rust proof")
    require(has_step(lanes[selected], PRODUCT_JOBS[selected][1], "success"),
            "selected Rust command did not succeed")

    expected_jobs = {selected}
    if selected == "fallback":
        failed = [key for key in ("cx53", "cx43") if lanes[key]["conclusion"] == "failure"]
        primary = exactly_one(failed, "no unique failed primary for fallback")
        require(has_step(lanes[primary], "Preflight disk and toolchain", "failure")
                and has_step(lanes[primary], PRODUCT_JOBS[primary][1], "skipped"),
                "fallback after launched product or unproven preflight")
        expected_jobs.add(primary)
        require(run_conclusion in ("failure", "success"), "inconsistent preflight recovery")
    else:
        require(run_conclusion == "success", "unsuccessful primary run")

    for key, job in lanes.items():
        if key not in expected_jobs:
            require(job["conclusion"] == "skipped", "unexpected additional product route")


def native_leaf(capture, *, base, head, ref, run_id, attempt):
    for sha in (base, head):
        require(re.fullmatch(r"[0-9a-f]{40}", sha) and sha != "0" * 40, "invalid B/G")
    require(base != head and re.fullmatch(r"gh-readonly-queue/main/pr-[1-9][0-9]*-" + base, ref),
            "wrong group ref")
    require(type(attempt) is int and type(run_id) is int and min(attempt, run_id) > 0,
            "invalid owner run/attempt")

    run = capture["run"]
    require(capture["workflow"] == WORKFLOW, "wrong native producer")
    expected_run = {
        "id": run_id, "run_attempt": attempt, "event": "merge_group", "status": "completed",
        "workflow_id": WORKFLOW["id"], "path": WORKFLOW["path"], "repository_id": 1244101844,
        "head_repository_id": 1244101844, "head_sha": head, "head_branch": ref,
    }
    require(all(run[key] == value for key, value in expected_run.items())
            and capture["parents"][:1] == [base], "wrong owner run or subject")
    require(capture["list"] == {"total_count": 1, "runs": [run]}
            and capture["attempt"] == capture["final"] == run,
            "missing, ambiguous or changed owner attempt")

    jobs = capture["jobs"]
    require(len(jobs) == capture["total_jobs"] <= 100
            and len({job["id"] for job in jobs}) == len(jobs), "incomplete or duplicate native jobs")
    for job in jobs:
        require((job["run_id"], job["run_attempt"], job["head_sha"]) == (run_id, attempt, head),
                "stale native job")

    def job_named(name):
        job = exactly_one([job for job in jobs if job["name"] == name], "missing or duplicate " + name)
        require(job["status"] == "completed", "incomplete " + name)
        return job

    terminal = job_named(REQUIRED_CHECK)
    url = f"https://github.com/{REPOSITORY}/actions/runs/{run_id}/job/{terminal['id']}"
    expected_check = {
        "id": terminal["id"], "app_id": 15368, "suite_id": run["check_suite_id"], "head_sha": head,
        "name": REQUIRED_CHECK, "details_url": url, "status": "completed", "conclusion": terminal["conclusion"],
    }
    require(capture["check"] == expected_check and terminal["html_url"] == url, "wrong required check")
    require(terminal["conclusion"] == "success", f"Rust Small {terminal['conclusion']}, owner job {terminal['id']}")
    require(all(has_step(terminal, name, "success") for name in TERMINAL_STEPS), "incomplete required terminal")
    verify_selected_work(job_named, run["conclusion"])
    return {
        "result": "success",
        "outputs": {"subject": f"{base}:{head}:{run_id}:{attempt}", "producer_job_id": str(terminal["id"])},
    }
