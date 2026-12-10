"""Counterexamples for native producer attribution. No GitHub or filesystem writes."""
import copy
from pathlib import Path
import sys
import unittest
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent))
import observe_native_shard_producer as observer
from verify_native_shard_handoff import REPOSITORY, REPOSITORY_ID, WORKFLOW, WORKFLOW_ID, SHARDS


class ProducerTests(unittest.TestCase):
    def setUp(self):
        sha = "d" * 40
        self.args = SimpleNamespace(subject=sha, run_id=101, push_run_id=102, attempt=2)
        repo = dict(id=REPOSITORY_ID, full_name=REPOSITORY)
        branch = "gh-readonly-queue/main/pr-42-" + "e" * 40
        t = [f"2026-12-10T00:00:0{i}Z" for i in range(8)]
        run = dict(id=101, event="merge_group", run_attempt=2, workflow_id=WORKFLOW_ID, path=WORKFLOW,
                   repository=repo, head_repository=repo, updated_at=t[4], check_suite_id=123, status="completed",
                   conclusion="success", head_sha=sha, head_branch=branch)
        jobs = []
        artifacts = []
        self.route = "actions/runs/101"
        self.pages = {}
        self.pages[self.route] = run
        self.pages["actions/runs/102"] = dict(run, id=102, event="push", head_branch="main", created_at=t[6])
        self.activity = observer.ACTIVITY
        self.pages[self.activity] = [dict(id=42, after=sha, before="e"*40, ref="refs/heads/main", activity_type="merge_queue_merge", timestamp=t[5])]
        self.pages[self.activity].append(dict(self.pages[self.activity][0], id=40, after="e"*40, timestamp=t[3]))
        for n, lane in enumerate(sorted(SHARDS), 1):
            job_name = f"CI Gate shard ({lane})"
            name = f"gate-receipt-{lane}-{sha}"
            digest = "9"*64
            jobs.append(dict(id=n, name=job_name, run_id=101, run_attempt=2, head_sha=sha, head_branch=branch,
                             status="completed", conclusion="success", steps=[dict(name="Upload gate receipt",
                             started_at=t[1], completed_at=t[3], status="completed", conclusion="success")]))
            artifacts.append(dict(id=n, name=name, size_in_bytes=4, digest="sha256:"+digest,
                                  created_at=t[2], updated_at=t[2]))
            self.pages[f"check-runs/{n}"] = dict(id=n, name=job_name, head_sha=sha, status="completed",
                conclusion="success", app=dict(id=15368, slug="github-actions"), check_suite=dict(id=123),
                details_url=f"https://github.com/{REPOSITORY}/actions/runs/101/job/{n}")
            self.pages[f"actions/jobs/{n}/logs"] = "\n".join(t[2]+" "+msg for msg in [
                f"Uploading artifact: {name}.zip", f"SHA256 digest of uploaded artifact is {digest}",
                f"Artifact {name} has been successfully uploaded! Final size is 4 bytes. Artifact ID is {n}",
                f"Artifact download URL: https://github.com/{REPOSITORY}/actions/runs/101/artifacts/{n}"])
        self.jobs = self.route + "/attempts/2/jobs?per_page=100&page=1"
        self.artifacts = self.route + "/artifacts?per_page=100&page=1"
        self.pages[self.jobs] = dict(total_count=8, jobs=jobs)
        self.pages[self.artifacts] = dict(total_count=8, artifacts=artifacts)

    def collect(self, pages):
        return observer.collect(self.args, lambda path, **kwargs: (pages[path], "") if kwargs.get("activity_page") else pages[path])

    def test_complete(self):
        self.assertEqual(len(self.collect(self.pages)["jobs"]), 8)

    def test_failed_or_ambiguous_producer(self):
        for path, value in [
            (("actions/runs/102", "event"), "pull_request"), (("actions/runs/102", "id"), 103),
            (("actions/runs/102", "created_at"), "2025-01-01T00:00:00Z"),
            (("actions/runs/102", "head_sha"), "a"*40), ((self.route,"run_attempt"), 1),
            ((self.activity,), []), ((self.activity,0,"activity_type"), "push"),
            ((self.jobs, "total_count"), 9), ((self.artifacts,"total_count"),9),
            ((self.jobs,"jobs",0,"steps"), []), ((self.jobs,"jobs",0,"steps",0,"conclusion"), "failure"),
            ((self.artifacts,"artifacts",0,"created_at"), "2020-01-01T00:00:00Z"),
            (("check-runs/1","app","id"), 999), (("check-runs/1","check_suite","id"),999),
            (("check-runs/1","details_url"),"wrong"), (("check-runs/1","conclusion"),"cancelled"),
            ((self.jobs,"jobs",0,"run_attempt"),1), ((self.jobs,"jobs",0,"conclusion"),"skipped"),
            ((self.artifacts,"artifacts",0,"digest"),"sha256:"+"0"*64),
            ((self.artifacts,"artifacts",0,"size_in_bytes"),9), ((self.artifacts,"artifacts",0,"id"),999),
            (("actions/jobs/1/logs",),self.pages["actions/jobs/2/logs"]),
            (("actions/jobs/1/logs",),"\n".join(reversed(self.pages["actions/jobs/1/logs"].splitlines()))),
            (("actions/jobs/1/logs",),self.pages["actions/jobs/1/logs"]+"\n"+self.pages["actions/jobs/1/logs"]),
        ]:
            with self.subTest(path=path):
                pages = copy.deepcopy(self.pages)
                target = pages
                for key in path[:-1]:
                    target = target[key]
                target[path[-1]] = value
                with self.assertRaises(ValueError):
                    self.collect(pages)

    def test_activity_cursor_window(self):
        from datetime import datetime
        match, older = self.pages[self.activity]
        start = datetime.fromisoformat(self.pages[self.route]["updated_at"])
        end = datetime.fromisoformat(self.pages["actions/runs/102"]["created_at"])
        # A match at the lower bound may tie entries on the next page.
        match = dict(match, timestamp=start.isoformat())
        first = [match] + [dict(match, id=100+i, after="b"*40) for i in range(99)]
        base_url = "https://api.github.com/repositories/1244101844/" + self.activity
        link = f'<{base_url}&after=opaque%2Bcursor>; rel="next"'
        def scan(second):
            pages = {self.activity: (first, link), self.activity + "&after=opaque%2Bcursor": second}
            return observer.landing_activity(lambda path, **kw: pages[path], self.args.subject, start, end)
        self.assertEqual(scan(([older], "")), match)
        for second, reason in [
            (([dict(match, id=234), older], ""), "ambiguous"),
            (([], ""), "missing activity page"),
            (([dict(match, id=234, after="c"*40)], ""), "lower boundary"),
            (([dict(match, id=234, after="c"*40)], link), "repeated activity cursor"),
            (([dict(match, id=234, after="c"*40)], link.replace("desc", "asc")), "changed activity cursor scope"),
            (([first[-1], older], ""), "repeated activity id"),
            (([older, dict(match, id=234)], ""), "unordered"),
        ]:
            with self.subTest(reason=reason), self.assertRaisesRegex(ValueError, reason):
                scan(second)
        def no_boundary(path, **kwargs):
            index = int(path.split("after=")[-1]) if "&after=" in path else 0
            return [dict(match, id=400+index, after=self.args.subject if index == 0 else "b"*40)], (
                f'<{base_url}&after={index+1}>; rel="next"')
        with self.assertRaisesRegex(ValueError, "pagination limit"):
            observer.landing_activity(no_boundary, self.args.subject, start, end)

    def test_rerun_during_collection(self):
        def fetch(path, **kwargs):
            result = self.pages[path]
            if path == self.route:
                self.pages[path] = dict(result, run_attempt=3)
            return (result, "") if kwargs.get("activity_page") else result
        with self.assertRaisesRegex(ValueError, "run_attempt"):
            observer.collect(self.args, fetch)

    def test_multiple_pages(self):
        pages = [{"total_count":101,"jobs":list(range(100))}, {"total_count":101,"jobs":[100]}]
        self.assertEqual(len(observer.records(lambda route: pages.pop(0), "jobs", "jobs")),101)
