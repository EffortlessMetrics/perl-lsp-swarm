"""Join one queue-actuals sample to the native attempt receipts and landed squash chain."""

from __future__ import annotations

from collections import defaultdict
from datetime import datetime
import hashlib
import json
import re

if __package__:
    from .aggregate_lane_history import percentile
else:
    from aggregate_lane_history import percentile


WORKFLOW = ".github/workflows/native-queue.yml"
RESULT = "Perl LSP CI Result"
BUDGET = 20 * 60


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


def receipt(directory, name):
    path = directory / f"{name}.json"
    require(
        not directory.is_symlink() and not path.is_symlink() and path.stat().st_size <= 16 << 20,
        "invalid receipt path",
    )
    return json.loads(path.read_bytes(), object_pairs_hook=unique)


def names(values):
    return (
        isinstance(values, list)
        and all(isinstance(v, str) and v for v in values)
        and len(set(values)) == len(values)
    )


def digest256(value):
    return isinstance(value, str) and re.fullmatch("[a-f0-9]{64}", value) and value != "0" * 64


def extension(directory, identity, results):
    """The extension runs its real tests on the selected server without a Cargo test suite."""
    (server,) = [r for r in results if r["id"] == "build:perllsp"]
    record = receipt(directory, "extension-tests")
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


def product(directory, plan, row):
    """Validate the observed v1 proof independently of the installed checkout."""
    subject = plan["subject"]
    record = receipt(directory, "product-run")
    expected = receipt(directory, "product-plan")
    identity = {key: subject[key] for key in ("base", "head", "tree")}
    identity.update(run_id=str(row["run_id"]), run_attempt=str(row["attempt"]))
    require(
        expected["schema"] == record["schema"] == "queue-product.v1"
        and expected["subject"] == record["subject"] == identity
        and expected["status"] == "planned"
        and expected["plan"] == record["plan"]
        and plan["paths"]
        and names(plan["paths"])
        and record["plan"]["changed_paths"] == sorted(plan["paths"]),
        "stale product plan",
    )
    selected = record["plan"]["obligations"]
    require(record["status"] == ("passed" if selected else "not_applicable"), "wrong product status")
    require(
        isinstance(selected, list)
        and all(isinstance(t["id"], str) and t["id"] for t in selected)
        and len({t["id"] for t in selected}) == len(selected),
        "invalid or duplicate product obligation",
    )
    results = []
    total = 0
    for target, actual in zip(selected, record["results"], strict=True):
        require(target["id"] == actual["id"] and actual["status"] == "passed", "unexecuted product")
        result = {"id": target["id"], "rebuilt": actual.get("rebuilt"), "fresh": actual.get("fresh")}
        kind = target["kind"]
        require(kind in ("product", "test", "doc", "check", "lint", "examples"), "unknown product type")
        require((kind == "product") == target["id"].startswith("build:"), "wrong build obligation")
        if kind != "doc":
            require(
                all(type(actual[k]) is int and actual[k] >= 0 for k in ("fresh", "rebuilt"))
                and actual["fresh"] + actual["rebuilt"] > 0,
                "invalid Cargo unit counts",
            )
        if kind == "product":
            require(
                target["package"]
                and target["id"] == "build:" + target["package"]
                and digest256(actual["sha256"])
                and actual["profile"] == target["profile"] == "dev"
                and names(actual["features"])
                and actual["features"] == target["features"],
                "unverified product identity",
            )
            result.update({k: actual[k] for k in ("sha256", "profile", "features")})
        if kind in ("test", "doc"):
            count = actual["expected_cases"]
            require(
                type(count) is int
                and type(actual["passed_cases"]) is int
                and count > 0
                and count == actual["passed_cases"]
                and digest256(actual["case_sha256"]),
                "empty product runtime",
            )
            total += count
            result.update(cases=count, case_sha256=actual["case_sha256"])
            if kind == "test":
                require(
                    target["profile"] == "test" and names(target["features"]), "invalid test profile"
                )
                suites = []
                for suite, proof in zip(target["suites"], actual["suites"], strict=True):
                    require(
                        all(proof[k] == v for k, v in suite.items())
                        and type(proof["passed_cases"]) is int
                        and type(proof["expected_cases"]) is int
                        and 0 < proof["passed_cases"] == proof["expected_cases"]
                        and proof["passed_cases"] >= len(suite.get("required_cases", ()))
                        and (not suite.get("include_ignored") or proof["ignored_cases"] == 0)
                        and names(proof["features"])
                        and set(target["features"]) <= set(proof["features"])
                        and digest256(proof["sha256"])
                        and digest256(proof["case_sha256"]),
                        "missing test suite",
                    )
                    suites.append(
                        dict(
                            suite,
                            cases=proof["passed_cases"],
                            case_sha256=proof["case_sha256"],
                            sha256=proof["sha256"],
                            features=proof["features"],
                        )
                    )
                require(sum(s["cases"] for s in suites) == count, "wrong suite total")
                case_ids = sorted(s["case_sha256"] for s in suites)
                require(
                    hashlib.sha256(json.dumps(case_ids).encode()).hexdigest() == actual["case_sha256"],
                    "wrong case digest",
                )
                result["suites"] = suites
        results.append(result)
    obligations = plan["obligations"]
    if "extension-tests" in obligations:
        require(
            obligations.index("product") < obligations.index("extension-tests"), "premature extension"
        )
        extension(directory, identity, results)
    require(
        all(type(record[k]) is int and record[k] == total for k in ("expected_cases", "passed_cases")),
        "wrong product case count",
    )
    if not total:
        require(record["plan"]["runtime_packages"] == [], "missing selected runtime")
        require(
            not selected or (len(results) == 1 and "extension" in results[0]),
            "zero-case or compile-only result",
        )
    return results


