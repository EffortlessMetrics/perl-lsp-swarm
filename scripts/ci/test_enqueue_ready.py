"""Exercise the final transaction boundary with the production native adapter."""
from unittest import TestCase
from unittest.mock import patch

from scripts.ci import enqueue_ready as gate
from scripts.ci import native_queue as native
from scripts.ci import test_native_queue as wire

H = wire.HEAD
B = "1" * 40
SUBJECT = native.Subject(gate.queue_eligibility.REPO, "R_fixture", 17, H, "main")
WITNESS = dict(repository_id=gate.queue_eligibility.REPO_ID, repository_node_id="R_fixture",
               pr_node_id="PR_fixture", number=17, base=B, head=H,
               ready_run_id=101, ready_attempt=1, receipt_sha256="2"*64)


def response(**settings):
    row = wire.response(**settings)
    row["repository"]["nameWithOwner"] = SUBJECT.repository
    return row


def allowed(subject, observed):
    return subject == SUBJECT and observed["pr_id"] == "PR_fixture"


class Transaction(TestCase):
    def run_gate(self, api, proofs, auth=allowed):
        with patch.object(gate.queue_eligibility, "verify_current", side_effect=proofs) as reader:
            out = gate.enqueue_ready(native.Adapter(SUBJECT, api), None, None, B, 101, 1, authorize=auth)
        return out, reader.call_count

    def test_prior_authority_callback_alone_has_no_managed_repository_write(self):
        api = wire.Api()
        with self.assertRaisesRegex(native.Refused, "current Ready receipt"):
            native.Adapter(SUBJECT, api).enqueue(authorize=allowed)
        self.assertEqual((api.reads, api.writes), (0, []))

    def test_ack_and_fresh_custody_with_current_evidence(self):
        for decision in (None, "APPROVED"):
            rows = [response(), response(), response(entry=True)]
            for row in rows:
                wire.pr(row)["reviewDecision"] = decision
            api = wire.Api(*rows)
            out, reads = self.run_gate(api, [WITNESS, WITNESS])
            self.assertEqual(reads, 2)
            self.assertEqual(api.writes, [("PR_fixture", H)])
            self.assertEqual(out["admission_result"], "CURRENT_READY_ENQUEUE_CONFIRMED")
            self.assertEqual(out["ready_receipt_sha256"], WITNESS["receipt_sha256"])
            self.assertEqual(out["qualification_result"], "NOT_PROVEN")
            self.assertEqual(out["landing_result"], "NOT_PROVEN")

    def test_independent_authority_or_current_review_refuses_before_request(self):
        for decision, auth in (("APPROVED", None), ("APPROVED", lambda *_: 1),
                               ("CHANGES_REQUESTED", allowed), ("REVIEW_REQUIRED", allowed)):
            rows = [response(), response()]
            for row in rows:
                wire.pr(row)["reviewDecision"] = decision
            api = wire.Api(*rows)
            with self.subTest(decision=decision), self.assertRaises(native.Refused):
                self.run_gate(api, [], auth)
            self.assertEqual(api.writes, [])

    def test_disappeared_or_cross_subject_receipt_suppresses_submit(self):
        for bad in (ValueError("withdrawn"), {**WITNESS,"pr_node_id":"PR_other"},
                    {**WITNESS,"base":"9"*40}, {**WITNESS,"head":"8"*40},
                    {**WITNESS,"repository_node_id":"R_other"},{**WITNESS,"ready_attempt":2}):
            api = wire.Api(response(),response())
            with self.subTest(bad=bad), self.assertRaises((ValueError,native.Refused)):
                self.run_gate(api, [bad])
            self.assertEqual(api.writes, [])

    def test_current_custody_without_new_submission_never_grants_admission(self):
        for rows in ([response(entry=True)], [response(),response(entry=True)],
                     [response(auto=True)], [response(state="MERGED")]):
            api = wire.Api(*rows)
            out, reads = self.run_gate(api, [])
            self.assertEqual((len(api.writes), reads, out["admission_result"]), (0,0,"NOT_PROVEN"))

    def test_ambiguous_ack_readback_or_unmergeable_entry_is_not_confirmation(self):
        bad = response(entry=True)
        wire.pr(bad)["mergeQueueEntry"]["state"] = "UNMERGEABLE"
        for row, opts in ((response(entry=True), {"uncertain":True}), (response(),{"uncertain":True}),
                          (response(entry=True),{"acknowledged":"MQE_other"}),
                          (response(state="MERGED"),{}), (bad,{})):
            api = wire.Api(response(),response(),row,**opts)
            out, reads = self.run_gate(api, [WITNESS])
            self.assertEqual((reads,len(api.writes),out["admission_result"]), (1,1,"NOT_PROVEN"))
            self.assertIn("next_action", out)

    def test_post_submit_rechecks_without_hiding_entry_or_retrying(self):
        for changed in (ValueError("current source unavailable"), {**WITNESS,"receipt_sha256":"3"*64}):
            api = wire.Api(response(),response(),response(entry=True))
            adapter = native.Adapter(SUBJECT, api)
            with patch.object(gate.queue_eligibility, "verify_current", side_effect=[WITNESS,changed]):
                out = gate.enqueue_ready(adapter,None,None,B,101,1,authorize=allowed)
                with self.assertRaises(native.Refused):
                    gate.enqueue_ready(adapter,None,None,B,101,1,authorize=allowed)
            self.assertEqual(len(api.writes),1)
            self.assertEqual((out["acknowledged_entry_id"],out["entry"]["id"]),("MQE_fixture","MQE_fixture"))
            self.assertEqual(out["admission_result"],"NOT_PROVEN")
            self.assertIn("Reconcile",out["next_action"])
