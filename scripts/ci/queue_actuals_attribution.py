"""Join one queue-actuals sample to the native attempt receipts and landed squash chain."""

from __future__ import annotations

from collections import defaultdict
from contextlib import contextmanager
from datetime import datetime
import hashlib
import json
from pathlib import Path
import re
import sys

if __package__:
    from .aggregate_lane_history import percentile
else:
    from aggregate_lane_history import percentile


WORKFLOW = ".github/workflows/native-queue.yml"
RESULT = "Perl LSP CI Result"
BUDGET = 20 * 60
ADMISSION = ["configuration", "conflicts", "formatting"]


class Mismatch(ValueError):
    """A stable attribution refusal with no remote payload."""


def require(condition, message):
    if not condition:
        raise Mismatch(message)


def sha(value):
    require(
        isinstance(value, str) and re.fullmatch("[0-9a-f]{40}", value) and value != "0" * 40,
        "invalid Git object",
    )
    return value


def unique(pairs):
    require(len(pairs) == len(dict(pairs)), "duplicate receipt field")
    return dict(pairs)


def canonical(value):
    # Native plan digests and exact JSON comparisons must preserve scalar types.
    return json.dumps(value, sort_keys=True, allow_nan=False).encode()


def receipt(directory, filename, expected=None):
    require(re.fullmatch(r"[a-zA-Z0-9_-]+[.]json", filename), "invalid receipt filename")
    path = directory / filename
    require(
        not directory.is_symlink() and not path.is_symlink() and path.is_file()
        and path.stat().st_size <= 16 << 20,
        "invalid receipt path",
    )
    data = path.read_bytes()
    if expected is not None:
        require(hashlib.sha256(data).hexdigest() == expected, "receipt digest mismatch")
    return json.loads(data, object_pairs_hook=unique)


def checked_steps(directory, result):
    anchors = result["step_sha256"]
    require(
        isinstance(anchors, dict)
        and set(anchors) == {"subject.json", "plan.json", "admission.json", "qualification.json"}
        and all(digest256(value) for value in anchors.values()),
        "missing native step evidence",
    )
    return {key[:-5]: receipt(directory, key, digest) for key, digest in anchors.items()}


def retain_reports(directory, step, reports):
    observed = step["reports"]
    require(isinstance(observed, dict), "missing selected reports")
    for filename, digest in observed.items():
        require(digest256(digest) and filename not in reports, "invalid or repeated report binding")
        reports[filename] = receipt(directory, filename, digest)


@contextmanager
def native_readers():
    # The queue executables use sibling imports. Also support package callers
    # without permanently changing their search path or importing from G.
    local = str(Path(__file__).resolve().parent)
    if __package__:
        sys.path.insert(0, local)
    try:
        import native_queue
        import native_receipts
        import native_surface

        yield native_queue, native_receipts, native_surface
    finally:
        if __package__:
            sys.path.remove(local)


def verify_step(directory, plan, step, retained):
    require(
        step["reports"] == retained.reports(step["id"], plan, directory),
        "wrong selected reports",
    )


def verify_reports(directory, plan, steps, reports):
    """Use the same trusted readers as the producer, including conditional evidence."""
    with native_readers() as (queue, retained, _):
        for phase in ("admission", "qualification"):
            for step in steps[phase]["results"]:
                verify_step(directory, plan, step, retained)
        queue.validate_editors(plan, reports["product-run.json"], directory)


def verify_paths(subject, paths, read):
    """Compare the complete B..G path set. Refuse a saturated GitHub file list."""
    base, head = sha(subject["base"]), sha(subject["head"])
    diff = read(f"compare/{base}...{head}?per_page=1")
    files = diff["files"]
    require(
        diff["status"] == "ahead" and diff["merge_base_commit"]["sha"] == base
        and isinstance(files, list) and 0 < len(files) < 300,
        "unverified group diff",
    )
    actual = set()
    for item in files:
        require(item["status"] in {"added", "modified", "removed", "renamed", "copied", "changed"},
                "unknown file change")
        actual.add(item["filename"])
        if item["status"] == "renamed":
            actual.add(item["previous_filename"])
    require(
        names(paths) and set(paths) == actual
        and all(not set(p.split("/")) & {"", ".", ".."} and "\0" not in p for p in paths),
        "wrong candidate paths",
    )


