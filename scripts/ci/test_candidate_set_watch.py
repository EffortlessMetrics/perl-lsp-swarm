import copy
import datetime
import subprocess
import unittest
from scripts.ci.candidate_set_watch import observe


class Observations(unittest.TestCase):
    def setUp(self):
        self.now = datetime.datetime(2026, 12, 1, tzinfo=datetime.timezone.utc)
        self.record = dict(state="closed", observed_at=self.now.isoformat(), head_sha="a"*40, base_ref="main")
        self.claim = dict(issue=1, candidates=[dict(pr=3, observation=self.record)], observed=[dict(pr=4)])
        self.policy = dict(schema_version=2, repository="a/b", claim=[self.claim])
        self.live = dict(state="closed", merged=False, head=dict(sha="a"*40), base=dict(ref="main"))
        self.refs = [4]
        self.calls = []

    def api(self, endpoint, *, pages=False):
        self.calls.append(endpoint)
        if endpoint == "repos/a/b/pulls/3" and not pages:
            return self.live
        if endpoint != "repos/a/b/issues/1/timeline?per_page=100" or not pages:
            self.fail(endpoint)
        return [[], [dict(source=dict(issue=dict(state="open", number=n, pull_request={},
                    repository_url="https://api.github.com/repos/a/b"))) for n in self.refs]]

    def check(self):
        return observe(self.policy, "a/b", self.now, self.api)

    def test_closed_and_merged_history_does_not_expire_and_reads_shared_pr_once(self):
        self.record["observed_at"] = "2020-01-01T00:00:00Z"
        self.policy["claim"].append(copy.deepcopy(self.claim))
        self.assertEqual(self.check(), [])
        self.assertEqual(len(self.calls), 2)
        self.live["merged"] = True
        self.assertTrue(self.check())
        self.record["state"] = "merged"
        self.policy["claim"].pop()
        self.assertEqual(self.check(), [])

    def test_new_reference_and_reopen(self):
        self.refs.append(7)
        self.assertIn("unassigned open cross-reference #7", self.check()[0])
        self.refs = [3, 4]
        self.live["state"] = "open"
        self.assertTrue(self.check())
        self.record["state"] = "open"
        self.assertEqual(self.check(), [])
        self.refs.remove(3)
        self.assertTrue(self.check())

    def test_head_base_age_and_future(self):
        self.record["state"] = self.live["state"] = "open"
        self.refs.append(3)
        for field, value in (("head_sha", "b"*40), ("base_ref", "next"),
                             ("observed_at", "2026-10-01T00:00:00Z"),
                             ("observed_at", "2026-12-02T00:00:00Z")):
            with self.subTest(field=field, value=value):
                previous = self.record[field]
                self.record[field] = value
                self.assertTrue(self.check())
                self.record[field] = previous

    def test_missing_or_unreadable_input(self):
        with self.assertRaises(ValueError):
            observe(self.policy, "wrong/repo", self.now, self.api)
        with self.assertRaises(ValueError):
            observe(self.policy, "a/b", self.now, lambda *args, **kwargs: [])
        def unavailable(*args, **kwargs):
            raise subprocess.CalledProcessError(1, "gh")
        with self.assertRaises(subprocess.CalledProcessError):
            observe(self.policy, "a/b", self.now, unavailable)
        del self.live["merged"]
        with self.assertRaises(KeyError):
            self.check()


if __name__ == "__main__":
    unittest.main()
