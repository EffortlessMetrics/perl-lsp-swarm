"""Exercise the protected reader, conditional authority join and native request together."""
import unittest

from scripts.ci import enqueue_ready
from scripts.ci import native_queue
from scripts.ci import test_native_queue as transport_fixture
from scripts.ci import test_queue_eligibility as reader_fixture


class JoinedEnqueue(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # Use the same real Git diff/review, Ready result, earlier pull_request
        # marker and two-parent preview as the reader's standalone regression.
        reader_fixture.Eligibility.setUpClass()
        cls.addClassCleanup(reader_fixture.Eligibility.doClassCleanups)

    def setUp(self):
        self.f = reader_fixture.Eligibility("test_exact_completed_receipt")
        self.f.setUp()
        self.witness = self.f.publish()
        self.subject = native_queue.Subject(reader_fixture.q.REPO, "R_fixture", 7, self.f.h, "main")

    def transport(self, *, before_submit=None, after_submit=None):
        def response(entered):
            data = transport_fixture.response(entry=entered)
            repo = data["repository"]
            repo["nameWithOwner"] = self.subject.repository
            pr = repo["pullRequest"]
            pr["headRefOid"] = self.f.h
            pr["number"] = 7
            if entered:
                pr["mergeQueueEntry"]["pullRequest"]["headRefOid"] = self.f.h
            return data

        api = transport_fixture.Api(response(False), response(False), response(True))
        original_read = api.observe
        def observe(subject):
            if api.reads == 1 and before_submit:
                before_submit()
            if api.reads == 2 and after_submit:
                after_submit()
            return original_read(subject)
        api.observe = observe
        return native_queue.Adapter(self.subject, api), api

    def submit(self, adapter, authorize=lambda _subject, _record: True):
        return enqueue_ready.enqueue_ready(adapter,self.f.a,self.f.root,self.f.b,41,1,authorize=authorize)

    def test_real_readers_confirm_one_current_expected_head(self):
        adapter, api = self.transport()
        result = self.submit(adapter)
        self.assertEqual(result["admission_result"],"CURRENT_READY_ENQUEUE_CONFIRMED")
        self.assertEqual(result["ready_receipt_sha256"],self.witness["receipt_sha256"])
        self.assertEqual(api.writes,[("PR_fixture",self.f.h)])

    def test_before_submit_missing_mergeability_holds_without_mutation(self):
        adapter, api = self.transport(before_submit=lambda: self.f.a.pr.update(mergeable=None))
        with self.assertRaisesRegex(ValueError,"mergeable"):
            self.submit(adapter)
        self.assertFalse(api.writes)

    def test_each_revoked_or_missing_proof_refuses_before_a_native_request(self):
        for case in ("removed label", "changed review", "moved H", "moved B", "skipped record", "missing record"):
            with self.subTest(case=case):
                self.f.setUp()
                self.f.publish()
                if case == "removed label":
                    self.f.a.pr["labels"] = []
                elif case == "changed review":
                    self.f.a.rows["/pulls/7/reviews"][0]["body"] += "\nA subsequent review edit."
                elif case == "moved H":
                    self.f.a.pr["head"]["sha"] = self.f.b
                elif case == "moved B":
                    self.f.a.rows["/git/ref/heads/main"]["object"]["sha"] = self.f.h
                elif case == "skipped record":
                    self.f.a.job["steps"][-2]["conclusion"] = "skipped"
                else:
                    self.f.a.job["steps"].pop(-2)
                adapter, api = self.transport()
                with self.assertRaises((ValueError, RuntimeError)):
                    self.submit(adapter)
                self.assertEqual(api.writes, [])

    def test_independent_authority_cannot_be_substituted(self):
        adapter, api = self.transport()
        with self.assertRaisesRegex(ValueError,"authority"):
            self.submit(adapter,authorize=lambda *_: False)
        self.assertFalse(api.writes)

    def test_late_same_H_reapplication_preserves_custody_without_credit(self):
        def replace_label():
            for i, event in ((802,"unlabeled"),(803,"labeled")):
                self.f.events.append(dict(id=i,event=event,actor={"id":100},label={"name":"queue-admission"},
                                          created_at=f"2026-12-01T12:01:0{i-802}Z"))
        adapter, api = self.transport(after_submit=replace_label)
        result = self.submit(adapter)
        self.assertEqual(api.writes,[("PR_fixture",self.f.h)])
        self.assertEqual(result["status"],"QUEUE_ENTRY_OBSERVED")
        self.assertEqual(result["admission_result"],"NOT_PROVEN")
        self.assertIn("Reconcile",result["next_action"])

if __name__ == "__main__":
    unittest.main()