def names(values):
    return (
        isinstance(values, list)
        and all(isinstance(v, str) and v for v in values)
        and len(set(values)) == len(values)
    )


def digest256(value):
    return isinstance(value, str) and re.fullmatch("[a-f0-9]{64}", value) and value != "0" * 64


def extension(reports, identity, results):
    """The extension runs its real tests on the selected server without a Cargo test suite."""
    (server,) = [r for r in results if r["id"] == "build:perllsp"]
    record = reports["extension-tests.json"]
    node = record["node_helpers"]
    require(
        record["subject"] == identity
        and record["perllsp_sha256"] == server["sha256"]
        and digest256(record["jest_sha256"])
        and type(record["passed_cases"]) is int
        and type(record["passed_suites"]) is int
        and record["passed_cases"] >= record["passed_suites"] > 0
        and record["grammar_fixtures"]
        and names(record["grammar_fixtures"])
        and type(node["passed"]) is int
        and type(node["total"]) is int
        and node["passed"] > 0
        and names(node["skipped"])
        and node["total"] == node["passed"] + len(node["skipped"]),
        "unbound or incomplete extension proof",
    )
    server["extension"] = {
        k: record[k]
        for k in ("node_helpers", "passed_cases", "passed_suites", "jest_sha256", "grammar_fixtures")
    }


def verify_surface_command(report, head, source):
    """Check the shell producer independently of the libtest case ledger."""
    names = re.findall(r"^# required merge surface command \d+: (.*)$", source.decode(), re.M)
    expected = dict(
        schema_version=1,
        kind="required_merge_surface_admission",
        result="pass",
        head=head,
        head_at_receipt=head,
        tracked_tree_clean=True,
        exit_code=0,
        script_sha256=hashlib.sha256(source).hexdigest(),
        command_names=names,
        commands_required=len(names),
        commands_attempted=len(names),
    )
    require(
        names and isinstance(report, dict)
        and all(type(report.get(k)) is type(v) and report[k] == v for k, v in expected.items()),
        "unverified merge surface command receipt",
    )


def require_empty_runtime_allowed(paths):
    # An empty Cargo receipt can be legitimate for documentation. It
    # cannot establish proof of a changed Rust source or build context.
    if __package__:
        from .queue_product_inputs import BUILD, CONTROL
    else:
        from queue_product_inputs import BUILD, CONTROL

    require(
        not any(p.endswith((".rs", "/Cargo.toml", "/Cargo.lock")) or p.startswith(BUILD + CONTROL)
                for p in paths),
        "missing runtime for changed Rust or CI inputs",
    )


def product_obligations(plan):
    selected = plan["obligations"]
    require(isinstance(selected, list) and names([r["id"] for r in selected]),
            "invalid or duplicate product obligation")
    for target in selected:
        kind = target["kind"]
        require(kind in ("product", "test", "doc", "check", "lint", "examples"), "unknown product type")
        require((kind == "product") == target["id"].startswith("build:"), "wrong build obligation")
    return selected