def native(report, row, evidence, read):
    require(evidence is not None, "missing native evidence")
    rid, index, head = row["run_id"], row["attempt"], row["head"]
    directory = evidence / f"native-{rid}-{index}-{head}"
    plan = receipt(directory, "plan")
    subject = receipt(directory, "subject")
    result = receipt(directory, "result")
    digest = hashlib.sha256(json.dumps(plan, sort_keys=True, allow_nan=False).encode()).hexdigest()
    require(
        plan["schema"] == "native-queue.v1"
        and plan["run_id"] == str(rid)
        and plan["run_attempt"] == str(index)
        and plan["repo"].lower() == report["repository"].lower()
        and plan["workflow"] == WORKFLOW
        and subject["phase"] == "qualification"
        and subject["queue_eligible"] is True
        and subject["head"] == head
        and plan["subject"] == subject == result["subject"] == receipt(directory, "current")
        and result["plan_sha256"] == digest
        and result["status"] == "passed"
        and result["phase"] == "qualification",
        "missing or stale attempt proof",
    )
    policy = sha(plan["policy"])
    require(read(f"contents/{WORKFLOW}?ref={head}")["sha"] == policy, "wrong policy generation")
    executed = []
    for phase in ("admission", "qualification"):
        items = receipt(directory, phase)
        require(
            items["phase"] == phase and items["plan_sha256"] == digest and items["results"],
            "missing phase",
        )
        if phase == "admission":
            require(
                [s["id"] for s in items["results"]] == ["configuration", "conflicts", "formatting"],
                "wrong admission sequence",
            )
        for step in items["results"]:
            require(
                isinstance(step["id"], str) and step["id"] and step["status"] == "passed",
                "unexecuted obligation",
            )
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
    row.update(
        base=sha(subject["base"]),
        tree=sha(subject["tree"]),
        policy=policy,
        paths=plan["paths"],
        selected_and_executed=executed,
        product=product(directory, plan, row),
    )
    return subject["members"]


def matches_job(row):
    return (
        row["workflow"] == WORKFLOW
        and not row["gaps"]
        and row["conclusion"] == "success"
        and len(row["jobs"]) == 1
        and row["jobs"][0]["name"] == RESULT
        and row["jobs"][0]["conclusion"] == "success"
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
    for key, row in rows.items():
        if key in linked or (row["bucket"] == "main" and row["head"] in main):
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
