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
        jobs.append(dict(job(item, 11), conclusion="skipped", runner_id=None, runner_group_id=None,
                         runner_name=None, runner_group_name=None, steps=[]))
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
        api.runs[1].update(name="CI", check_suite_id=1, display_title=f"Admission PR 9 @ {H}")

        def corrupt(path):
            payload = api(path)
            if "/runs?" in path:
                query = parse_qs(urlsplit(path).query)
                if query["created"] == [at(1) + ".." + at(2)]:
                    payload["workflow_runs"] = [
                        dict(r, **conflict) if r["id"] == 2 else r for r in payload["workflow_runs"]
                    ]
            return payload

        for conflict in ({"name": "other"}, {"head_sha": M}, {"check_suite_id": 2}, {"check_suite_id": True},
                         {"display_title": f"Admission PR 10 @ {H}"}):
            with self.subTest(conflict=conflict):
                report = actuals.Collection(REPO, at(0), at(2), at(100), corrupt, 2000).report()
                self.assertEqual(report["sample_completeness"], "partial_sample")
                self.assertIsNone(report["runner_seconds"])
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

    def test_charge_assigned_cancellation_but_exclude_confirmed_unassigned_from_span(self):
        item = run(8, outcome="cancelled")
        api = Api(item)
        endpoint = "actions/runs/8/attempts/1/jobs"
        assigned = dict(job(item, 1), started_at=at(10), completed_at=at(14))
        unassigned = dict(
            job(item, 2), runner_id=0, runner_name="", runner_group_id=0, runner_group_name="", steps=[]
        )
        api.data[endpoint] = [assigned, unassigned]
        row, = api.report()["attempts"]
        self.assertEqual(row["runner_seconds"], 4)
        self.assertEqual(row["active_span_seconds"], 4)
        self.assertEqual([j["runner_seconds"] for j in row["jobs"]], [4, 0])
        self.assertTrue(row["jobs"][1]["cancelled_before_assignment"])
        for field, invalid in {
            "steps": [{"conclusion": "cancelled"}], "runner_id": False,
            "runner_group_id": False, "runner_group_name": "Hosted", "runner_name": "assigned",
            "started_at": at(65), "completed_at": at(66), "status": "queued", "conclusion": "success",
        }.items():
            for remove in (False, True):
                with self.subTest(field=field, remove=remove):
                    bad = dict(unassigned)
                    if remove:
                        del bad[field]
                    else:
                        bad[field] = invalid
                    api.data[endpoint] = [assigned, bad]
                    report = api.report()
                    self.assertIsNone(report["runner_seconds"])
                    self.assertEqual(report["attempts"][0]["observed_runner_seconds"], 4)
        api.data[endpoint] = [unassigned]
        row, = api.report()["attempts"]
        self.assertEqual(row["runner_seconds"], 0)
        self.assertIsNone(row["active_span_seconds"])
        item["conclusion"] = "success"
        self.assertIsNone(api.report()["runner_seconds"])

    def cancelled_placeholder(self, *, end=30):
        attempt = dict(run(7, outcome="cancelled", event="workflow_dispatch"), check_suite_id=81, name="CI")
        api = Api(attempt)
        assigned = dict(job(attempt, 71), started_at=at(1), completed_at=at(5))
        listing = dict(
            job(attempt, 72), created_at=at(30), started_at=at(30), completed_at=at(end),
            runner_id=None, runner_name=None, runner_group_id=None, runner_group_name=None, steps=[],
            node_id="CR_72", head_branch="main", workflow_name="CI",
            url=f"https://api.github.com/repos/{REPO}/actions/jobs/72",
            html_url=f"https://github.com/{REPO}/actions/runs/7/job/72",
            run_url=f"https://api.github.com/repos/{REPO}/actions/runs/7",
            check_run_url=f"https://api.github.com/repos/{REPO}/check-runs/72",
        )
        api.data["actions/runs/7/attempts/1/jobs"] = [assigned, listing]
        details = api.data["actions/jobs/72"] = copy.deepcopy(listing)
        check = api.data["check-runs/72"] = dict(
            id=72, name=listing["name"], status="completed", conclusion="cancelled", head_sha=H,
            check_suite={"id": 81}, app={"id": 15368}, started_at=at(30), completed_at=at(end),
            node_id=listing["node_id"], url=listing["check_run_url"], html_url=listing["html_url"],
            details_url=listing["html_url"],
        )
        return api, listing, details, check

    def test_corroborated_null_cancellations_retain_times_without_occupying_a_runner(self):
        for end in (30, 29):
            with self.subTest(end=end):
                api, _, _, _ = self.cancelled_placeholder(end=end)
                report = api.report()
                row, = report["attempts"]
                self.assertEqual(report["sample_completeness"], "complete")
                self.assertEqual(report["runner_seconds"], 4)
                self.assertEqual(report["observed_failed_runner_seconds"], 4)
                self.assertEqual(row["active_span_seconds"], 4)
                self.assertEqual(row["conclusion"], "cancelled")
                self.assertEqual([job["runner_seconds"] for job in row["jobs"]], [4, 0])
                cancelled = row["jobs"][1]
                self.assertTrue(cancelled["cancelled_before_assignment"])
                self.assertEqual(cancelled["cancellation_check_run_id"], 72)
                self.assertEqual(cancelled["started_at"], at(30))
                self.assertEqual(cancelled["completed_at"], at(end))
                self.assertEqual(api.calls[-2:], ["actions/jobs/72", "check-runs/72"])
                self.assertEqual(report["requests"], 4)
                self.assertIsNone(report["all_in_cost_per_landing"])

    def test_null_cancellation_needs_explicit_no_runner_fields_and_placeholder_times(self):
        for field, value in {
            "runner_id": 0, "runner_group_id": 17, "runner_name": "", "runner_group_name": "hosted",
            "steps": [{"conclusion": "cancelled"}], "created_at": at(29), "started_at": at(29),
            "completed_at": at(31), "check_run_url": "https://example.org/check-runs/72",
        }.items():
            for remove in (False, True):
                with self.subTest(field=field, remove=remove):
                    api, listing, details, check = self.cancelled_placeholder()
                    for source in (listing, details):
                        if remove:
                            del source[field]
                        else:
                            source[field] = value
                    if field in ("started_at", "completed_at"):
                        check[field] = value
                    report = api.report()
                    self.assertIsNone(report["runner_seconds"])
                    self.assertEqual(report["observed_runner_seconds"], 4)
        for end in (28, 31):
            api, _, _, _ = self.cancelled_placeholder(end=end)
            self.assertIsNone(api.report()["runner_seconds"])

    def test_null_cancellation_refuses_conflicting_or_unavailable_witnesses(self):
        for source, changes in (
            ("job", {"id": 1, "run_attempt": True, "run_id": 8, "head_sha": G, "runner_id": 8,
                     "node_id": "other", "url": "other", "html_url": "other", "run_url": "other",
                     "head_branch": "other", "workflow_name": "other",
                     "steps": [{}], "status": "queued", "conclusion": "success", "completed_at": at(31)}),
            ("check", {"id": 73, "name": "other", "app": {"id": 1}, "check_suite": {"id": 82},
                       "node_id": "other", "url": "other", "html_url": "other",
                       "status": "queued", "conclusion": "skipped", "head_sha": G,
                       "details_url": f"https://github.com/{REPO}/actions/runs/8/job/72",
                       "started_at": at(29), "completed_at": at(30)}),
        ):
            for field, value in changes.items():
                with self.subTest(source=source, field=field):
                    api, _, details, check = self.cancelled_placeholder(end=29)
                    target = details if source == "job" else check
                    target[field] = value
                    self.assertIsNone(api.report()["runner_seconds"])
        for budget in (2, 3):
            api, _, _, _ = self.cancelled_placeholder()
            report = api.report(limit=budget)
            self.assertEqual(report["requests"], budget)
            self.assertIsNone(report["runner_seconds"])
            self.assertEqual(report["observed_runner_seconds"], 4)

    def test_null_cancellation_cannot_explain_a_different_attempt_or_an_assigned_job(self):
        for change in (
            {"check_suite_id": 82}, {"conclusion": "failure"}, {"updated_at": at(29)},
            {"name": "other workflow"}, {"head_branch": "another-branch"},
        ):
            with self.subTest(change=change):
                api, _, _, _ = self.cancelled_placeholder(end=29)
                api.runs[0].update(change)
                self.assertIsNone(api.report()["runner_seconds"])
        api, _, _, _ = self.cancelled_placeholder()
        api.runs[0]["run_attempt"] = 2
        api.add(api.runs[0])
        api.data["actions/runs/7/attempts/1"] = run(7, outcome="cancelled", event="workflow_dispatch")
        self.assertIsNone(api.report()["attempts"][0]["runner_seconds"])
        api, listing, _, _ = self.cancelled_placeholder(end=29)
        listing["runner_id"] = 51
        self.assertIsNone(api.report()["runner_seconds"])
        listing.update(completed_at=at(39))
        report = api.report()
        self.assertEqual(report["runner_seconds"], 13)
        self.assertFalse(report["attempts"][0]["jobs"][1]["cancelled_before_assignment"])
        self.assertNotIn("actions/jobs/72", api.calls)

    def test_missing_null_cancellation_read_keeps_later_assigned_cost_visible(self):
        for endpoint in ("actions/jobs/72", "check-runs/72"):
            with self.subTest(endpoint=endpoint):
                api, _, _, _ = self.cancelled_placeholder()
                api.data["actions/runs/7/attempts/1/jobs"].reverse()
                del api.data[endpoint]
                report = api.report()
                self.assertIsNone(report["runner_seconds"])
                self.assertEqual(report["observed_runner_seconds"], 4)
                self.assertEqual(report["sample_completeness"], "partial_sample")

    def test_null_cancellation_does_not_certify_an_unsettled_or_disputed_run(self):
        for invalid in (None, "", 42):
            with self.subTest(workflow=invalid):
                api, listing, details, _ = self.cancelled_placeholder()
                api.runs[0]["name"] = listing["workflow_name"] = details["workflow_name"] = invalid
                self.assertIsNone(api.report()["runner_seconds"])
        for mode in ("late", "disputed"):
            with self.subTest(mode=mode):
                api, _, _, _ = self.cancelled_placeholder()
                if mode == "disputed":
                    api.runs.append(dict(api.runs[0], head_sha=G))
                else:
                    api.runs[0]["updated_at"] = at(5001)
                report = api.report()
                self.assertIsNone(report["runner_seconds"])
                self.assertFalse(any(
                    job.get("cancellation_check_run_id") for row in report["attempts"] for job in row["jobs"]
                ))
                self.assertNotIn("actions/jobs/72", api.calls)

    def test_repeated_placeholder_keeps_only_an_identical_observation(self):
        for change in ({}, {"runner_id": 19}, {"run_id": 8}, {"run_attempt": True}, {"node_id": "other"}):
            with self.subTest(change=change):
                api, listing, _, _ = self.cancelled_placeholder(end=29)
                api.data["actions/runs/7/attempts/1/jobs"].append(dict(listing, **change))
                report = api.report()
                self.assertIsNone(report["runner_seconds"])
                self.assertEqual(report["observed_runner_seconds"], 4)
                row, = report["attempts"]
                first, second = row["jobs"]
                self.assertEqual(first["runner_seconds"], 4)
                if change:
                    self.assertIsNone(second["runner_seconds"])
                    self.assertFalse(second["cancelled_before_assignment"])
                    self.assertNotIn("cancellation_check_run_id", second)
                else:
                    self.assertEqual(second["runner_seconds"], 0)
                    self.assertTrue(second["cancelled_before_assignment"])
                    self.assertEqual(second["cancellation_check_run_id"], 72)

    def test_jobless_cancellation_requires_same_completed_empty_actions_suite(self):
        item = dict(run(9, outcome="cancelled"), check_suite_id=149)
        api = Api(item)
        api.data["actions/runs/9/attempts/1/jobs"] = []
        suite = "check-suites/149"
        runs = suite + "/check-runs?filter=all&per_page=100&page=1"
        api.data[suite] = dict(
            id=149, head_sha=H, app={"id": 15368}, repository={"id": 7},
            status="completed", conclusion="cancelled", latest_check_runs_count=0,
        )
        api.data[runs] = dict(total_count=0, check_runs=[])
        report = api.report()
        row, = report["attempts"]
        self.assertEqual(report["runner_seconds"], 0)
        self.assertEqual(row["empty_cancelled_suite_id"], 149)
        self.assertFalse(report["verified_change_numbers"])
        for table, field, value in (
            (item, "check_suite_id", False), (item, "run_attempt", 2),
            (api.data[suite], "id", 150), (api.data[suite], "head_sha", G),
            (api.data[suite], "app", {"id": 123}), (api.data[suite], "repository", {"id": 8}),
            (api.data[suite], "status", "queued"), (api.data[suite], "conclusion", "success"),
            (api.data[suite], "latest_check_runs_count", 1),
            (api.data[suite], "latest_check_runs_count", False),
            (api.data[runs], "total_count", 1), (api.data[runs], "total_count", False),
            (api.data[runs], "check_runs", [{"id": 1}]),
        ):
            with self.subTest(field=field, value=value), patch.dict(table, {field: value}):
                self.assertIsNone(api.report()["attempts"][0]["runner_seconds"])
        for endpoint in (runs, suite):
            del api.data[endpoint]
            self.assertIsNone(api.report()["runner_seconds"])

    def test_only_terminal_nonstarts_can_have_a_confirmed_empty_jobs_page(self):
        for outcome in ("skipped", "startup_failure", "action_required", "failure", "success", "cancelled"):
            with self.subTest(conclusion=outcome):
                api = Api(run(7, outcome=outcome, event="pull_request_target", end=0))
                endpoint = "actions/runs/7/attempts/1/jobs"
                api.data[endpoint] = []
                report = api.report()
                row, = report["attempts"]
                self.assertEqual(row["conclusion"], outcome)
                self.assertEqual(row["job_count"], 0)
                expected = 0 if outcome in ("skipped", "startup_failure", "action_required") else None
                self.assertEqual(row["runner_seconds"], expected)
                self.assertEqual(report["runner_seconds"], expected)
                self.assertFalse(report["verified_change_numbers"])
                del api.data[endpoint]
                self.assertIsNone(api.report()["runner_seconds"])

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
                    draft=False,
                    title_kind="issue",
                    title_body_sha256="a" * 64,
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
            paths=["crates/foo/tests/abc.rs"],
            policy=POLICY,
        )
        self.changed_paths(G, plan["paths"])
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
                results=[dict(id=check, status="passed", seconds=0.5) for check in checks],
            )
        suite = {"kind": "lib", "name": "foo"}
        names = ["a", "b", "c"]
        proof = dict(
            suite,
            expected_cases=3,
            passed_cases=3,
            executable="build/debug/build/foo/0123456789abcdef/out/foo-0123456789abcdef",
            profile="test",
            expected_names=names,
            passed_names=list(names),
            ignored_names=[],
            ignored_sha256=hashlib.sha256(b"[]").hexdigest(),
            case_sha256=hashlib.sha256(json.dumps(names).encode()).hexdigest(),
            sha256="b" * 64,
            features=["default", "workspace"],
            ignored_cases=0,
        )
        product_plan = dict(
            schema="queue-product.v1",
            status="planned",
            results=[],
            expected_cases=0,
            passed_cases=0,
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
                        resolved_features=proof["features"][:],
                        products=[],
                        companions=["cli"],
                        suites=[suite],
                    )
                ],
            },
        )
        self.docs["product-plan"] = product_plan
        self.docs["product-run"] = dict(
            product_plan,
            status="passed",
            worker={
                "jobs": "4",
                "rustc": "rustc 1.100.0 (build)\nhost: x86_64-unknown-linux-gnu\nrelease: 1.100.0",
                "cargo": "cargo 1.100.0 (build)",
            },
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
                    product_sha256={},
                    companion_sha256={"cli": "c" * 64},
                    suites=[proof],
                )
            ],
        )

    def changed_paths(self, group, paths):
        self.api.data[f"compare/{B}...{group}?per_page=1"] = {
            "merge_base_commit": {"sha": B},
            "status": "ahead",
            "files": [{"filename": path, "status": "modified"} for path in paths],
        }

    def write(self, docs):
        docs = copy.deepcopy(docs)
        plan = docs["plan"]
        directory = self.root / f"native-{plan['run_id']}-1-{docs['subject']['head']}"
        directory.mkdir(exist_ok=True)
        members = docs["subject"]["members"]
        reports = {
            "formatting": ["formatter"],
            "product-plan": ["product-plan"],
            "trusted-policy": ["non-rust", *(f"cp00-{m['number']}" for m in members)],
            "product": ["product-run"],
            "extension-tests": ["extension-tests"],
            "public-api": ["api-filter"],
        }
        s = docs["subject"]
        docs.setdefault("formatter", {
            "result": "pass", "subject": {"repository_sha": s["head"], "repository_tree_sha": s["tree"]},
        })
        docs.setdefault("non-rust", {
            "outcome": "pass", "event_name": "merge_group" if len(members) == 1 else "native_queue_stack",
            "base_sha": s["base"], "evaluator_commit": s["base"],
            "subject_sha": s["head"], "subject_tree_sha": s["tree"],
        })
        for m in members:
            docs.setdefault(f"cp00-{m['number']}", {
                "schema_version": "semantic_close_containment_report.v1",
                "repository": REPO, "pull_request_number": m["number"],
                "posture": "PASS", "aggregate_code": "PASS_NOT_APPLICABLE", "rows": [],
                "subject_snapshot": {
                    "source": "pulls_api", "event_head_sha": m["head"], "head_sha": m["head"],
                    "title_body_sha256": m["title_body_sha256"],
                },
            })

        def raw(stem):
            return json.dumps(docs[stem]).encode()

        def fingerprint(stem):
            return hashlib.sha256(raw(stem)).hexdigest() if stem in docs else "b" * 64

        for phase in ("admission", "qualification"):
            for step in docs[phase]["results"]:
                if step["status"] == "passed":
                    step["reports"] = {
                        name + ".json": fingerprint(name) for name in reports.get(step["id"], [])
                    }
        docs["result"]["step_sha256"] = {
            key + ".json": fingerprint(key) for key in ("subject", "plan", "admission", "qualification")
        }
        for name in docs:
            (directory / (name + ".json")).write_bytes(raw(name))
        return directory

    @staticmethod
    def bind(docs):
        digest = hashlib.sha256(json.dumps(docs["plan"], sort_keys=True).encode()).hexdigest()
        for key in ("admission", "qualification", "result"):
            docs[key]["plan_sha256"] = digest

    def measure(self):
        self.write(self.docs)
        return self.api.report(evidence=self.root)

    def previous_attempts(self, *, after_product=False):
        """Old admitted head, paid failure, cancelled edit and refreshed admission."""
        prior, rejected = "1" * 40, "2" * 40
        self.docs["subject"]["members"][0]["head_repository_id"] = 7
        self.bind(self.docs)
        # The reviewed head and its queue entry come after these four rows.
        self.pr.update(created_at=at(20), run_started_at=at(20), head_branch="topic")
        self.api.add(self.pr)
        self.group["display_title"] = f"Qualification @ {G}"
        old = dict(
            run(3, end=3, head=prior),
            head_branch="topic", display_title=f"Admission PR 9 @ {prior}",
        )
        failed = dict(
            run(4, start=6, end=12, head=rejected, event="merge_group", outcome="failure"),
            head_branch=self.group["head_branch"], display_title=f"Qualification @ {rejected}",
        )
        edit = dict(old, id=5, created_at=at(14), run_started_at=at(14), updated_at=at(16),
                    conclusion="cancelled")
        title = dict(self.pr, id=6, created_at=at(17), run_started_at=at(17), updated_at=at(19),
                     conclusion="failure")
        for row in (old, failed, edit, title):
            self.api.runs.append(row)
            self.api.add(row)
        for row in self.api.runs:
            row.update(workflow_id=77, head_repository={"id": 7})
        self.api.data["pulls/9"]["head"].update(repo={"id": 7}, ref="topic")
        self.api.data["pulls/9"]["base"]["sha"] = B
        self.api.data[f"compare/{prior}...{H}?per_page=1"] = {
            "base_commit": {"sha": prior}, "ahead_by": 1, "behind_by": 0,
            "total_commits": 1, "commits": [{"sha": H}],
            "merge_base_commit": {"sha": prior}, "status": "ahead",
        }
        self.api.data[f"git/commits/{rejected}"] = {
            "sha": rejected, "parents": [{"sha": B}], "tree": {"sha": "3" * 40},
        }
        self.api.data[f"contents/{attribution.WORKFLOW}?ref={rejected}"] = {"sha": POLICY}
        docs = copy.deepcopy(self.docs)
        docs["subject"].update(head=rejected, tree="3" * 40)
        docs["subject"]["members"][0].update(
            head=prior, commit=rejected, queue_entry="refused", enqueued_at=at(4),
            admission={"run": 3, "attempt": 1, "job": 30001}, head_repository_id=7,
        )
        docs["plan"]["run_id"] = "4"
        self.changed_paths(rejected, docs["plan"]["paths"])
        docs["product-plan"]["subject"].update(head=rejected, tree="3" * 40, run_id="4")
        if after_product:
            for packet in (docs, self.docs):
                packet["plan"]["obligations"].append("public-api")
                packet["qualification"]["results"].append(dict(id="public-api", status="passed", seconds=1))
            self.docs["api-filter"] = {"expected": ["foo"], "passed": ["foo"]}
            self.bind(self.docs)
            docs["product-run"]["subject"] = dict(docs["product-plan"]["subject"])
        else:
            del docs["product-run"]
        docs["qualification"]["results"][-1].update(status="failed", seconds=1.25)
        self.bind(docs)
        folder = self.write(docs)
        (folder / "result.json").unlink()
        return old, failed, edit, title, folder

    def test_charge_prior_native_work_once_without_qualifying_a_failed_group(self):
        self.previous_attempts()
        report = self.measure()
        self.assertEqual(report["runner_seconds"], 1218)
        self.assertEqual(report["observed_failed_runner_seconds"], 10)
        self.assertEqual(report["qualification_attempts_with_receipts"], 1)
        self.assertEqual(report["verified_change_numbers"], [9])
        self.assertEqual(len(report["merge_group_costs"]), 2)
        self.assertEqual(report["qualification_distributions"][0]["count"], 1)
        self.assertEqual(report["qualification_budget_misses"], [
            {"attempt": 1, "run_id": 2, "runner_seconds": 1200},
        ])
        self.assertIsNone(report["all_in_cost_per_landing"])
        self.assertEqual(report["decision"], "REPAIR_REQUIRED")
        self.assertEqual(report["unmatched"], [])
        self.assertEqual(report["status"], "COMPLETE")
        self.assertEqual(report["window_runner_seconds_per_verified_change"], 1218)
        attempts = {r["run_id"]: r for r in report["attempts"]}
        self.assertEqual(attempts[4]["qualification"], "REJECTED")
        self.assertNotIn("members", attempts[4])
        self.assertNotIn("main_commits", attempts[4])
        for rid in (3, 4, 5, 6):
            self.assertEqual(attempts[rid]["charged_to_pr"], 9)
            self.assertEqual(attempts[rid]["attribution"],
                             "rejected_singleton" if rid == 4 else "superseded_admission")

    def test_charge_a_complete_producer_stop_once_at_each_qualification_position(self):
        *_, folder = self.previous_attempts()
        plan = json.loads((folder / "plan.json").read_bytes())
        selected = plan["obligations"][3:]
        for index, failed in enumerate(selected):
            with self.subTest(failed=failed), attribution.native_readers() as (queue, _, _):
                # Use the producer's actual checkpoint on failure, without starting a job.
                refusal = RuntimeError("selected check failed")
                with (
                    patch.dict("os.environ", GH_TOKEN=""),
                    patch("builtins.print"),
                    patch.object(queue, "execute", side_effect=[None] * index + [refusal]) as execute,
                    self.assertRaisesRegex(RuntimeError, "selected check failed"),
                ):
                    queue.perform("qualification", plan, folder)
                self.assertEqual([call.args[0] for call in execute.call_args_list], selected[:index + 1])
                record = json.loads((folder / "qualification.json").read_bytes())
                self.assertEqual(
                    record["results"][index + 1:],
                    [{"id": name, "status": "unattempted"} for name in selected[index + 1:]],
                )
                report = self.measure()
                self.assertEqual(report["unmatched"], [])
                row, = [r for r in report["attempts"] if r["run_id"] == 4]
                self.assertEqual(row["attribution"], "rejected_singleton")
                self.assertEqual(row["charged_to_pr"], 9)
                self.assertEqual(row["qualification"], "REJECTED")
                self.assertEqual(report["runner_seconds"], 1218)
                self.assertEqual(report["observed_failed_runner_seconds"], 10)
                self.assertEqual(report["verified_change_numbers"], [9])
                self.assertEqual(report["qualification_attempts_with_receipts"], 1)
                self.assertEqual(report["qualification_distributions"][0]["count"], 1)
                self.assertIsNone(report["all_in_cost_per_landing"])

    def test_only_a_complete_ordered_stopped_phase_can_link_a_rejection(self):
        *_, folder = self.previous_attempts()
        path = folder / "qualification.json"
        phase = json.loads(path.read_bytes())
        plan, policy, product = phase["results"]
        first = dict(id=plan["id"], status="failed", seconds=0)
        stop = dict(id=policy["id"], status="failed", seconds=1)
        untouched = dict(id=product["id"], status="unattempted")
        idle = dict(id=policy["id"], status="unattempted")
        for case, rows in (
            ("first only", [first]),
            ("truncated", [plan, stop]),
            ("reordered", [plan, untouched, stop]),
            ("swapped untouched", [first, untouched, idle]),
            ("repeated", [plan, stop, dict(untouched, id=stop["id"])]),
            ("extra", [plan, stop, untouched, untouched]),
            ("skipped", [plan, stop, dict(untouched, status="skipped")]),
            ("continued", [plan, stop, dict(untouched, status="passed")]),
            ("second failure", [plan, stop, product]),
            ("unstarted before refusal", [dict(first, status="unattempted"), stop, untouched]),
            ("never failed", [plan, policy, dict(product, status="passed", reports={})]),
            ("wrong timing before failure", [dict(plan, seconds=False), stop, untouched]),
            ("missing proof before failure", [dict(plan, reports={}), stop, untouched]),
            ("substituted proof", [dict(plan, reports={"product-plan.json": "b" * 64}), stop, untouched]),
            ("measured after stop", [plan, stop, dict(untouched, seconds=0)]),
            ("proof after stop", [plan, stop, dict(untouched, reports={})]),
            ("proof on failure", [plan, policy, dict(product, reports={})]),
            ("no failure time", [plan, policy, {"id": product["id"], "status": "failed"}]),
            ("invalid time", [plan, policy, dict(product, seconds=True)]),
            ("negative time", [plan, policy, dict(product, seconds=-1)]),
            ("nonfinite time", [plan, policy, dict(product, seconds=float("inf"))]),
        ):
            with self.subTest(case=case):
                path.write_text(json.dumps(dict(phase, results=rows)))
                self.unallocated(4)

    def test_qualification_cost_requires_a_complete_successful_admission(self):
        *_, folder = self.previous_attempts()
        admission = folder / "admission.json"
        qualification = folder / "qualification.json"
        start = json.loads(admission.read_bytes())
        end = json.loads(qualification.read_bytes())
        checks = start["results"]
        work = end["results"]
        failure = dict(id="formatting", status="failed", seconds=1)
        stopped = [dict(id=row["id"], status="unattempted") for row in work]
        untimed = dict(checks[-1])
        del untimed["seconds"]
        for case, before, after in (
            ("failed admission", [*checks[:-1], failure], stopped),
            ("crossed boundary", checks[:-1], [checks[-1], *work]),
            ("extra admission", [*checks, work[0]], work[1:]),
            ("out of order", checks[::-1], work),
            ("missing timing", [*checks[:-1], untimed], work),
        ):
            with self.subTest(case=case):
                admission.write_text(json.dumps(dict(start, results=before)))
                qualification.write_text(json.dumps(dict(end, results=after)))
                self.unallocated(4)

    def test_rejected_group_needs_its_own_preview_even_with_recomputed_digests(self):
        *_, folder = self.previous_attempts()
        docs = {f.stem: json.loads(f.read_bytes()) for f in folder.glob("*.json")}
        preview = docs["product-plan"]
        no_tests = dict(preview["plan"], runtime_packages=[])
        self.assertEqual(self.measure()["unmatched"], [])
        for field, value in (
            ("subject", self.docs["product-plan"]["subject"]),
            ("subject", dict(preview["subject"], run_attempt="2")),
            ("subject", dict(preview["subject"], tree=TREE)),
            ("status", "failed"),
            ("schema", "unknown"),
            ("plan", {"changed_paths": self.docs["plan"]["paths"]}),
            ("plan", dict(preview["plan"], obligations=[])),
            ("plan", dict(no_tests, obligations=[])),
            ("plan", dict(no_tests, obligations=[{"id": "lint:lib", "kind": "lint"}])),
            ("plan", dict(no_tests, obligations=[{"id": "build:perllsp", "kind": "product"}])),
            ("plan", dict(preview["plan"], obligations=preview["plan"]["obligations"] * 2)),
            ("plan", dict(preview["plan"], obligations=[{"id": "invented"}])),
            ("plan", dict(preview["plan"], obligations=[{"id": "invented", "kind": "other"}])),
            ("plan", dict(preview["plan"], runtime_packages=["foreign"])),
            ("results", [{"status": "passed"}]),
            ("passed_cases", True),
        ):
            with self.subTest(field=field, value=value), patch.dict(preview, {field: value}):
                self.rewrite_refusal(docs)
                self.unallocated(4)

    def test_empty_runtime_before_a_refusal_is_valid_for_documentation(self):
        *_, folder = self.previous_attempts()
        docs = {f.stem: json.loads(f.read_bytes()) for f in folder.glob("*.json")}
        paths = ["docs/ci/example.md"]
        self.changed_paths(docs["subject"]["head"], paths)
        docs["plan"]["paths"] = paths
        docs["product-plan"]["plan"].update(changed_paths=paths, obligations=[], runtime_packages=[])
        self.rewrite_refusal(docs)
        self.assertEqual(self.measure()["unmatched"], [])

    def test_product_must_be_verified_if_a_later_check_failed(self):
        *_, folder = self.previous_attempts(after_product=True)
        docs = {f.stem: json.loads(f.read_bytes()) for f in folder.glob("*.json")}
        self.assertEqual(self.measure()["unmatched"], [])
        for field, value in (
            ("status", "failed"),
            ("subject", self.docs["product-run"]["subject"]),
            ("results", []),
            ("passed_cases", 0),
        ):
            with self.subTest(field=field), patch.dict(docs["product-run"], {field: value}):
                self.rewrite_refusal(docs)
                self.unallocated(4)

    def test_malformed_refusal_preserves_spend_without_linking_it(self):
        *_, folder = self.previous_attempts()
        path = folder / "current.json"
        current = json.loads(path.read_bytes())
        current["members"][0]["admission"]["attempt"] = True
        for case, data in (("boolean", json.dumps(current)), ("nested", "[" * 4000 + "]" * 4000)):
            with self.subTest(case=case):
                path.write_text(data)
                self.unallocated(4)
                self.assertEqual(self.measure()["runner_seconds"], 1218)

    def test_no_allocation_with_stale_or_missing_failed_receipts(self):
        *_, folder = self.previous_attempts()
        for name in ("current", "subject", "plan", "admission", "qualification"):
            path = folder / f"{name}.json"
            data = path.read_bytes()
            path.unlink()
            self.unallocated(4)
            path.write_bytes(data)
        self.assertEqual(self.measure()["unmatched"], [])
        (folder / "result.json").write_text("{}")
        self.unallocated(4)
        (folder / "result.json").unlink()
        for stem, field, replacement in (
            ("subject", "tree", G), ("plan", "run_id", "6"), ("plan", "policy", H),
            ("qualification", "plan_sha256", "1" * 64), ("admission", "phase", "other"),
        ):
            with self.subTest(stem=stem, field=field):
                path = folder / f"{stem}.json"
                raw = path.read_bytes()
                path.write_text(json.dumps(dict(json.loads(raw), **{field: replacement})))
                self.unallocated(4)
                path.write_bytes(raw)

    def unallocated(self, number):
        report = self.measure()
        self.assertEqual(report["status"], "PARTIAL")
        self.assertIsNone(report["window_runner_seconds_per_verified_change"])
        self.assertIn(number, [item["run_id"] for item in report["unmatched"]])
        self.assertFalse(any(r.get("charged_to_pr") for r in report["attempts"] if r["run_id"] == number))

    def test_cost_needs_unique_registered_jobs_heads_and_chronology(self):
        old, rejected, edit, title, _ = self.previous_attempts()
        self.assertEqual(self.measure()["unmatched"], [])
        for obj, field, value, number in (
            (title, "workflow_id", 78, 6), (self.group, "workflow_id", 78, 6),
            (old, "head_repository", {"id": 8}, 3),
            (old, "display_title", "Admission PR 8 @ " + old["head_sha"], 3),
            (edit, "head_branch", "other", 5), (title, "created_at", at(20), 6),
            (rejected, "display_title", "Qualification @ " + G, 4),
            (rejected, "head_branch", "gh-readonly-queue/main/pr-8-" + B, 4),
            (self.api.data["actions/runs/4/attempts/1/jobs"][0], "name", "Other", 4),
            (self.api.data[f"git/commits/{rejected['head_sha']}"], "parents", [{"sha": H}], 4),
            (self.api.data[f"git/commits/{rejected['head_sha']}"], "tree", {"sha": TREE}, 4),
            (self.api.data[f"compare/{old['head_sha']}...{H}?per_page=1"], "status", "diverged", 3),
            (self.api.data["pulls/9"], "merged", False, 3),
        ):
            with self.subTest(field=field, value=value), patch.dict(obj, {field: value}):
                self.unallocated(number)
        del self.api.data[f"compare/{old['head_sha']}...{H}?per_page=1"]
        self.unallocated(3)
        self.unallocated(4)

    def test_registration_only_disagreement_preserves_authoritative_qualification(self):
        self.previous_attempts()
        self.write(self.docs)
        for row in (self.group, self.pr):
            observed = dict(row)
            del observed["workflow_id"]
            collector = actuals.Collection(REPO, at(0), at(100), at(5000), self.api, 250)
            collector.admit(observed, EPOCH, EPOCH + 100)
            report = collector.report(self.root)
            self.assertEqual(report["verified_change_numbers"], [9])
            self.assertEqual(report["qualification_attempts_with_receipts"], 1)
            self.assertEqual(report["runner_seconds"], 1218)
            self.assertEqual(len(report["unmatched"]), 4)
            self.assertIsNone(report["window_runner_seconds_per_verified_change"])

    def test_contradictory_pr_identity_cannot_charge_a_predecessor(self):
        old, _, _, _, _ = self.previous_attempts()
        origin = {"id": 7}
        pull = dict(number=9, head=dict(repo=origin, sha=old["head_sha"], ref="topic"),
                    base=dict(repo=origin, ref="main", sha=B))
        old["pull_requests"] = [pull]
        self.assertEqual(self.measure()["unmatched"], [])
        for obj, field, value in (
            (pull, "number", 8), (pull["head"], "sha", H), (pull["base"], "ref", "release"),
            (pull["head"], "ref", "foreign"), (pull["head"], "repo", {"id": 8}),
            (pull["base"], "repo", {"id": 8}), (old, "pull_requests", [pull, pull]),
            (old, "pull_requests", [None]), (old, "head_repository", {"id": True}),
        ):
            with self.subTest(field=field, value=value), patch.dict(obj, {field: value}):
                self.unallocated(3)
                self.unallocated(4)
        self.docs["subject"]["members"][0]["head_repository_id"] = 8
        self.bind(self.docs)
        self.unallocated(6)

    def test_self_consistent_rewrites_cannot_invent_a_refusal(self):
        *_, folder = self.previous_attempts()
        initial = {f.stem: json.loads(f.read_bytes()) for f in folder.glob("*.json")}
        self.assertEqual(self.measure()["unmatched"], [])
        for case in ("fake-phase", "configuration", "invalid-title", "same-entry", "wrong-job",
                     "same-tip", "earlier-failure", "success", "other-repository"):
            with self.subTest(case=case):
                docs = copy.deepcopy(initial)
                plan, subject = docs["plan"], docs["subject"]
                member = subject["members"][0]
                steps = docs["qualification"]["results"]
                if case == "invalid-title":
                    member["title_kind"] = "placeholder"
                elif case == "same-entry":
                    member["queue_entry"] = "entry"
                elif case == "wrong-job":
                    member["admission"]["job"] = 10001
                elif case == "same-tip":
                    subject["head"] = G
                elif case == "earlier-failure":
                    steps[0]["status"] = "failed"
                elif case == "success":
                    steps[-1]["status"] = "passed"
                elif case == "other-repository":
                    plan["repo"] = "elsewhere/project"
                else:
                    plan["obligations"][-1] = steps[-1]["id"] = case
                plan["subject"] = docs["current"] = subject
                digest = hashlib.sha256(json.dumps(plan, sort_keys=True).encode()).hexdigest()
                for phase in ("admission", "qualification"):
                    docs[phase]["plan_sha256"] = digest
                for name, doc in docs.items():
                    (folder / (name + ".json")).write_text(json.dumps(doc))
                self.unallocated(4)

    def test_retried_attempts_cannot_supply_a_cost_link(self):
        old, _, _, _, _ = self.previous_attempts()
        retry = dict(old, run_attempt=2, updated_at=at(5), run_started_at=at(4))
        self.api.runs[self.api.runs.index(old)] = retry
        self.api.add(retry)
        report = self.measure()
        self.assertEqual(report["observed_retry_runner_seconds"], 1)
        self.assertEqual(report["runner_seconds"], 1219)
        self.assertEqual([(r["run_id"], r["attempt"]) for r in report["unmatched"]],
                         [(3, 1), (3, 2), (4, 1)])
        self.assertIsNone(report["window_runner_seconds_per_verified_change"])

    def rewrite_refusal(self, docs):
        docs["result"] = {}
        self.bind(docs)
        (self.write(docs) / "result.json").unlink()

    def test_two_failed_groups_cannot_claim_the_same_earlier_admission(self):
        _, rejected, _, _, folder = self.previous_attempts()
        other = dict(rejected, id=7)
        self.api.runs.append(other)
        self.api.add(other)
        docs = {f.stem: json.loads(f.read_bytes()) for f in folder.glob("*.json")}
        docs["plan"]["run_id"] = "7"
        docs["product-plan"]["subject"]["run_id"] = "7"
        self.rewrite_refusal(docs)
        self.unallocated(4)
        self.unallocated(7)

    def test_pull_branch_and_compare_cannot_contradict_the_cost_link(self):
        old, *_ = self.previous_attempts()
        api = self.api.data
        head = api["pulls/9"]["head"]
        history = api[f"compare/{old['head_sha']}...{H}?per_page=1"]
        self.assertEqual(self.measure()["unmatched"], [])
        for obj, key, value in (
            (head, "repo", {"id": 8}), (head, "ref", "other"),
            (api["pulls/9"]["base"], "sha", G),
            (history, "base_commit", {"sha": H}), (history, "ahead_by", 0),
            (history, "behind_by", 1), (history, "total_commits", 2),
            (history, "commits", [{"sha": B}]), (history, "commits", []),
            (history, "ahead_by", True), (history, "behind_by", False),
        ):
            with self.subTest(key=key, value=value), patch.dict(obj, {key: value}):
                self.unallocated(3)
                self.unallocated(4)
                report = self.measure()
                self.assertEqual(report["qualification_attempts_with_receipts"], 1)
                self.assertEqual(report["verified_change_numbers"], [9])
        # One item per page. A longer comparison's first entry is not its tip.
        history.update(ahead_by=2, total_commits=2, commits=[{"sha": "4" * 40}])
        self.assertEqual(self.measure()["unmatched"], [])

    def test_conflicting_run_pages_void_only_the_disputed_member_or_group(self):
        self.write(self.docs)
        for i in range(3, 1002):
            row = dict(run(i, start=i % 100, end=100, event="issue_comment", outcome="skipped"),
                       path="review.yml")
            self.api.runs.append(row)
            self.api.add(row)
            self.api.data[f"actions/runs/{i}/attempts/1/jobs"] = [
                dict(job(row, 100000 + i), runner_id=None, runner_name=None,
                     runner_group_id=None, runner_group_name=None, steps=[])
            ]

        def corrupt(path):
            value = self.api(path)
            if "/runs?" in path:
                interval = parse_qs(urlsplit(path).query)["created"]
                if interval == [at(lo) + ".." + at(lo + 50)]:
                    value["workflow_runs"] = [
                        dict(r, **change) if r["id"] == disputed else r for r in value["workflow_runs"]
                    ]
            return value

        for disputed, lo, change in (
            (1, 0, {"display_title": f"Admission PR 10 @ {H}"}),
            (2, 50, {"conclusion": "failure"}),
            (2, 50, {"run_attempt": 2}),
            (2, 50, {"head_sha": M}),
            (2, 50, {"head_sha": "invalid"}),
            (3, 0, {"check_suite_id": 149}),
        ):
            with self.subTest(run=disputed, change=change):
                report = actuals.Collection(REPO, at(0), at(100), at(5000), corrupt, 2000).report(self.root)
                self.assertEqual(report["status"], "PARTIAL")
                self.assertEqual(report["observed_runner_seconds"], 1225)
                self.assertIsNone(report["window_runner_seconds_per_verified_change"])
                self.assertEqual(report["verified_change_numbers"], [9] if disputed == 3 else [])
                self.assertEqual(report["qualification_attempts_with_receipts"], int(disputed == 3))
                row, = [r for r in report["attempts"] if r["run_id"] == disputed]
                self.assertIn("disputed run identity", row["gaps"])

    def test_changed_step_bytes_or_missing_selected_reports_preserve_cost_without_credit(self):
        for name in ("subject", "plan", "admission", "qualification", "formatter", "non-rust",
                     "cp00-9", "product-plan", "product-run"):
            with self.subTest(name=name):
                directory = self.write(self.docs)
                path = directory / f"{name}.json"
                if name in ("non-rust", "cp00-9"):
                    path.unlink()
                else:
                    path.write_bytes(path.read_bytes() + b" ")
                report = self.api.report(evidence=self.root)
                self.assertEqual(report["runner_seconds"], 1225)
                self.assertEqual(report["qualification_attempts_with_receipts"], 0)
                self.assertEqual(report["verified_change_numbers"], [])
                self.assertIsNone(report["window_runner_seconds_per_verified_change"])

    def test_rehashed_invalid_verdicts_and_ineligible_members_preserve_cost_only(self):
        for name, value in (
            ("cp00-9", {"posture": "FAIL", "aggregate_code": "BLOCK"}),
            ("non-rust", {"outcome": "fail"}),
            ("formatter", {"result": "pass", "subject": {"repository_sha": H, "repository_tree_sha": TREE}}),
        ):
            with self.subTest(name=name), patch.dict(self.docs, {name: value}):
                report = self.measure()
                self.assertEqual(report["runner_seconds"], 1225)
                self.assertEqual(report["verified_change_numbers"], [])
        member = self.docs["subject"]["members"][0]
        for key, value in (("draft", True), ("title_kind", "placeholder"), ("title_body_sha256", "bad")):
            with self.subTest(key=key), patch.dict(member, {key: value}):
                self.bind(self.docs)
                self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 0)

    def test_retained_check_requires_all_its_own_reports(self):
        for check in ("policy:check_from_raw", "python:test_dap_protocol_authority", "ripr-contract"):
            with self.subTest(check=check):
                docs = copy.deepcopy(self.docs)
                docs["plan"]["obligations"].append(check)
                docs["qualification"]["results"].append(dict(id=check, status="passed"))
                self.bind(docs)
                self.write(docs)
                self.assertEqual(self.api.report(evidence=self.root)["verified_change_numbers"], [])

    def test_matching_plans_must_identify_the_actual_paths_on_both_sides_of_renames(self):
        for paths in (["docs/fake.md"], ["../fake"], ["x/./y"], ["/root"], ["x//y"]):
            with self.subTest(paths=paths):
                docs = copy.deepcopy(self.docs)
                docs["plan"]["paths"] = docs["product-run"]["plan"]["changed_paths"] = paths
                self.bind(docs)
                self.write(docs)
                self.assertEqual(self.api.report(evidence=self.root)["verified_change_numbers"], [])
        comparison = self.api.data[f"compare/{B}...{G}?per_page=1"]
        item = comparison["files"][0]
        item.update(status="renamed", previous_filename="crates/foo/tests/old.rs")
        self.assertEqual(self.measure()["verified_change_numbers"], [])
        paths = [item["filename"], item["previous_filename"]]
        self.docs["plan"]["paths"] = self.docs["product-run"]["plan"]["changed_paths"] = paths
        self.bind(self.docs)
        self.assertEqual(self.measure()["verified_change_numbers"], [9])
        comparison["merge_base_commit"]["sha"] = H
        self.assertEqual(self.measure()["verified_change_numbers"], [])

    def test_batch_landing_order_cannot_invert_the_verified_squash_chain(self):
        self.two_pr_group()
        self.api.data["pulls/8"]["merged_at"] = at(1890)
        self.api.data["pulls/9"]["merged_at"] = at(1340)
        self.assertEqual(self.measure()["verified_change_numbers"], [])

    def test_result_cannot_omit_or_reassign_a_step_digest(self):
        for replacement in (None, {}, {"../subject.json": "a" * 64}, {"plan.json": "0" * 64}):
            with self.subTest(replacement=replacement):
                path = self.write(self.docs) / "result.json"
                result = json.loads(path.read_bytes())
                if replacement is None:
                    del result["step_sha256"]
                else:
                    result["step_sha256"] = replacement
                path.write_bytes(json.dumps(result).encode())
                self.assertEqual(self.api.report(evidence=self.root)["verified_change_numbers"], [])

    def test_matching_file_digests_do_not_authorize_another_harness_or_case(self):
        row = self.docs["product-run"]["results"][0]
        proof = row["suites"][0]
        for obj, key, value in (
            (row, "companion_sha256", {}),
            (row, "product_sha256", {"unexpected": "a" * 64}),
            (proof, "profile", "dev"),
            (proof, "features", [*proof["features"], "unselected"]),
            (proof, "executable", "build/debug/build/foo/0123456789abcdef/out/other-0123456789abcdef"),
            (proof, "expected_names", ["a", "b", "d"]),
            (proof, "passed_names", ["a", "b", "b"]),
            (proof, "ignored_names", ["c"]),
        ):
            with self.subTest(key=key), patch.dict(obj, {key: value}):
                self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 0)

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

    def test_group_budget_counts_all_companions_and_dispatch_wait_once(self):
        guard = dict(run(3, start=55, end=62, event="merge_group", head=G), path="guard.yml")
        self.api.runs.append(guard)
        self.api.add(guard)
        push = run(4, start=62, end=81, event="push", head=G)
        self.api.runs.append(push)
        self.api.add(push)
        group, = self.measure()["merge_group_costs"]
        self.assertEqual(group["head"], G)
        self.assertEqual(group["attempts"], [[2, 1], [3, 1]])
        self.assertEqual(group["runner_seconds"], 1207)
        self.assertEqual(group["dispatch_to_last_job_seconds"], 1205)
        self.assertEqual(group["last_enqueue_to_last_job_seconds"], 1230)
        self.assertFalse(group["occupied_within_20m"])
        self.assertFalse(group["elapsed_within_20m"])
        self.assertEqual(group["observed_runner_seconds"], 1207)
        del self.api.data["actions/runs/3/attempts/1/jobs"]
        group, = self.measure()["merge_group_costs"]
        self.assertEqual(group["observed_runner_seconds"], 1200)
        for key in ("runner_seconds", "dispatch_to_last_job_seconds", "last_enqueue_to_last_job_seconds",
                    "occupied_within_20m", "elapsed_within_20m"):
            self.assertIsNone(group[key])

    def test_group_budget_preserves_rejections_and_inclusive_twenty_minute_target(self):
        group, = self.measure()["merge_group_costs"]
        self.assertEqual(group["runner_seconds"], 1200)
        self.assertEqual(group["dispatch_to_last_job_seconds"], 1200)
        self.assertTrue(group["elapsed_within_20m"])
        self.assertTrue(group["occupied_within_20m"])
        self.group["conclusion"] = "failure"
        self.api.add(self.group)
        report = self.measure()
        group, = report["merge_group_costs"]
        self.assertEqual(group["runner_seconds"], 1200)
        self.assertIsNone(group["last_enqueue_to_last_job_seconds"])
        self.assertFalse(report["verified_change_numbers"])

    def test_terminal_callback_with_only_unassigned_skips_retains_the_record_at_zero(self):
        for event in ("issue_comment", "pull_request_review", "pull_request_review_comment"):
            callback = dict(run(3, event=event, outcome="skipped"), path=".github/workflows/droid.yml")
            self.api.runs[:] = [r for r in self.api.runs if r["id"] != 3] + [callback]
            self.api.add(callback)
            skipped = dict(job(callback, 31), runner_id=None, runner_group_id=None, runner_name=None,
                           runner_group_name=None, steps=[], started_at=at(10), completed_at=at(5))
            jobs = self.api.data["actions/runs/3/attempts/1/jobs"]
            jobs[:] = [skipped, dict(skipped, id=32)]
            report = self.measure()
            self.assertEqual(report["status"], "COMPLETE")
            self.assertEqual(report["window_runner_seconds_per_verified_change"], 1225)
            self.assertIsNone(report["all_in_cost_per_landing"])
            row, = [r for r in report["attempts"] if r["run_id"] == 3]
            self.assertEqual(row["attribution"], "unassigned_skips")
            self.assertEqual(row["conclusion"], "skipped")
            self.assertEqual(len(row["jobs"]), 2)
            self.assertEqual(row["runner_seconds"], 0)
            self.assertEqual(report["verified_change_numbers"], [9])

    def test_skipped_job_contradictions_in_linked_push_or_companion_void_all_budget_totals(self):
        for event in ("push", "merge_group"):
            item = dict(run(3, start=60, end=63, event=event, head=G, outcome="skipped"), path="other.yml")
            self.api.runs[:] = [r for r in self.api.runs if r["id"] != 3] + [item]
            self.api.add(item)
            clean = dict(job(item, 31), runner_id=None, runner_group_id=None, runner_name=None,
                         runner_group_name=None, steps=[])
            jobs = self.api.data["actions/runs/3/attempts/1/jobs"]
            jobs[:] = [clean]
            self.assertEqual(self.measure()["sample_completeness"], "complete")
            for bad in ({k: v for k, v in clean.items() if k != "runner_id"},
                        dict(clean, runner_id=False), dict(clean, runner_group_id=0),
                        dict(clean, runner_name="assigned", steps=[{"conclusion": "success"}]),
                        dict(clean, steps=[{"conclusion": "skipped"}])):
                with self.subTest(event=event, job=bad):
                    jobs[:] = [bad]
                    report = self.measure()
                    self.assertEqual(report["sample_completeness"], "partial_sample")
                    self.assertIsNone(report["runner_seconds"])
                    self.assertIsNone(report["window_runner_seconds_per_verified_change"])
                    group, = report["merge_group_costs"]
                    self.assertIsNone(group["occupied_within_20m"])
                    self.assertIsNone(group["elapsed_within_20m"])

    def test_no_work_requires_a_complete_and_consistent_skipped_callback(self):
        callback = dict(run(3, event="pull_request_review", outcome="skipped"), path="review.yml")
        self.api.runs.append(callback)
        self.api.add(callback)
        skipped = dict(job(callback, 31), runner_id=None, runner_group_id=None, runner_name=None,
                       runner_group_name=None, steps=[])
        jobs = self.api.data["actions/runs/3/attempts/1/jobs"]
        for delta in ({"runner_id": 0}, {"runner_id": False}, {"runner_group_id": 1},
                      {"runner_name": "host"}, {"runner_group_name": "hosted"}, {"steps": [{}]},
                      {"status": "queued"}, {"conclusion": "cancelled"}, {"runner_id": 21}):
            with self.subTest(delta=delta):
                jobs[:] = [skipped, dict(skipped, id=32, **delta)]
                self.assertIsNone(self.measure()["window_runner_seconds_per_verified_change"])
        for key in ("steps", "runner_group_id", "runner_id", "runner_group_name", "runner_name"):
            with self.subTest(key=key):
                jobs[:] = [{k: v for k, v in skipped.items() if k != key}]
                self.assertIsNone(self.measure()["window_runner_seconds_per_verified_change"])
        jobs[:] = []
        self.assertIsNone(self.measure()["window_runner_seconds_per_verified_change"])
        jobs[:] = [skipped]
        for outcome in ("failure", "cancelled", "startup_failure"):
            with self.subTest(outcome=outcome):
                callback["conclusion"] = outcome
                self.assertIsNone(self.measure()["window_runner_seconds_per_verified_change"])

    def test_skipped_native_events_never_acquire_or_stand_in_for_landing_proof(self):
        for event in ("pull_request", "merge_group", "pull_request_target"):
            item = run(3, event=event, outcome="skipped")
            self.api.runs[:] = [r for r in self.api.runs if r["id"] != 3] + [item]
            self.api.add(item)
            self.api.data["actions/runs/3/attempts/1/jobs"] = [
                dict(job(item, 31), runner_id=None, runner_group_id=None, runner_name=None,
                     runner_group_name=None, steps=[])]
            report = self.measure()
            self.assertEqual(report["status"], "PARTIAL")
            self.assertIsNone(report["window_runner_seconds_per_verified_change"])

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
                draft=False,
                title_kind="issue",
                title_body_sha256="d" * 64,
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
        self.changed_paths(first_g, docs["plan"]["paths"])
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
        self.changed_paths(G, plan["paths"])
        plan["obligations"].append("extension-tests")
        self.docs["qualification"]["results"].append({"id": "extension-tests", "status": "passed"})
        self.bind(self.docs)
        product = self.docs["product-run"]
        server = dict(
            id="build:perllsp",
            kind="product",
            package="perllsp",
            target="perllsp",
            executable="products/perllsp",
            profile="dev",
            features=["default", "full", "product-extras"],
        )
        product["plan"].update(
            changed_paths=sorted(plan["paths"]), runtime_packages=[], obligations=[server]
        )
        actual = dict(
            id=server["id"],
            target=server["target"],
            executable=server["executable"],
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

    def test_surface_shell_receipt_is_bound_to_source_and_complete_execution(self):
        source = b"# required merge surface command 1: one\n# required merge surface command 2: two\n"
        receipt = dict(
            schema_version=1, kind="required_merge_surface_admission", result="pass",
            head=G, head_at_receipt=G, tracked_tree_clean=True, exit_code=0,
            script_sha256=hashlib.sha256(source).hexdigest(), command_names=["one", "two"],
            commands_required=2, commands_attempted=2,
        )
        attribution.verify_surface_command(receipt, G, source)
        for key, value in (
            ("head_at_receipt", H), ("head", H), ("script_sha256", H), ("result", "fail"),
            ("command_names", ["two", "one"]), ("commands_required", 1), ("commands_attempted", 0),
            ("commands_attempted", 2.0), ("schema_version", True), ("exit_code", False),
            ("exit_code", 17), ("tracked_tree_clean", False), ("tracked_tree_clean", 1),
        ):
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                attribution.verify_surface_command(dict(receipt, **{key: value}), G, source)
        for missing in receipt:
            with self.subTest(missing=missing), self.assertRaises(ValueError):
                attribution.verify_surface_command({k: v for k, v in receipt.items() if k != missing}, G, source)
        with self.assertRaises(ValueError):
            attribution.verify_surface_command(receipt, G, source + b"# changed script\n")

    def test_partial_suites_require_a_selected_and_bound_merge_surface(self):
        record = self.docs["product-run"]
        target, = record["results"]
        suite, = target["suites"]
        for obj, key, value in (
            (record["plan"], "split_xtask", True),
            (record["plan"], "split_xtask", False),
            (target, "shared_fresh", []),
            (suite, "partition", {"surface_cases": 3}),
        ):
            with self.subTest(field=key, value=value), patch.dict(obj, {key: value}):
                self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 0)

    def test_surface_credit_needs_original_selection_order_and_receipts(self):
        plan = self.docs["plan"]
        reports = {k + ".json": self.docs[k] for k in ("product-plan", "product-run")}
        row = dict(run_id=2, attempt=1)
        ordered = ["product-plan", "merge-surface", "product"]
        for extra in ({"shared_xtask": None}, {"xtask_census": {}},
                      {"runs": [{"context_sha256": "d" * 64}]}, {"runs": [{"full_census": {}}]}):
            reports["merge-suites.json"] = extra
            with self.subTest(extra=extra), self.assertRaisesRegex(ValueError, "merge surface"):
                attribution.product(reports, dict(plan, obligations=ordered), row)
        with patch.dict(self.docs["product-plan"]["plan"], {"split_xtask": True}):
            del reports["merge-suites.json"]
            with self.assertRaises(ValueError):
                attribution.product(reports, plan, row)
        reports["merge-suites.json"] = {}
        for marker in ({}, {"split_xtask": True}):
            for order in (
                ["product-plan", "product"],
                ["product-plan", "product", "merge-surface"],
                ["merge-surface", "product-plan", "product"],
            ):
                with self.subTest(order=order, marker=marker), patch.dict(self.docs["product-plan"]["plan"], marker):
                    with self.assertRaisesRegex(ValueError, "merge surface"):
                        attribution.product(reports, dict(plan, obligations=order), row)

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
        self.assertEqual(self.measure()["qualification_attempts_with_receipts"], 0)
        self.docs["plan"]["paths"] = product["plan"]["changed_paths"] = ["docs/notes.md"]
        self.changed_paths(G, ["docs/notes.md"])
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