def product(reports, plan, row):
    """Use trusted local verification code. Never import code from a downloaded run."""
    subject = plan["subject"]
    record = reports["product-run.json"]
    expected = reports["product-plan.json"]
    identity = {key: subject[key] for key in ("base", "head", "tree")}
    identity.update(run_id=str(row["run_id"]), run_attempt=str(row["attempt"]))
    require(record["subject"] == identity, "wrong product attempt")
    obligations = plan["obligations"]
    surface = reports.get("merge-suites.json")
    require((surface is not None) == ("merge-surface" in obligations), "wrong merge surface selection")
    split = "split_xtask" in expected["plan"]
    if surface is not None:
        require(
            obligations.index("product-plan") < obligations.index("merge-surface") < obligations.index("product"),
            "misordered merge surface",
        )
        if not split:
            require(
                not {"shared_xtask", "xtask_census"}.intersection(surface)
                and not any({"context_sha256", "full_census"}.intersection(r) for r in surface["runs"]),
                "unexpected shared merge surface",
            )
    if split:
        require(expected["plan"]["split_xtask"] is True and surface is not None, "missing merge surface")
    with native_readers() as (queue, _, verifier):
        if surface is not None:
            source = Path(__file__).with_name(verifier.SCRIPT.name).read_bytes()
            verify_surface_command(reports.get("merge-surface.json"), identity["head"], source)
        if hasattr(verifier, "sharing_row"):
            queue.validate_product(plan, expected, record, surface)
        else:
            # Historical unsplit producers lack the combined verifier.
            require(not split, "unsupported merge surface")
            if surface is not None:
                verifier.validate(source.decode(), surface)
            queue.validate_product(plan, expected, record)
    require(
        plan["paths"] and names(plan["paths"]) and record["plan"]["changed_paths"] == sorted(plan["paths"]),
        "stale product plan",
    )
    selected = product_obligations(record["plan"])
    results = []
    for target, actual in zip(selected, record["results"], strict=True):
        result = {"id": target["id"], "rebuilt": actual.get("rebuilt"), "fresh": actual.get("fresh")}
        kind = target["kind"]
        if kind == "product":
            require(
                target["package"]
                and target["id"] == "build:" + target["package"]
                and digest256(actual["sha256"])
                and actual["profile"] == "dev"
                and names(actual["features"]),
                "unverified product identity",
            )
            result.update({k: actual[k] for k in ("target", "executable", "sha256", "profile", "features")})
        if kind in ("test", "doc"):
            require(digest256(actual["case_sha256"]), "missing runtime digest")
            result.update(cases=actual["passed_cases"], case_sha256=actual["case_sha256"])
        require(
            (split and target["id"] == "test:xtask:default" and kind == "test")
            or not {"shared_preparation", "shared_fresh"}.intersection(actual),
            "unplanned shared preparation",
        )
        if kind == "test":
            require(
                target["profile"] == "test" and names(target["features"])
                and all(digest256(v) for v in actual["companion_sha256"].values()),
                "invalid test profile or companion",
            )
            result["companion_sha256"] = actual["companion_sha256"]
            result["suites"] = []
            for suite, proof in zip(target["suites"], actual["suites"], strict=True):
                require(
                    names(proof["features"]) and digest256(proof["sha256"]) and digest256(proof["case_sha256"]),
                    "missing suite evidence",
                )
                result["suites"].append(dict(
                    suite,
                    cases=proof["passed_cases"],
                    case_sha256=proof["case_sha256"],
                    sha256=proof["sha256"],
                    executable=proof["executable"],
                    features=proof["features"],
                ))
                if "partition" in proof:
                    require(split, "unplanned partial test suite")
                    result["suites"][-1]["partition"] = proof["partition"]
        results.append(result)
    if "extension-tests" in obligations:
        require(
            obligations.index("product") < obligations.index("extension-tests"), "premature extension"
        )
        extension(reports, identity, results)
    if not record["passed_cases"]:
        require(record["plan"]["runtime_packages"] == [], "missing selected runtime")
        require_empty_runtime_allowed(plan["paths"])
        require(
            not selected or (len(results) == 1 and "extension" in results[0]),
            "zero-case or compile-only result",
        )
    return results


def native(report, row, evidence, read):
    require(evidence is not None, "missing native evidence")
    rid, index, head = row["run_id"], row["attempt"], row["head"]
    directory = evidence / f"native-{rid}-{index}-{head}"
    result = receipt(directory, "result.json")
    steps = checked_steps(directory, result)
    plan, subject = steps["plan"], steps["subject"]
    reports = {}
    digest = hashlib.sha256(canonical(plan)).hexdigest()
    require(
        plan["schema"] == "native-queue.v1"
        and plan["run_id"] == str(rid)
        and plan["run_attempt"] == str(index)
        and plan["repo"].lower() == report["repository"].lower()
        and plan["workflow"] == WORKFLOW
        and subject["phase"] == "qualification"
        and subject["queue_eligible"] is True
        and subject["head"] == head
        and plan["subject"] == subject == result["subject"] == receipt(directory, "current.json")
        and result["plan_sha256"] == digest
        and result["status"] == "passed"
        and result["phase"] == "qualification",
        "missing or stale attempt proof",
    )
    members = subject["members"]
    require(
        isinstance(members, list) and members and all(
            m["draft"] is False and m["title_kind"] in {"issue", "exempt"}
            and digest256(m["title_body_sha256"]) and type(m["number"]) is int and m["number"] > 0
            for m in members
        ),
        "ineligible member",
    )
    verify_paths(subject, plan["paths"], read)
    policy = sha(plan["policy"])
    require(read(f"contents/{WORKFLOW}?ref={head}")["sha"] == policy, "wrong policy generation")
    executed = []
    for phase in ("admission", "qualification"):
        items = steps[phase]
        require(
            items["phase"] == phase and items["plan_sha256"] == digest and items["results"],
            "missing phase",
        )
        if phase == "admission":
            require(
                [s["id"] for s in items["results"]] == ADMISSION,
                "wrong admission sequence",
            )
        for step in items["results"]:
            require(
                isinstance(step["id"], str) and step["id"] and step["status"] == "passed",
                "unexecuted obligation",
            )
            retain_reports(directory, step, reports)
            executed.append(step["id"])
    require(
        plan["obligations"] == executed
        and "product" in executed
        and "product-plan" in executed
        and "trusted-policy" in executed
        and executed.index("product-plan") < executed.index("product")
        and len(set(executed)) == len(executed),
        "wrong obligation sequence",
    )
    verify_reports(directory, plan, steps, reports)
    row.update(
        base=sha(subject["base"]),
        tree=sha(subject["tree"]),
        policy=policy,
        paths=plan["paths"],
        selected_and_executed=executed,
        step_sha256=result["step_sha256"],
        product=product(reports, plan, row),
    )
    return subject["members"]


