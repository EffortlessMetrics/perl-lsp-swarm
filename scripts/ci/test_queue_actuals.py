"""Offline production-path falsifiers for the bounded job occupancy reader."""

from __future__ import annotations

import copy
import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

if __package__:
    from . import queue_actuals as actuals, queue_actuals_attribution as attribution
else:
    import queue_actuals as actuals
    import queue_actuals_attribution as attribution


REPO = "sample/project"
B, G, H, M, TREE, POLICY = (char * 40 for char in "abcdef")
EPOCH = actuals.timestamp("2026-12-01T00:00:00Z")


def at(second):
    return actuals.utc(EPOCH + second)


def run(rid, start=0, end=60, head=H, event="pull_request", attempt=1, outcome="success"):
    return dict(
        id=rid,
        run_attempt=attempt,
        head_sha=head,
        created_at=at(start),
        updated_at=at(end),
        run_started_at=at(start),
        head_branch="main",
        path=attribution.WORKFLOW,
        event=event,
        repository={"id": 7, "full_name": REPO},
        status="completed",
        conclusion=outcome,
    )


def job(workflow, jid):
    return dict(
        id=jid,
        name=attribution.RESULT,
        runner_id=41,
        labels=["ubuntu-24.04"],
        run_id=workflow["id"],
        run_attempt=workflow["run_attempt"],
        head_sha=workflow["head_sha"],
        status="completed",
        conclusion=workflow["conclusion"],
        started_at=workflow["run_started_at"],
        completed_at=workflow["updated_at"],
    )


class Api:
    def __init__(self, *runs):
        self.runs = list(runs)
        self.data = {}
        self.calls = []
        for item in runs:
            self.add(item)

    def add(self, item):
        path = f"actions/runs/{item['id']}/attempts/{item['run_attempt']}"
        self.data[path] = item
        self.data[path + "/jobs"] = [job(item, item["id"] * 10000 + item["run_attempt"])]

    def __call__(self, path):
        assert path.startswith(f"repos/{REPO}/")
        path = path.removeprefix(f"repos/{REPO}/")
        self.calls.append(path)
        url = urlsplit(path)
        args = parse_qs(url.query)
        if url.path == "actions/runs":
            # A conclusion, branch, head or event filter would hide cost.
            assert set(args) == {"created", "per_page", "page"}
            lo, hi = args["created"][0].split("..")
            rows = [r for r in self.runs if lo <= r["created_at"] <= hi]
            key = "workflow_runs"
        elif url.path.endswith("/jobs"):
            rows, key = self.data[url.path], "jobs"
        else:
            return self.data[path]
        assert args["per_page"] == ["100"]
        page = int(args["page"][0])
        return {"total_count": len(rows), key: rows[(page - 1) * 100 : page * 100]}

    def report(self, *, seconds=100, as_of=5000, limit=3000, evidence=None):
        return actuals.Collection(REPO, at(0), at(seconds), at(as_of), self, limit).report(evidence)


