"""Read the actual protected Ready publisher/reader with controlled native evidence."""
import unittest
from copy import deepcopy

from scripts.ci import group_member_eligibility as member
from scripts.ci import test_queue_eligibility as receipts


class MemberEligibility(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        receipts.Eligibility.setUpClass()
        cls.addClassCleanup(receipts.Eligibility.doClassCleanups)

    def setUp(self):
        self.f = receipts.Eligibility("test_exact_completed_receipt")
        self.f.setUp()
        self.w = self.f.publish()

    def verify(self):
        return member.verify_member(self.f.a, self.f.root, 7, self.f.b, self.f.h)

    def newer(self, name, conclusion):
        f = self.f
        run = {**deepcopy(f.a.run), "id": 42, "run_number": 52, "check_suite_id": 94, "conclusion": conclusion}
        job = {**deepcopy(f.a.job), "id": 778, "run_id": 42, "name": name, "conclusion": conclusion,
               "check_run_url": f"https://api.github.com{member.ready.PREFIX}/check-runs/804"}
        f.a.rows["/check-runs/804"] = {**deepcopy(f.a.check), "id": 804, "name": name, "conclusion": conclusion,
                                       "check_suite": {"id": 94},
                                       "details_url": f"https://github.com/{member.ready.REPO}/actions/runs/42/job/778"}
        f.a.rows[f.url] = {"workflow_runs": [f.a.run, run], "total_count": 2}
        f.a.rows["/actions/runs/42/attempts/1/jobs?per_page=100&page=1"] = {"jobs": [job], "total_count": 1}
        return run

    def test_current_ui_entry_needs_only_protected_ready_evidence(self):
        self.f.events.append({"event": "added_to_merge_queue"})
        self.assertEqual(self.verify(), self.w)
        self.assertEqual((self.w["ready_run_id"], self.w["ready_check_id"], self.w["pr_node_id"]), (41, 803, "PR_fixture"))

    def test_inactive_later_label_and_separate_pr_are_distinct(self):
        r = self.newer(member.ready.INACTIVE, "skipped")
        self.assertEqual(self.verify(), self.w)
        r["pull_requests"][0]["number"] = 8
        del self.f.a.rows["/actions/runs/42/attempts/1/jobs?per_page=100&page=1"]
        self.assertEqual(self.verify(), self.w)

    def test_failed_cancelled_queued_or_unknown_newer_receipt_blocks_old_green(self):
        for name, conclusion, status in [(member.ready.CHECK, "failure", "completed"),
                                         (member.ready.CHECK, "cancelled", "completed"),
                                         (member.ready.CHECK, None, "queued"), ("unknown", "skipped", "completed")]:
            with self.subTest(name=name, conclusion=conclusion):
                r = self.newer(name, conclusion)
                r["status"] = status
                message = ("lifecycle" if conclusion in {"failure", "cancelled"}
                           else "not settled" if status == "queued" else "unexpected Ready")
                with self.assertRaisesRegex(ValueError, message):
                    self.verify()

    def test_lookup_budget_cannot_fall_back_to_older_success(self):
        f = self.f
        catalog = f.a.rows[f.url]
        for n in range(member.MAX_JOB_LOOKUPS):
            rid = 50 + n
            run = {**f.a.run, "id": rid, "run_number": 100 + n}
            job = {**f.a.job, "id": 900 + n, "run_id": rid, "name": member.ready.INACTIVE, "conclusion": "skipped"}
            catalog["workflow_runs"].append(run)
            catalog["total_count"] += 1
            f.a.rows[f"/actions/runs/{rid}/attempts/1/jobs?per_page=100&page=1"] = {"jobs": [job], "total_count": 1}
        with self.assertRaisesRegex(ValueError, "no Ready receipt in bounded"):
            self.verify()

    def test_same_head_label_review_and_mergeability_are_rechecked(self):
        for what in ("label", "review", "mergeable", "head", "base", "receipt", "PR proof"):
            with self.subTest(what=what):
                self.f.setUp()
                self.f.publish()
                if what == "label":
                    self.f.a.pr["labels"] = []
                elif what == "review":
                    self.f.a.rows["/pulls/7/reviews"][0]["body"] += "\nEdited after acceptance."
                elif what == "mergeable":
                    self.f.a.pr["mergeable"] = None
                elif what == "head":
                    self.f.a.pr["head"]["sha"] = self.f.b
                elif what == "base":
                    self.f.a.rows["/git/ref/heads/main"]["object"]["sha"] = self.f.h
                elif what == "receipt":
                    self.f.a.job["steps"][-2]["conclusion"] = "skipped"
                else:
                    self.f.a.rows["/git/ref/pull%2F7%2Fmerge"]["object"]["sha"] = self.f.b
                with self.assertRaises(ValueError):
                    self.verify()

    def test_absent_or_ambiguous_run_history_refuses(self):
        r = self.newer(member.ready.INACTIVE, "skipped")
        r["run_number"] = self.f.a.run["run_number"]
        with self.assertRaisesRegex(ValueError, "duplicate"):
            self.verify()
        self.f.a.rows[self.f.url] = {"workflow_runs": [], "total_count": 0}
        with self.assertRaisesRegex(ValueError, "no Ready receipt"):
            self.verify()