def matches_job(row, conclusion="success"):
    return (
        row["workflow"] == WORKFLOW
        and not row["gaps"]
        and row["conclusion"] == conclusion
        and len(row["jobs"]) == 1
        and row["jobs"][0]["name"] == RESULT
        and row["jobs"][0]["conclusion"] == conclusion
        and row["runner_seconds"] > 0
    )


def group(row, members, attempts, read):
    """Bind ordered admissions and linear G independently of later landing."""
    proposed = row["base"]
    numbers, edges, links = set(), [], set()
    require(
        isinstance(members, list)
        and members
        and all(isinstance(m["queue_entry"], str) and m["queue_entry"] for m in members)
        and len({m["queue_entry"] for m in members}) == len(members)
        and members[-1]["commit"] == row["head"]
        and row["branch"] == f"gh-readonly-queue/main/pr-{members[-1]['number']}-{row['base']}",
        "wrong native branch or group tip",
    )
    for member in members:
        number, head = member["number"], sha(member["head"])
        require(
            type(number) is int and number > 0 and number not in numbers,
            "missing or ambiguous membership",
        )
        numbers.add(number)
        proof = member["admission"]
        require(
            all(type(proof[k]) is int and proof[k] > 0 for k in ("run", "attempt", "job")),
            "invalid admission identity",
        )
        link = proof["run"], proof["attempt"]
        require(link in attempts and link not in links, "absent or reused admission")
        admission = attempts[link]
        require(
            admission["event"] == "pull_request"
            and admission["admission_number"] == number
            and matches_job(admission)
            and admission["head"] == head
            and admission["jobs"][0]["id"] == proof["job"]
            and datetime.fromisoformat(admission["jobs"][0]["completed_at"])
            <= datetime.fromisoformat(member["enqueued_at"])
            <= datetime.fromisoformat(row["created_at"]),
            "admission not bound to queued head",
        )
        links.add(link)
        g = sha(member["commit"])
        candidate = read(f"git/commits/{g}")
        require(
            candidate["sha"] == g and [p["sha"] for p in candidate["parents"]] == [proposed],
            "wrong group edge",
        )
        proposed = g
        edges.append((number, head, candidate))
    require(candidate["tree"]["sha"] == row["tree"], "wrong group tree")
    return numbers, edges, links


def landing(report, row, edges, read):
    """Require the same PR order, base and tree at every main edge."""
    landed = row["base"]
    commits = []
    merged_times = []
    needed_prefix = 0
    for number, head, candidate in edges:
        pull = read(f"pulls/{number}")
        merged = datetime.fromisoformat(pull["merged_at"])
        require(
            pull["number"] == number
            and pull["base"]["ref"] == "main"
            and pull["head"]["sha"] == head
            and pull["base"]["repo"]["id"] == report["repository_id"]
            and pull["merged"] is True
            and datetime.fromisoformat(row["created_at"])
            <= merged
            <= datetime.fromisoformat(report["as_of"]),
            "unverified merge on main",
        )
        # Optional cost identity must not decide whether the landing qualifies.
        source = pull["head"].get("repo")
        if (len(edges) == 1 and isinstance(source, dict)
                and type(source.get("id")) is int and source["id"] == report["repository_id"]
                and pull["base"].get("sha") == row["base"]):
            row["landed_branch"] = pull["head"].get("ref")
        g, m = candidate["sha"], sha(pull["merge_commit_sha"])
        main = candidate if m == g else read(f"git/commits/{m}")
        require(
            main["sha"] == m
            and [p["sha"] for p in main["parents"]] == [landed]
            and sha(candidate["tree"]["sha"]) == main["tree"]["sha"],
            "different squash chain",
        )
        landed = m
        commits.append(m)
        require(not merged_times or merged >= merged_times[-1], "inverted landing order")
        merged_times.append(merged)
        # A prefix can land while the larger group is still running. Its
        # own consistent completed qualification must then be in this sample.
        if merged < datetime.fromisoformat(row["jobs"][0]["completed_at"]):
            needed_prefix = len(commits)
    comparison = read(f"compare/{landed}...main?per_page=1")
    require(
        comparison["status"] in ("identical", "ahead")
        and comparison["merge_base_commit"]["sha"] == landed,
        "landed tip not on main",
    )
    return commits, merged_times, needed_prefix