class Acquisition(unittest.TestCase):
    def test_splits_saturated_parent_without_double_charging_shared_second(self):
        api = Api(*(run(i + 1, i % 5, i % 5 + 1) for i in range(1301)))
        result = api.report(seconds=4)
        self.assertEqual(result["sample_completeness"], "complete")
        self.assertEqual(result["runner_seconds"], 1301)
        self.assertEqual([p["pages"] for p in result["partitions"]], [1, 8, 8])
        self.assertEqual(len(result["attempts"]), 1301)
        self.assertGreater(result["overlap_observations"], 250)
        self.assertEqual(result["status"], "PARTIAL")  # Admission list alone is no landing.

    def test_unresolved_second_cannot_establish_a_complete_period(self):
        for count in (1000, 1001):
            result = Api(*(run(i + 1) for i in range(count))).report(seconds=0)
            self.assertEqual(result["sample_completeness"], "partial_sample")
            self.assertIsNone(result["runner_seconds"])
            self.assertIn("saturated second", result["sample_gaps"][0])
            self.assertEqual(result["runs"], 1000)

    def test_each_attempt_and_every_job_page_including_failed_first_run(self):
        latest = run(12, event="merge_group", attempt=2, end=1500)
        latest["run_started_at"] = at(900)
        first = run(12, event="merge_group", outcome="failure", end=600)
        api = Api(latest)
        api.add(first)
        api.data["actions/runs/12/attempts/1/jobs"] = [job(first, i + 1) for i in range(101)]
        result = api.report()
        self.assertEqual(result["runner_seconds"], 102 * 600)
        self.assertEqual(result["observed_retry_runner_seconds"], 600)
        self.assertEqual(result["observed_failed_runner_seconds"], 101 * 600)
        self.assertEqual(result["sample_completeness"], "complete")
        self.assertEqual([r["conclusion"] for r in result["attempts"]], ["failure", "success"])
        self.assertEqual([r["qualification"] for r in result["attempts"]], ["REJECTED"] * 2)
        self.assertEqual(result["qualification_attempts_with_receipts"], 0)
        self.assertIn("actions/runs/12/attempts/1/jobs?per_page=100&page=2", api.calls)

    def test_parallel_jobs_charge_actual_seconds_once_skipped_jobs_do_not(self):
        item = run(2, end=600)
        api = Api(item)
        jobs = [job(item, i + 1) for i in range(10)]
        jobs.append(dict(job(item, 11), conclusion="skipped", runner_id=None))
        api.data["actions/runs/2/attempts/1/jobs"] = jobs
        result = api.report()
        self.assertEqual(result["runner_seconds"], 6000)
        (row,) = result["attempts"]
        self.assertEqual(row["elapsed_seconds"], 600)
        self.assertEqual(row["active_span_seconds"], 600)
        self.assertIsNone(result["currency_cost"])
        self.assertIsNone(result["billed_minutes"])

    def test_keeps_dispatch_schedule_main_pr_and_group_distinct_even_on_one_sha(self):
        events = [
            "push",
            "pull_request_target",
            "merge_group",
            "workflow_run",
            "schedule",
            "workflow_dispatch",
        ]
        api = Api(*(run(i + 1, end=10, event=e) for i, e in enumerate(events)))
        report = api.report()
        self.assertEqual(
            report["observed_runner_seconds_by_bucket"],
            {"main": 10, "pr": 10, "merge_group": 10, "indirect": 30},
        )
        self.assertIsNone(report["window_runner_seconds_per_verified_change"])
        self.assertEqual(len(report["unmatched"]), 6)

    def test_truncated_or_drifting_second_page_never_forms_a_complete_sample(self):
        item = run(1)
        api = Api(item)
        api.data["actions/runs/1/attempts/1/jobs"] = [job(item, i + 1) for i in range(102)]
        for change in ("truncate", "fail", "drift", "duplicate"):

            def corrupt(path):
                payload = api(path)
                if path.endswith("&page=2"):
                    if change == "truncate":
                        payload["jobs"].pop()
                    elif change == "fail":
                        raise OSError(404, "deleted")
                    elif change == "duplicate":
                        payload["jobs"][1] = job(item, 1)
                    else:
                        payload["total_count"] = 103
                return payload

            with self.subTest(change=change):
                result = actuals.Collection(REPO, at(0), at(1), at(100), corrupt, 5).report()
                self.assertEqual(result["status"], "PARTIAL")
                self.assertIsNone(result["runner_seconds"])
                self.assertLessEqual(result["observed_runner_seconds"], 102 * 60)

    def test_conflicting_run_in_saturated_overlapping_window_does_not_get_double_charged(self):
        api = Api(*(run(i + 1, i % 3, i % 3 + 1) for i in range(1200)))

        def corrupt(path):
            payload = api(path)
            if "/runs?" in path:
                query = parse_qs(urlsplit(path).query)
                if query["created"] == [at(1) + ".." + at(2)]:
                    payload["workflow_runs"] = [
                        dict(r, head_sha=M) if r["id"] == 2 else r for r in payload["workflow_runs"]
                    ]
            return payload

        report = actuals.Collection(REPO, at(0), at(2), at(100), corrupt, 2000).report()
        self.assertEqual(report["sample_completeness"], "partial_sample")
        self.assertLessEqual(report["observed_runner_seconds"], 1200)

    def test_partial_cli_output_is_written_and_not_a_success_exit(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(actuals, "github", Api(run(1), run(2))):
            output = Path(tmp) / "actuals.json"
            args = [
                "--repo",
                REPO,
                "--from",
                at(0),
                "--through",
                at(100),
                "--as-of",
                at(200),
                "--json-out",
                str(output),
                "--max-requests",
                "1",
            ]
            with patch.object(actuals.time, "time", return_value=EPOCH + 500), patch(
                "builtins.print"
            ) as output_summary:
                self.assertEqual(actuals.main(args), 2)
                output_summary.assert_called_once()
            report = json.loads(output.read_text())
            self.assertEqual(report["requests"], 1)
            self.assertEqual(report["unread_attempts"][0]["run_id"], 2)
            self.assertIsNone(report["runner_seconds"])

    def test_missing_or_wrong_attempt_jobs_and_unavailable_interval_are_not_zero_cost(self):
        item = run(7, attempt=2)
        for change in (
            "missing",
            "wrong",
            "duplicate",
            "conflicting-interval",
            "conflicting-owner",
            "no-jobs",
            "bad-time",
            "wrong-job",
            "wrong-sha",
            "no-runner",
            "unfinished",
            "late",
            "wrong-repo",
        ):
            api = Api(copy.deepcopy(item))
            first = run(7, end=30)
            api.add(first)
            prior = "actions/runs/7/attempts/1"
            jobs = api.data[prior + "/jobs"]
            if change == "missing":
                del api.data[prior]
            if change == "wrong":
                first["run_attempt"] = 2
            if change == "duplicate":
                jobs.append(copy.deepcopy(jobs[0]))
            if change == "conflicting-interval":
                jobs.append(dict(jobs[0], completed_at=at(11)))
            if change == "conflicting-owner":
                api.data["actions/runs/7/attempts/2/jobs"][0]["id"] = jobs[0]["id"]
            if change == "no-jobs":
                jobs.clear()
            if change == "bad-time":
                jobs[0]["completed_at"] = None
            if change == "wrong-job":
                jobs[0]["run_attempt"] = 2
            if change == "wrong-sha":
                jobs[0]["head_sha"] = G
            if change == "no-runner":
                jobs[0]["runner_id"] = None
            if change == "unfinished":
                first["status"] = "pending"
            if change == "late":
                first["updated_at"] = at(5001)
            if change == "wrong-repo":
                first["repository"]["id"] = 8
            with self.subTest(change=change):
                result = api.report()
                self.assertEqual(result["sample_completeness"], "partial_sample")
                self.assertIsNone(result["runner_seconds"])
                self.assertLessEqual(result["observed_runner_seconds"], 90)
                if change == "duplicate":
                    self.assertEqual(result["observed_runner_seconds"], 90)
                if change == "conflicting-interval":
                    self.assertEqual(result["observed_runner_seconds"], 60)
                if change == "conflicting-owner":
                    self.assertEqual(result["observed_runner_seconds"], 0)

    def test_empty_is_distinct_from_failed_request_or_broken_pagination(self):
        self.assertEqual(Api().report()["sample_completeness"], "complete")
        for payload in (
            None,
            {},
            {"total_count": 1, "workflow_runs": []},
            {"total_count": True, "workflow_runs": [run(1)]},
            {"total_count": 2, "workflow_runs": [run(1), run(1)]},
            {"total_count": 1, "workflow_runs": [run(1, 101, 120)]},
        ):
            got = actuals.Collection(REPO, at(0), at(100), at(200), lambda path: payload, 3).report()
            self.assertEqual(got["sample_completeness"], "partial_sample")
        for code in (403, 429, 404, 503):

            def failed(path):
                raise OSError(code, "no access")

            with patch.object(actuals.time, "sleep"):
                result = actuals.Collection(REPO, at(0), at(100), at(200), failed, 3).report()
            self.assertEqual(result["status"], "PARTIAL")
            self.assertEqual(result["requests"], 2 if code == 503 else 1)
        result = Api(run(1), run(2)).report(limit=2)
        self.assertEqual(result["requests"], 2)
        self.assertEqual(result["sample_completeness"], "partial_sample")

    def test_unusable_boundaries_and_repository_are_rejected_before_io(self):
        for start, end, asof in [
            (at(2), at(1), at(3)),
            (at(1), at(2), at(1)),
            ("2026-12-01", at(2), at(3)),
        ]:
            with self.assertRaises(ValueError):
                actuals.Collection(REPO, start, end, asof, None, 5)
        with self.assertRaises(ValueError):
            actuals.Collection("owner/../other", at(0), at(10), at(60), None, 5)


class Attribution(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.pr = dict(run(1, end=25), display_title=f"Admission PR 9 @ {H}")
        self.group = run(2, start=60, end=1260, head=G, event="merge_group")
        self.group["head_branch"] = "gh-readonly-queue/main/pr-9-" + B
        self.api = Api(self.pr, self.group)
        self.api.data.update(
            {
                f"contents/{attribution.WORKFLOW}?ref={G}": {"sha": POLICY},
                "pulls/9": {
                    "number": 9,
                    "head": {"sha": H},
                    "base": {"ref": "main", "repo": {"id": 7}},
                    "merged": True,
                    "merged_at": at(1300),
                    "merge_commit_sha": M,
                },
                f"compare/{M}...main?per_page=1": {"status": "ahead", "merge_base_commit": {"sha": M}},
            }
        )
        for sha in (G, M):
            self.api.data[f"git/commits/{sha}"] = {
                "sha": sha,
                "parents": [{"sha": B}],
                "tree": {"sha": TREE},
            }
        subject = dict(
            base=B,
            head=G,
            tree=TREE,
            phase="qualification",
            queue_eligible=True,
            members=[
                dict(
                    number=9,
                    head=H,
                    commit=G,
                    queue_entry="entry",
                    enqueued_at=at(30),
                    admission={"run": 1, "attempt": 1, "job": 10001},
                )
            ],
        )
        plan = dict(
            schema="native-queue.v1",
            run_id="2",
            run_attempt="1",
            repo=REPO,
            workflow=attribution.WORKFLOW,
            obligations=[
                "configuration",
                "conflicts",
                "formatting",
                "product-plan",
                "trusted-policy",
                "product",
            ],
            subject=subject,
            paths=["crates/foo/src/lib.rs"],
            policy=POLICY,
        )
        digest = hashlib.sha256(json.dumps(plan, sort_keys=True).encode()).hexdigest()
        result = dict(phase="qualification", subject=subject, status="passed", plan_sha256=digest)
        self.docs = {"subject": subject, "current": subject, "plan": plan, "result": result}
        for phase, checks in (
            ("admission", plan["obligations"][:3]),
            ("qualification", plan["obligations"][3:]),
        ):
            self.docs[phase] = dict(
                phase=phase,
                plan_sha256=digest,
                results=[dict(id=check, status="passed") for check in checks],
            )
        suite = {"kind": "lib", "name": "foo"}
        proof = dict(
            suite,
            expected_cases=3,
            passed_cases=3,
            case_sha256="a" * 64,
            sha256="b" * 64,
            features=["default", "workspace"],
            ignored_cases=0,
        )
        product_plan = dict(
            schema="queue-product.v1",
            status="planned",
            subject=dict(base=B, head=G, tree=TREE, run_id="2", run_attempt="1"),
            plan={
                "changed_paths": list(plan["paths"]),
                "runtime_packages": ["foo"],
                "obligations": [
                    dict(
                        id="test:foo:workspace",
                        kind="test",
                        package="foo",
                        profile="test",
                        features=["workspace"],
                        suites=[suite],
                    )
                ],
            },
        )
        self.docs["product-plan"] = product_plan
        self.docs["product-run"] = dict(
            product_plan,
            status="passed",
            expected_cases=3,
            passed_cases=3,
            results=[
                dict(
                    id="test:foo:workspace",
                    status="passed",
                    expected_cases=3,
                    passed_cases=3,
                    case_sha256=hashlib.sha256(json.dumps([proof["case_sha256"]]).encode()).hexdigest(),
                    rebuilt=125,
                    fresh=140,
                    suites=[proof],
                )
            ],
        )

    def write(self, docs):
        plan = docs["plan"]
        directory = self.root / f"native-{plan['run_id']}-1-{docs['subject']['head']}"
        directory.mkdir(exist_ok=True)
        for name, payload in docs.items():
            (directory / (name + ".json")).write_text(json.dumps(payload))

    @staticmethod
    def bind(docs):
        digest = hashlib.sha256(json.dumps(docs["plan"], sort_keys=True).encode()).hexdigest()
        for key in ("admission", "qualification", "result"):
            docs[key]["plan_sha256"] = digest

    def measure(self):
        self.write(self.docs)
        return self.api.report(evidence=self.root)

    def test_verified_admission_and_squash_tree_include_cost_on_both_sides(self):
        report = self.measure()
        self.assertEqual(report["status"], "COMPLETE")
        self.assertEqual(report["verified_change_numbers"], [9])
        self.assertEqual(report["window_runner_seconds_per_verified_change"], 1225)
        self.assertEqual(report["qualification_distributions"][0]["runner_seconds"]["p50"], 1200)
        self.assertEqual(report["decision"], "REPAIR_REQUIRED")
        self.assertEqual(
            report["qualification_budget_misses"], [dict(run_id=2, attempt=1, runner_seconds=1200)]
        )
        self.assertIsNone(report["all_in_cost_per_landing"])

    def test_partial_jobs_or_unallocated_fanout_never_support_per_change_claims(self):
        for workflow in (
            run(3, event="workflow_dispatch"),
            run(4, event="schedule"),
            run(5, event="workflow_run"),
        ):
            self.api.add(workflow)
            self.api.runs.append(workflow)
        report = self.measure()
        self.assertEqual(report["runner_seconds"], 1405)
        self.assertEqual(report["status"], "PARTIAL")
        self.assertEqual(len(report["unmatched"]), 3)
        self.assertIsNone(report["window_runner_seconds_per_verified_change"])
        del self.api.data["actions/runs/3/attempts/1/jobs"]
        report = self.measure()
        self.assertIsNone(report["runner_seconds"])
        self.assertEqual(report["observed_runner_seconds"], 1345)
        self.assertIsNone(report["window_runner_seconds_per_verified_change"])

    def two_pr_group(self):
        second_head, first_g, first_m = ("1" * 40, "2" * 40, "3" * 40)
        pr = dict(run(3, end=25, head=second_head), display_title=f"Admission PR 8 @ {second_head}")
        self.api.add(pr)
        self.api.runs.append(pr)
        subject = self.docs["subject"]
        subject["members"].insert(
            0,
            dict(
                number=8,
                head=second_head,
                commit=first_g,
                queue_entry="earlier",
                enqueued_at=at(27),
                admission={"run": 3, "attempt": 1, "job": 30001},
            ),
        )
        self.bind(self.docs)
        self.api.data["pulls/8"] = dict(
            self.api.data["pulls/9"], number=8, head={"sha": second_head}, merge_commit_sha=first_m
        )
        for old, new in ((first_m, M), (first_g, G)):
            self.api.data[f"git/commits/{old}"] = dict(
                sha=old, parents=[{"sha": B}], tree={"sha": first_g}
            )
            self.api.data[f"git/commits/{new}"]["parents"] = [{"sha": old}]
        return first_g, first_m

    def test_two_pr_group_counts_once_and_every_landed_edge_must_match(self):
        first_g, first_m = self.two_pr_group()
        report = self.measure()
        self.assertEqual(report["verified_change_numbers"], [8, 9])
        self.assertEqual(report["window_runner_seconds_per_verified_change"], 625)
        self.assertEqual(report["qualification_attempts_with_receipts"], 1)
        self.api.data[f"git/commits/{first_m}"]["tree"] = {"sha": M}
        self.assertEqual(self.measure()["verified_change_numbers"], [])
        self.api.data[f"git/commits/{first_m}"]["tree"] = {"sha": first_g}
        self.api.data[f"git/commits/{M}"]["parents"] = [{"sha": B}]
        self.assertEqual(self.measure()["verified_change_numbers"], [])

    def stacked_groups(self):
        first_g, first_m = self.two_pr_group()
        for rid in (1, 3):
            self.api.data[f"actions/runs/{rid}/attempts/1/jobs"][0]["started_at"] = at(22)
        earlier = run(4, start=29, end=1229, head=first_g, event="merge_group")
        earlier["head_branch"] = "gh-readonly-queue/main/pr-8-" + B
        self.api.add(earlier)
        self.api.runs.append(earlier)
        self.api.data[f"contents/{attribution.WORKFLOW}?ref={first_g}"] = {"sha": POLICY}
        self.api.data[f"compare/{first_m}...main?per_page=1"] = {
            "status": "ahead",
            "merge_base_commit": {"sha": first_m},
        }
        docs = copy.deepcopy(self.docs)
        docs["subject"].update(head=first_g, tree=first_g, members=docs["subject"]["members"][:1])
        docs["plan"]["run_id"] = "4"
        for name in ("product-plan", "product-run"):
            docs[name]["subject"].update(run_id="4", head=first_g, tree=first_g)
        self.bind(docs)
        self.write(docs)
        return docs

    def test_stacked_groups_charge_all_four_runs_and_only_two_changes(self):
        self.stacked_groups()
        result = self.measure()
        self.assertEqual(result["status"], "COMPLETE")
        self.assertEqual(result["runner_seconds"], 2406)
        self.assertEqual(result["verified_change_numbers"], [8, 9])
        self.assertEqual(result["qualification_attempts_with_receipts"], 2)
        self.assertEqual(result["window_runner_seconds_per_verified_change"], 1203)
        self.assertEqual(result["observed_runner_seconds_by_bucket"]["merge_group"], 2400)

    def test_early_landing_requires_a_completed_consistent_prefix(self):
        self.stacked_groups()
        self.api.data["pulls/8"]["merged_at"] = at(1230)
        self.assertEqual(self.measure()["window_runner_seconds_per_verified_change"], 1203)
        self.api.data["pulls/8"]["merged_at"] = at(1228)
        early = self.measure()
        self.assertEqual(early["status"], "PARTIAL")
        self.assertEqual(early["verified_change_numbers"], [])
        self.assertIsNone(early["window_runner_seconds_per_verified_change"])

    def test_stacked_groups_refuse_a_divergent_or_ambiguous_prefix(self):
        first = self.stacked_groups()
        member = first["subject"]["members"][0]
        for field, value in (("queue_entry", "other"), ("head", H), ("number", 10), ("commit", G)):
            with self.subTest(field=field), patch.dict(member, {field: value}):
                self.bind(first)
                self.write(first)
                result = self.measure()
                self.assertEqual(result["status"], "PARTIAL")
                self.assertEqual(result["runner_seconds"], 2406)
                self.assertIsNone(result["window_runner_seconds_per_verified_change"])
                if field == "queue_entry":
                    self.assertEqual(result["verified_change_numbers"], [])
        self.bind(first)
        self.write(first)
        old_main = self.api.data["pulls/8"]["merge_commit_sha"]
        for field, value in (("parents", [{"sha": H}]), ("tree", {"sha": TREE})):
            with self.subTest(field=field), patch.dict(
                self.api.data[f"git/commits/{old_main}"], {field: value}
            ):
                result = self.measure()
                self.assertEqual(result["status"], "PARTIAL")
                self.assertEqual(result["verified_change_numbers"], [])

    def test_elapsed_budget_misses_are_independent_of_occupation(self):
        self.group["updated_at"] = at(1330)
        self.api.data["actions/runs/2/attempts/1/jobs"][0]["completed_at"] = at(1250)
        self.api.data["pulls/9"]["merged_at"] = at(1350)
        report = self.measure()
        self.assertEqual(report["status"], "COMPLETE")
        self.assertEqual(report["attempts"][1]["runner_seconds"], 1190)
        self.assertEqual(report["qualification_budget_misses"], [])
        self.assertEqual(
            report["qualification_elapsed_budget_misses"],
            [dict(run_id=2, attempt=1, elapsed_seconds=1270)],
        )
        self.assertEqual(report["decision"], "REPAIR_REQUIRED")
        self.group["updated_at"] = at(1260)
        report = self.measure()
        self.assertEqual(report["qualification_elapsed_budget_misses"], [])
        self.assertEqual(report["decision"], "NOT_PROVEN")

    def test_no_credit_for_stale_proof_or_unrelated_merge(self):
        for path, key, value in (
            ("pulls/9", "head", {"sha": G}),
            ("pulls/9", "merged", False),
            (f"git/commits/{M}", "tree", {"sha": M}),
            (f"git/commits/{G}", "parents", [{"sha": H}]),
            (f"compare/{M}...main?per_page=1", "status", "behind"),
            (f"contents/{attribution.WORKFLOW}?ref={G}", "sha", M),
        ):
            with self.subTest(path=path, key=key), patch.dict(self.api.data[path], {key: value}):
                report = self.measure()
                self.assertEqual(report["status"], "PARTIAL")
                self.assertEqual(report["verified_change_numbers"], [])
                self.assertIsNone(report["window_runner_seconds_per_verified_change"])
                self.assertEqual(report["runner_seconds"], 1225)

    def extension_only(self):
        plan = self.docs["plan"]
        plan["paths"] = ["vscode-extension/src/z.ts", "vscode-extension/src/a.ts"]
        plan["obligations"].append("extension-tests")
        self.docs["qualification"]["results"].append({"id": "extension-tests", "status": "passed"})
        self.bind(self.docs)
        product = self.docs["product-run"]
        server = dict(
            id="build:perllsp",
            kind="product",
            package="perllsp",
            profile="dev",
            features=["default", "full", "product-extras"],
        )
        product["plan"].update(
            changed_paths=sorted(plan["paths"]), runtime_packages=[], obligations=[server]
        )
        actual = dict(
            id=server["id"],
            profile=server["profile"],
            features=list(server["features"]),
            status="passed",
            sha256="a" * 64,
            fresh=0,
            rebuilt=100,
        )
        product.update(expected_cases=0, passed_cases=0, results=[actual])
        self.docs["extension-tests"] = dict(
            subject=copy.deepcopy(product["subject"]),
            perllsp_sha256=actual["sha256"],
            node_helpers=dict(passed=3, total=3, skipped=[]),
            passed_cases=7,
            passed_suites=3,
            grammar_fixtures=["hello.pl"],
            jest_sha256="b" * 64,
        )

    def test_only_bound_extension_runtime_can_substitute_for_an_empty_cargo_selection(self):
        self.extension_only()
        report = self.measure()
        self.assertEqual(report["status"], "COMPLETE")
        (result,) = report["attempts"][1]["product"]
        self.assertEqual(result["sha256"], "a" * 64)
        self.assertEqual(result["extension"]["passed_cases"], 7)
        record = self.docs["extension-tests"]
        product = self.docs["product-run"]
        for obj, key, value in (
            (record, "perllsp_sha256", "d" * 64),
            (record, "passed_cases", 0),
            (record, "passed_suites", 8),
            (record, "jest_sha256", "fake"),
            (record, "grammar_fixtures", []),
            (record["node_helpers"], "total", 7),
            (record["subject"], "run_attempt", "2"),
            (record["subject"], "tree", B),
            (product["plan"], "runtime_packages", ["omitted"]),
        ):
            with self.subTest(key=key), patch.dict(obj, {key: value}):
                self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 0)
        plan = self.docs["plan"]
        plan["obligations"].pop()
        self.docs["qualification"]["results"].pop()
        self.bind(self.docs)
        self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 0)

    def test_missing_extension_receipt_never_credits_the_server_build(self):
        self.extension_only()
        del self.docs["extension-tests"]
        report = self.measure()
        self.assertEqual(report["qualification_attempts_with_receipts"], 0)
        self.assertIsNone(report["window_runner_seconds_per_verified_change"])

    def test_not_applicable_requires_an_empty_runtime_plan(self):
        product = self.docs["product-run"]
        product["plan"]["obligations"].clear()
        product.update(status="not_applicable", expected_cases=0, passed_cases=0, results=[])
        self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 0)
        product["plan"]["runtime_packages"].clear()
        self.docs["plan"]["paths"] = product["plan"]["changed_paths"] = ["docs/notes.md"]
        self.bind(self.docs)
        self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 1)

    def test_invalid_product_units_identities_or_paths_never_receive_credit(self):
        self.extension_only()
        product = self.docs["product-run"]
        (server,) = product["results"]
        (selection,) = product["plan"]["obligations"]
        for obj, key, value in (
            (product["plan"], "changed_paths", ["another/path"]),
            (product["plan"], "changed_paths", self.docs["plan"]["paths"]),
            (selection, "package", "perl-dap"),
            (server, "features", ["default"]),
            (server, "profile", "test"),
            (server, "fresh", -1),
            (server, "fresh", True),
            (server, "rebuilt", -1),
            (server, "rebuilt", "100"),
            (server, "rebuilt", 0),
            (server, "sha256", "not-an-identity"),
        ):
            with self.subTest(key=key, value=value), patch.dict(obj, {key: value}):
                self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 0)
        for key in ("sha256", "profile", "features", "fresh", "rebuilt"):
            with self.subTest(key=key), patch.dict(server):
                del server[key]
                self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 0)

    def test_wrong_generation_omitted_steps_and_compile_only_or_empty_runtime_refuse(self):
        product = self.docs["product-run"]
        (row,) = product["results"]
        for obj, key, value in (
            (self.docs["result"], "plan_sha256", "wrong"),
            (self.docs["qualification"], "results", []),
            (self.docs["plan"], "run_attempt", "2"),
            (row, "suites", []),
            (row["suites"][0], "passed_cases", 0),
            (row["suites"][0], "features", ["default"]),
            (row["suites"][0], "sha256", ""),
            (row, "fresh", False),
            (row, "rebuilt", -1),
            (product["plan"], "changed_paths", ["stale"]),
            (row, "expected_cases", 0),
            (product["plan"]["obligations"][0], "kind", "check"),
            (product, "status", "not_applicable"),
        ):
            with self.subTest(key=key), patch.dict(obj, {key: value}):
                report = self.measure()
                self.assertEqual(report["qualification_attempts_with_receipts"], 0)
                self.assertEqual(report["decision"], "NOT_PROVEN")
                self.assertEqual(report["verified_change_numbers"], [])
                self.assertIsNone(report["window_runner_seconds_per_verified_change"])


if __name__ == "__main__":
    unittest.main()
