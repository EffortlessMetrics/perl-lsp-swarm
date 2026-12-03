import datetime
from pathlib import Path
import unittest

import yaml

from scripts.ci import ripr_liveness as reporter
from scripts.ci import ripr_native_liveness as native
from scripts.ci.test_ripr_group_result import phase_value

AT = datetime.datetime(2026, 12, 2, 20, 0, tzinfo=datetime.timezone.utc)
G = "a" * 40


def subject():
    return dict(id=27, run_attempt=2, head_sha=G, status="in_progress", conclusion=None,
                event="merge_group", head_branch="gh-readonly-queue/main/pr-17", pull_requests=[],
                created_at="2026-12-02T19:00:00Z", updated_at="2026-12-02T19:55:00Z")


def job(name, status="in_progress", result=None):
    return dict(id=1, name=name, status=status, conclusion=result, run_id=27, run_attempt=2,
                head_sha=G, steps=[dict(name=name + " step", status=status)])


class NativeRIPRLiveness(unittest.TestCase):
    def exercise(self, jobs, overrides=None, subject_changes=None, transform=None, observed=False):
        runs = subject()
        runs.update(subject_changes or {})
        jobs = [dict(j, id=i+1) for i,j in enumerate(jobs)]
        if overrides:
            jobs[-1].update(overrides)
        page = [dict(total_count=len(jobs), jobs=jobs)]
        def read(endpoint, paginate):
            self.assertTrue(paginate)
            self.assertEqual(endpoint, "repos/org/repo/actions/runs/27/attempts/2/jobs?per_page=100")
            return page if transform is None else transform(page)
        native.snapshot("org/repo", runs, AT, reporter.retains_posted_memory, read, observed=observed)
        return runs, reporter.classify_run(runs, [runs], 60, 10)[0]

    def test_reporter_tracks_the_actual_group_caller_and_callee_jobs(self):
        workflows = Path(__file__).resolve().parents[2] / ".github/workflows"
        group = yaml.safe_load((workflows / native.NATIVE).read_text())
        ripr = yaml.safe_load((workflows / "ripr.yml").read_text())
        self.assertEqual({j["name"] for j in group["jobs"].values()
                          if j.get("uses") == "./.github/workflows/ripr.yml"}, native.CALLS)
        # Actions exposes the evaluated display names in its attempt-scoped Jobs API.
        # Keep the full roster comparison, including cardinality, for both group calls.
        repo = "EffortlessMetrics/perl-lsp-swarm"
        ref = "refs/heads/gh-readonly-queue/main/pr-17"
        github = {"event_name": "merge_group", "repository": repo, "ref": ref,
                  "workflow_ref": f"{repo}/.github/workflows/ci-group.yml@{ref}",
                  "event": {"action": "checks_requested", "merge_group": {"base_ref": "refs/heads/main",
                            "base_sha": "b" * 40, "head_ref": ref, "head_sha": G}}, "sha": G}
        for proof_pass in ("primary", "recovery"):
            context = dict(github=github, inputs={"proof_pass": proof_pass})
            router = ripr["jobs"]["route-ripr"]["if"]
            self.assertTrue(phase_value(router, **context))
            self.assertFalse(phase_value(router, **{**context, "github": {**github, "workflow_ref": "wrong-caller"}}))
            names = {key: phase_value(j["name"], **context) if j["name"].startswith("${{") else j["name"]
                     for key, j in ripr["jobs"].items()}
            self.assertCountEqual(names.values(), native.LEAVES)
            self.assertEqual(names["ripr"], native.TERMINAL)
        self.assertEqual(group["jobs"]["ripr-group-result"]["name"], native.TERMINAL)
        self.assertEqual(set(group.get("on", group.get(True))), {"merge_group"})

    def test_only_native_lane_heartbeat_including_recovery(self):
        for call in sorted(native.CALLS):
            leaf = call + " / ripr+ on GitHub Hosted"
            run, verdict = self.exercise([job("Cargo build"), job(leaf)])
            self.assertEqual(verdict, reporter.ALIVE)
            self.assertEqual(run["progress"]["in_progress_steps"], [leaf + " step"])

    def test_unrelated_work_cannot_supply_a_positive(self):
        guard = job("Draft PR guard", "completed", "success")
        run, verdict = self.exercise([guard, job("Cargo build")])
        self.assertEqual(verdict, reporter.INFRA_NO_PROOF)
        run, _ = self.exercise([job("Draft PR guard"), job("Cargo build")])
        self.assertIn("prerequisite", run["native_observation_error"])

    def test_terminal_ripr_beats_other_active_work(self):
        for result in ("failure", "success"):
            run, verdict = self.exercise([job(native.TERMINAL, "completed", result), job("Cargo build")])
            self.assertEqual((run["status"], run["conclusion"]), ("completed", result))
            self.assertNotEqual(verdict, reporter.ALIVE)

    def test_completed_unrelated_job_does_not_resolve_an_existing_stall(self):
        run, _ = self.exercise([job("Cargo build", "completed", "success")], observed=True,
                               subject_changes=dict(status="completed", conclusion="success"))
        report = reporter.classify_snapshot(dict(as_of=AT.isoformat(), runs=[run]))
        self.assertEqual(report["resolutions"], [])
        self.assertEqual(report["unclassifiable"][0]["reason"], "terminal native RIPR job unavailable")

    def test_parent_cancelled_without_scheduling_the_nested_jobs(self):
        run, verdict = self.exercise([job("Cargo build"), job("RIPR proof / Route ripr runner","completed","skipped")],
                                     subject_changes=dict(status="completed",conclusion="cancelled"))
        self.assertEqual(verdict, reporter.CANCELLED_BEFORE_SCHEDULING)
        self.assertEqual(run["job_count"], 0)

    def test_wrong_attempt_subject_or_incomplete_pages_cannot_retract_an_alarm(self):
        leaf = job("RIPR proof / ripr+ on GitHub Hosted")
        for change in (dict(run_attempt=1), dict(run_id=99), dict(head_sha="b"*40)):
            run,_ = self.exercise([leaf],change)
            self.assertIn("native_observation_error", run)
        for transform in (lambda p: [], lambda p: p*2, lambda p: [dict(p[0], total_count=120)]):
            run,_ = self.exercise([leaf],transform=transform)
            self.assertIn("native_observation_error",run)
        for jobs in ([leaf, leaf], [job("RIPR proof / mystery")]):
            run,_ = self.exercise(jobs)
            self.assertIn("native_observation_error",run)

    def test_runs_listing_checks_workflow_event_and_pages(self):
        data = dict(subject(), path=".github/workflows/ci-group.yml", head_repository={"full_name":"org/repo"})
        for field, bad in (("path",".github/workflows/ci.yml"), ("event","pull_request")):
            with self.assertRaises(ValueError):
                native.native_runs("org/repo", lambda path: {"workflow_runs":[dict(data, **{field:bad})]})
        calls = []
        def read(path):
            calls.append(path)
            rows = range(100) if len(calls) == 1 else [99, 100]
            return {"workflow_runs":[dict(data, id=i) for i in rows]}
        found = native.native_runs("org/repo", read)
        self.assertEqual(len(found), 101)
        self.assertTrue(all("event=merge_group" in path for path in calls))
        self.assertTrue(calls[-1].endswith("page=2"))