def conflicting_landings(histories):
    """A queue may qualify [A], then [A, B] on the same base before either lands.

    A single ordered chain must explain every verified prefix. Neither a
    second verdict on the same tip nor a different landing for a shared
    admission is evidence for charging the same change twice.
    """
    owners = {}
    longest = {}
    seen_lengths = set()
    conflicts = set()
    for base, chain in histories.values():
        for member, _, main, _ in chain:
            for identity in (
                ("pr", member["number"]),
                ("entry", member["queue_entry"]),
                ("candidate", member["commit"]),
                ("main", main),
            ):
                earlier = owners.setdefault(identity, base)
                if earlier != base:
                    conflicts.update((earlier, base))
        previous = longest.get(base, [])
        n = min(len(chain), len(previous))
        if (base, len(chain)) in seen_lengths or previous[:n] != chain[:n]:
            conflicts.add(base)
        seen_lengths.add((base, len(chain)))
        if len(chain) > len(previous):
            longest[base] = chain
    return {key for key, (base, _) in histories.items() if base in conflicts}


def group_costs(report):
    """All observed work on one merge-group SHA, including companion jobs and failures."""
    groups = defaultdict(list)
    for row in report["attempts"]:
        if row["bucket"] == "merge_group":
            groups[row["head"]].append(row)
    for head, rows in sorted(groups.items()):
        observed = sum(r["observed_runner_seconds"] for r in rows)
        complete = report["sample_completeness"] == "complete"
        last = max(
            (datetime.fromisoformat(j["completed_at"]) for r in rows for j in r["jobs"] if j["runner_id"]),
            default=None,
        )
        elapsed, requested = None, None
        if complete and last:
            first = min(datetime.fromisoformat(r["created_at"]) for r in rows)
            elapsed = int((last - first).total_seconds())
            verified = [r["members"] for r in rows if r.get("qualification") == "verified_receipts"]
            if len(verified) == 1:
                queued = max(datetime.fromisoformat(m["enqueued_at"]) for m in verified[0])
                requested = int((last - queued).total_seconds())
        yield {
            "head": head,
            "attempts": [[r["run_id"], r["attempt"]] for r in rows],
            "observed_runner_seconds": observed,
            "runner_seconds": observed if complete else None,
            "dispatch_to_last_job_seconds": elapsed,
            "last_enqueue_to_last_job_seconds": requested,
            "occupied_within_20m": observed <= BUDGET if complete else None,
            "elapsed_within_20m": elapsed <= BUDGET if elapsed is not None else None,
        }


def prior_admission(row, current, read):
    """Charge only earlier attempts on the same PR branch and retained history."""
    if not (
        row["event"] == "pull_request" and row["branch"]
        and row["branch"] == current["branch"]
        and row["conclusion"] in {"success", "failure", "cancelled"}
        and matches_job(row, row["conclusion"])
        and row["created_at"] < current["created_at"]
    ):
        return False
    if row["head"] == current["head"]:
        return True
    old = row["head"]
    history = read(f"compare/{old}...{current['head']}?per_page=1")
    count = history["total_commits"]
    first, = history["commits"]
    # The endpoint is paginated at one commit. Only a one-step history
    # necessarily shows the accepted tip on the first page.
    return (
        history["status"] == "ahead" and history["merge_base_commit"]["sha"] == old
        and history["base_commit"]["sha"] == old and sha(first["sha"]) != old
        and type(count) is int and count > 0
        and type(history["ahead_by"]) is int and history["ahead_by"] == count
        and type(history["behind_by"]) is int and history["behind_by"] == 0
        and (first["sha"] == current["head"]) == (count == 1)
    )


def verify_rejection_steps(directory, plan):
    """Match perform()'s complete checkpoint, including work stopped by the failure."""
    digest = hashlib.sha256(canonical(plan)).hexdigest()
    require(plan["obligations"][:len(ADMISSION)] == ADMISSION, "wrong rejected admission")
    selected = plan["obligations"][len(ADMISSION):]
    passed = []
    stopped = False
    for phase, expected in (("admission", ADMISSION), ("qualification", selected)):
        data = receipt(directory, phase + ".json")
        steps = data["results"]
        require(
            data["phase"] == phase and data["plan_sha256"] == digest
            and isinstance(steps, list) and len(steps) == len(expected),
            "incomplete rejection phase",
        )
        for name, step in zip(expected, steps, strict=True):
            if stopped:
                require(step == {"id": name, "status": "unattempted"}, "work after rejection")
                continue
            seconds = step["seconds"]
            require(
                step["id"] == name and type(seconds) in (int, float) and 0 <= seconds < float("inf"),
                "wrong or untimed rejection step",
            )
            if step["status"] == "failed":
                require(
                    phase == "qualification" and set(step) == {"id", "status", "seconds"},
                    "invalid failed check",
                )
                stopped = True
            else:
                require(step["status"] == "passed", "unverified work before rejection")
                passed.append(step)
    require(stopped, "missing qualification failure")
    return passed


def verify_rejection_reports(directory, plan, passed):
    """Check only reports for work that completed before the refusal."""
    reports = {}
    with native_readers() as (queue, retained, verifier):
        from queue_product import SCHEMA

        for step in passed:
            retain_reports(directory, step, reports)
            verify_step(directory, plan, step, retained)
        if "product-plan.json" not in reports:
            return
        preview = reports["product-plan.json"]
        identity = {k: plan["subject"][k] for k in ("base", "head", "tree")}
        identity.update(run_id=plan["run_id"], run_attempt=plan["run_attempt"])
        selection = preview["plan"]
        selected = product_obligations(selection)
        runtime = selection["runtime_packages"]
        tested = {item["package"] for item in selected if item["kind"] == "test"}
        require(
            preview["schema"] == SCHEMA and preview["status"] == "planned"
            and preview["subject"] == identity and preview["results"] == []
            and all(type(preview[k]) is int and preview[k] == 0 for k in ("expected_cases", "passed_cases"))
            and names(runtime) and tested.issubset(runtime) and bool(runtime) == bool(tested),
            "wrong rejected product preview",
        )
        if not selected:
            require_empty_runtime_allowed(plan["paths"])
        if "merge-suites.json" in reports:
            source = Path(__file__).with_name(verifier.SCRIPT.name).read_bytes()
            verify_surface_command(reports["merge-surface.json"], identity["head"], source)
            verifier.validate(source.decode(), reports["merge-suites.json"])
        if "product-run.json" in reports:
            queue.validate_product(plan, preview, reports["product-run.json"])


def rejected_singleton(report, row, landing, rows, earlier, read, evidence):
    """Bind a paid refusal to a subsequent singleton. No passing receipt exists."""
    head = row["head"]
    directory = evidence / f"native-{row['run_id']}-1-{head}"
    subject = receipt(directory, "subject.json")
    plan = receipt(directory, "plan.json")
    require(isinstance(subject["members"], list), "invalid failed member")
    member, = subject["members"]
    current, = landing["members"]
    require(
        not (directory / "result.json").exists()
        and canonical(subject) == canonical(plan["subject"]) == canonical(receipt(directory, "current.json"))
        and subject["phase"] == "qualification" and subject["queue_eligible"] is True
        and subject["base"] == landing["base"] and subject["head"] == head != landing["head"]
        and member["number"] == current["number"] and member["draft"] is False
        and member["queue_entry"] != current["queue_entry"] and digest256(member["title_body_sha256"])
        and member["title_kind"] in {"issue", "exempt"}
        and plan["obligations"] == landing["selected_and_executed"]
        and plan["repo"].lower() == report["repository"].lower()
        and plan["schema"] == "native-queue.v1" and plan["workflow"] == WORKFLOW
        and plan["run_id"] == str(row["run_id"]) and plan["run_attempt"] == "1"
        and plan["policy"] == landing["policy"] == read(f"contents/{WORKFLOW}?ref={head}")["sha"],
        "different failed attempt",
    )
    verify_rejection_reports(directory, plan, verify_rejection_steps(directory, plan))
    attempt = dict(row, base=subject["base"], tree=sha(subject["tree"]))
    _, _, links = group(attempt, [member], rows, read)
    link, = links
    require(earlier.get(link) == member["number"], "missing predecessor admission")
    verify_paths(subject, plan["paths"], read)
    return member


def prior_costs(report, rows, linked, read, evidence):
    """Only a fully reconciled singleton can own earlier work. Never add a landing."""
    if report["sample_completeness"] != "complete" or not evidence:
        return {}
    owners = defaultdict(list)
    for key in linked:
        for member in rows[key].get("members", ()):
            owners[member["number"]].append(rows[key])
    anchors = {}
    for number, groups in owners.items():
        if len(groups) != 1 or len(groups[0]["members"]) != 1:
            continue
        landed = groups[0]
        member, = landed["members"]
        current = rows[member["admission"]["run"], member["admission"]["attempt"]]
        registration = landed["native_registration"]
        if (registration and registration == current["native_registration"]
                and current["branch"] and landed.get("landed_branch") == current["branch"]
                and type(member.get("head_repository_id")) is int
                and member["head_repository_id"] == report["repository_id"]):
            anchors[number] = (current, landed, member["enqueued_at"])
    earlier = {}
    for key, row in rows.items():
        number = row["admission_number"]
        if key in linked or number not in anchors:
            continue
        current, landed, queued = anchors[number]
        try:
            if (row["native_registration"] == current["native_registration"]
                    and datetime.fromisoformat(row["updated_at"]) <= datetime.fromisoformat(queued)
                    and prior_admission(row, current, read)):
                earlier[key] = number
        except (KeyError, TypeError, ValueError, OverflowError, IndexError):
            continue  # Preserve the original unmatched row.

    branches = {landed["branch"]: n for n, (_, landed, _) in anchors.items()}
    rejected = defaultdict(list)
    for key, row in rows.items():
        if row["event"] != "merge_group" or row["branch"] not in branches:
            continue
        number = branches[row["branch"]]
        _, landed, queued = anchors[number]
        if (row["native_registration"] != landed["native_registration"]
                or not matches_job(row, "failure")):
            continue
        try:
            if datetime.fromisoformat(row["updated_at"]) > datetime.fromisoformat(queued):
                continue
            member = rejected_singleton(report, row, landed, rows, earlier, read, evidence)
            require(type(member["head_repository_id"]) is int
                    and member["head_repository_id"] == report["repository_id"], "foreign head")
            rejected[number].append(key)
        except (KeyError, IndexError, ValueError, OSError, TypeError, AttributeError, OverflowError,
                RecursionError, ImportError):
            continue
    for number, keys in rejected.items():
        if len(keys) == 1:
            earlier[keys[0]] = number
    return earlier


def attribute(report, read, evidence):
    rows = {(r["run_id"], r["attempt"]): r for r in report["attempts"]}
    unmatched, candidates, histories = {}, [], {}
    qualified = []
    for key, row in rows.items():
        if row["bucket"] != "merge_group" or row["workflow"] != WORKFLOW:
            continue
        row["qualification"] = "NOT_PROVEN"
        seconds = row["runner_seconds"]
        if seconds is not None:
            row["occupied_under_20m"] = seconds < BUDGET
            row["occupied_within_20m"] = seconds <= BUDGET
            row["elapsed_within_20m"] = row["elapsed_seconds"] <= BUDGET
        if row["attempt"] != 1 or row["conclusion"] != "success":
            row["qualification"] = "REJECTED" if row["conclusion"] else "NOT_PROVEN"
            unmatched[key] = "repeated or unsuccessful group"
            continue
        try:
            require(matches_job(row), "wrong required job")
            members = native(report, row, evidence, read)
            numbers, edges, links = group(row, members, rows, read)
            row["members"] = members
            qualified.append(key)
            row["qualification"] = "verified_receipts"
            commits, merged_times, needed_prefix = landing(report, row, edges, read)
            candidates.append((key, numbers, commits, links, needed_prefix))
            chain = [
                (member, candidate["tree"]["sha"], main_sha, merged)
                for member, (_, _, candidate), main_sha, merged in zip(
                    members, edges, commits, merged_times, strict=True
                )
            ]
            histories[key] = row["base"], chain
        except Mismatch as error:
            unmatched[key] = str(error)
        except (
            KeyError,
            IndexError,
            ValueError,
            OSError,
            AttributeError,
            ImportError,
            RecursionError,
            TypeError,
            OverflowError,
        ) as error:
            # No untrusted API text or receipt payload in diagnostics.
            unmatched[key] = f"incomplete attempt or landing evidence ({type(error).__name__})"

    ambiguous = conflicting_landings(histories)
    accepted, linked, main = set(), set(), set()
    verified_prefix = defaultdict(int)
    for key, numbers, commits, links, needed in sorted(candidates, key=lambda entry: len(entry[2])):
        if key in ambiguous:
            unmatched[key] = "ambiguous landing"
            continue
        base = rows[key]["base"]
        if needed > verified_prefix[base]:
            unmatched[key] = "landing preceded verified qualification"
            continue
        verified_prefix[base] = len(commits)
        rows[key]["main_commits"] = commits
        linked.update(links | {key})
        accepted.update(numbers)
        main.update(commits)
    for key, number in prior_costs(report, rows, linked, read, evidence).items():
        row = rows[key]
        row["charged_to_pr"] = number
        row["attribution"] = (
            "rejected_singleton" if row["event"] == "merge_group" else "superseded_admission"
        )
        unmatched.pop(key, None)
        linked.add(key)
    for key, row in rows.items():
        if key in linked or (row["bucket"] == "main" and row["head"] in main):
            continue
        if (
            row["bucket"] == "indirect"
            and row["conclusion"] == "skipped"
            and row["runner_seconds"] == 0
            and row["jobs"]
            and not row["gaps"]
            and all(job["skipped_before_assignment"] for job in row["jobs"])
        ):
            row["attribution"] = "unassigned_skips"
            continue
        unmatched.setdefault(
            key,
            (
                "unallocated campaign or callback"
                if row["bucket"] == "indirect"
                else "no unique admission, group or landing link"
            ),
        )
    # Do not backfill a denominator from successful workflow conclusions.
    comparable = report["sample_completeness"] == "complete" and not unmatched and accepted
    occupied_misses = [
        {"run_id": rid, "attempt": attempt, "runner_seconds": rows[rid, attempt]["runner_seconds"]}
        for rid, attempt in qualified
        if not rows[rid, attempt]["occupied_under_20m"]
    ]
    elapsed_misses = [
        {"run_id": rid, "attempt": attempt, "elapsed_seconds": rows[rid, attempt]["elapsed_seconds"]}
        for rid, attempt in qualified
        if not rows[rid, attempt]["elapsed_within_20m"]
    ]
    strata = defaultdict(list)
    for key in qualified:
        item = rows[key]
        labels = item["jobs"][0]["labels"]
        runner = (
            tuple(sorted(labels))
            if isinstance(labels, list) and all(isinstance(s, str) for s in labels)
            else ()
        )
        workload = tuple(r["id"] for r in item["product"])
        strata[item["policy"], runner, workload].append(item)
    return {
        "verified_change_numbers": sorted(accepted),
        "merge_group_costs": list(group_costs(report)),
        "unmatched": [
            dict(run_id=rid, attempt=attempt, reason=reason)
            for (rid, attempt), reason in sorted(unmatched.items())
        ],
        "qualification_attempts_with_receipts": len(qualified),
        "qualification_distributions": [
            {
                "policy": policy,
                "runner_labels": runner,
                "product_obligations": workload,
                "cache_state": None,
                "count": len(items),
                **{
                    metric: {f"p{p}": percentile([r[metric] for r in items], p) for p in (50, 90, 95)}
                    for metric in ("runner_seconds", "elapsed_seconds")
                },
            }
            for (policy, runner, workload), items in sorted(strata.items())
        ],
        "qualification_budget_misses": occupied_misses,
        "qualification_elapsed_budget_misses": elapsed_misses,
        "window_runner_seconds_per_verified_change": (
            report["runner_seconds"] / len(accepted) if comparable else None
        ),
        "all_in_cost_per_landing": None,
        "decision": "REPAIR_REQUIRED" if occupied_misses or elapsed_misses else "NOT_PROVEN",
    }
