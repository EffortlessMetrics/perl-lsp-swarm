"""Exercise native membership, the actual Ready reader, and both group terminals."""
import copy
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

import yaml

from scripts.ci import native_group_members as membership
from scripts.ci import verify_group_eligibility as enforce
from scripts.ci import test_native_group_members as native
from scripts.ci import test_queue_eligibility as ready

ROOT = Path(__file__).resolve().parents[2]
PATH = ".github/workflows/ci-group.yml"


class Joined(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # Include the actual isolated-mode CLI and imports in the protected
        # fixture commit so the workflow command runs from the exact B checkout.
        extra = tuple("scripts/ci/" + name + ".py" for name in
                      ("native_group_members", "group_member_eligibility", "verify_group_eligibility"))
        with mock.patch.object(ready.q, "GENERATION", (*ready.q.GENERATION, *extra)):
            ready.Eligibility.setUpClass()
        cls.addClassCleanup(ready.Eligibility.doClassCleanups)

    def setUp(self):
        self.f = ready.Eligibility("test_exact_completed_receipt")
        self.f.setUp()
        f = self.f
        f.a.rows[""]["node_id"] = membership.NODE
        f.a.event["repository"]["node_id"] = membership.NODE
        def git(*args):
            return subprocess.check_output(["git", "-C", str(f.root), *args], text=True).strip()
        tree = git("rev-parse", f.p + "^{tree}")
        group = git("commit-tree", tree, "-p", f.b, "-m", "controlled squash group")
        self.provider = native.Fixture(base=f.b, head=f.h, group=group, preview=f.p,
                                       number=7, pr_id="PR_fixture", run_id=53)
        n = self.provider
        pr_path = membership.PREFIX + "/pulls/7"
        # Both disjoint API readers see one repository, one PR, and the same
        # immutable Git commits. Provider responses for overlapping URLs are joined.
        f.a.pr.update(n.rows[pr_path])
        f.a.pr["base"]["repo"]["node_id"] = membership.NODE
        f.a.rows[pr_path[len(membership.PREFIX):]] = f.a.pr
        for sha in (f.p, group):
            n.rows[membership.PREFIX + "/git/commits/" + sha]["tree"] = {"sha": tree}
        for path, row in n.rows.items():
            short = path.removeprefix(membership.PREFIX)
            if short == "/pulls/7":
                continue
            if short in f.a.rows:
                row = {**f.a.rows[short], **row}
            f.a.rows[short] = row
        f.a.queue = n.queue
        self.w = f.publish()
        f.a.check.update(started_at="2026-12-01T12:00:05Z", completed_at="2026-12-01T12:01:00Z")
        self.changes = dict(totalCount=6, filteredCount=0, pageCount=0, nodes=[], pageInfo={"hasNextPage": False})
        self.review_decision = None
        def history(number, since):
            self.assertEqual((number, since), (7, f.a.check["started_at"]))
            return {"id": membership.NODE, "pullRequest": {"id": "PR_fixture", "number": 7, "baseRefName": "main",
                    "headRefOid": f.h, "reviewDecision": self.review_decision, "timelineItems": copy.deepcopy(self.changes)}}
        f.a.ref_history = history
        self.group = enforce.verify

    def current(self):
        return self.group(self.f.a, self.f.root, self.provider.event, self.provider.env)

    def test_ui_or_controller_entry_gets_the_same_native_proof(self):
        self.f.events.append({"event": "added_to_merge_queue"})
        out = self.current()
        self.assertEqual(out["members"], 1)
        self.assertRegex(out["receipt"], r"^[a-f0-9]{64}$")
        self.assertEqual(out["subject"], ":".join((self.f.b, self.provider.env["GITHUB_SHA"], "53", "1")))

    def test_ui_entry_without_an_eligible_member_fails_before_output(self):
        for field in ("label", "review", "head", "base", "skipped", "missing"):
            with self.subTest(field=field):
                f = self.f
                if field == "label":
                    obj, key, value = f.a.pr, "labels", []
                elif field == "review":
                    obj, key, value = f.a.rows["/pulls/7/reviews"][0], "state", "DISMISSED"
                elif field in ("head", "base"):
                    obj, key, value = f.a.pr[field], "sha", "0" * 40
                elif field == "skipped":
                    obj, key, value = f.a.job["steps"][-2], "conclusion", "skipped"
                else:
                    obj, key, value = f.a.job, "steps", []
                with mock.patch.dict(obj, {key: value}), self.assertRaises((ValueError, RuntimeError)):
                    self.current()

    def test_workflow_cli_reads_provider_and_emits_only_complete_subjects(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            gh = directory / "gh"
            gh.write_text("""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
fixture = json.loads(Path(os.environ["NATIVE_TEST_PROVIDER"]).read_text())
with open(os.environ["NATIVE_TEST_CALLS"],"a") as log:
    print("graphql" if "graphql" in args else args[-1], file=log)
if "graphql" in args:
    if "--input" in args:
        request = json.load(sys.stdin)
        if request["query"].startswith("query NativeQueueGroup"):
            value = fixture["queue"]
        elif request["query"].startswith("query GroupMemberRefHistory"):
            value = fixture["history"]
        else:
            raise ValueError("Unexpected GraphQL operation")
    else:
        assert any("reviewThreads(" in a for a in args)
        value = {"pullRequest":{"reviewThreads":{"nodes":[{"isResolved":True}],
                                      "pageInfo":{"hasNextPage":False,"endCursor":None}}}}
    value = {"data":{"repository":value}}
else:
    assert args[:5] == ["api","--hostname","github.com","--method","GET"]
    value = fixture["rows"][args[-1]]
print(json.dumps(value))
""")
            gh.chmod(0o755)
            payload = directory / "event"
            payload.write_text(json.dumps(self.provider.event))
            record = directory / "provider"
            out = directory / "output"
            calls = directory / "calls"
            env = {**os.environ, **self.provider.env, "PATH":str(directory)+os.pathsep+os.environ["PATH"],
                   "GIT_ALLOW_PROTOCOL":"file", "GITHUB_EVENT_PATH": str(payload), "GITHUB_OUTPUT": str(out),
                   "NATIVE_TEST_PROVIDER":str(record), "NATIVE_TEST_CALLS":str(calls)}
            def routes():
                # Model the actual gh endpoints exactly, including list pagination.
                # An undocumented URL cannot borrow another route's response.
                rows = {}
                for short, data in self.f.a.rows.items():
                    if short in {"/pulls/7/reviews", "/issues/7/events"}:
                        short += "?per_page=100&page=1"
                    rows[membership.PREFIX + short] = data
                return rows

            # Exercise the protected issuer through its own actual subprocess API,
            # before the publisher job transitions to the completed group evidence.
            a = self.f.a
            active = {"status": "in_progress", "conclusion": None}
            with mock.patch.dict(a.run, active), mock.patch.dict(a.job, active), mock.patch.dict(a.check, active):
                payload.write_text(json.dumps(a.event))
                args = ["python3", "-IB", "scripts/ci/ready_admission_result.py"]
                ready_env = {**env, **a.env}
                for root_available in (True, False):
                    rows = routes()
                    if not root_available:
                        del rows[membership.PREFIX]
                    record.write_text(json.dumps({"rows": rows}))
                    out.write_text("")
                    calls.write_text("")
                    result = subprocess.run(args, cwd=self.f.root, env=ready_env, capture_output=True, text=True)
                    self.assertEqual(result.returncode == 0, root_available, result.stderr)
                    if root_available:
                        paths = calls.read_text().splitlines()
                        self.assertLessEqual(len(paths), 100, paths)
                        self.assertFalse(any("workflows/ci.yml" in path or "event=pull_request_target" in path for path in paths))
                        expected = f"{membership.PREFIX}/actions/workflows/71/runs?event=pull_request&head_sha={self.f.h}&per_page=100&page=1"
                        self.assertEqual({path for path in paths if "event=pull_request&" in path}, {expected})
                        self.assertIn("eligibility_digest=" + self.w["receipt_sha256"], out.read_text().splitlines())
                    else:
                        self.assertEqual(out.read_text(), "")
            payload.write_text(json.dumps(self.provider.event))
            for withdrawn in (False, True):
                if withdrawn:
                    self.f.a.pr["labels"] = []
                record.write_text(json.dumps({"rows":routes(), "queue":self.provider.queue(),
                    "history":self.f.a.ref_history(7,self.f.a.check["started_at"])}))
                out.write_text("")
                args = ["python3","-IB","scripts/ci/verify_group_eligibility.py"]
                result = subprocess.run(args, cwd=self.f.root, env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, not withdrawn, result.stderr)
                if withdrawn:
                    self.assertEqual(out.read_text(), "")
                else:
                    self.assertIn("subject=" + self.current()["subject"], out.read_text().splitlines())

    def test_same_tree_late_approval_or_rewound_head_cannot_be_attributed_to_entry(self):
        for completed in ("2026-12-01T12:02:00Z", "2026-12-01T12:02:01Z"):
            with mock.patch.dict(self.f.a.check, completed_at=completed), self.assertRaisesRegex(ValueError, "precede"):
                self.current()
        for change in ({"filteredCount":1, "pageCount":1, "nodes":[{"__typename":"HeadRefForcePushedEvent"}]},
                       {"filteredCount":1}, {"pageCount":False},
                       {"pageInfo":{"hasNextPage":True}}):
            with mock.patch.dict(self.changes, change), self.assertRaisesRegex(ValueError, "history"):
                self.current()

    def test_changed_native_review_decision_and_late_label_withdrawal_fail(self):
        for decision in ("CHANGES_REQUESTED", "REVIEW_REQUIRED"):
            self.review_decision = decision
            with self.assertRaises(ValueError):
                self.current()
        self.review_decision = "APPROVED"
        original = self.f.a.ref_history
        def late_withdrawal(*args):
            self.f.a.pr["labels"] = []
            return original(*args)
        with mock.patch.object(self.f.a, "ref_history", side_effect=late_withdrawal), self.assertRaises(ValueError):
            self.current()

    def test_receipt_for_another_preview_cannot_qualify_this_group(self):
        for mismatch in ({"preview": "7"*40}, {"schema":"native-enqueue-eligibility.v1"},
                         {"phase":"ready_admission"}, {"phase":"merge_group"}):
            with self.subTest(mismatch=mismatch), mock.patch.object(enforce, "verify_member",
                    return_value={**self.w, **mismatch}), self.assertRaisesRegex(ValueError, "disagree"):
                self.current()

    def test_replaced_entry_during_eligibility_check_fails_even_on_same_head(self):
        provider = self.provider
        observations = 0
        def queue():
            nonlocal observations
            observations += 1
            result = copy.deepcopy(provider.queue())
            if observations == 2:
                row = result["mergeQueue"]["entries"]["nodes"][0]
                row["id"] = row["pullRequest"]["mergeQueueEntry"]["id"] = "MQE_replacement"
            return result
        with mock.patch.object(self.f.a, "queue", side_effect=queue), self.assertRaisesRegex(ValueError, "changed"):
            self.current()
        self.assertEqual(observations, 2)


class Workflow(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.file = yaml.safe_load((ROOT / PATH).read_text())
        cls.job = cls.file["jobs"]["integration-required"]
        cls.steps = {s["id"]: s for s in cls.job["steps"]}
        cls.s = "a" * 40 + ":" + "b" * 40 + ":53:1"

    def test_protected_generation_and_group_only_read_capabilities(self):
        self.assertEqual(self.file[True], {"merge_group": {"types": ["checks_requested"]}})
        self.assertEqual(self.job["name"], "Compile All Targets (bit-rot guard)")
        self.assertIn("ripr-group-result", self.job["needs"])
        self.assertIn("workflow-security-group", self.job["needs"])
        scanner = self.file["jobs"]["workflow-security-group"]
        self.assertEqual(scanner["uses"], "./.github/workflows/workflow-security-group.yml")
        self.assertEqual(scanner["permissions"], {"contents": "read"})
        fields = self.steps["joined"]["env"]
        self.assertEqual(fields["SECURITY_RESULT"], "${{ needs.workflow-security-group.result }}")
        self.assertEqual(fields["SECURITY_SUBJECT"], "${{ needs.workflow-security-group.outputs.subject }}")
        self.assertEqual(set(self.job["permissions"].values()), {"read"})
        self.assertEqual(self.job["outputs"]["subject"], "${{ steps.joined.outputs.subject }}")
        self.assertEqual(self.steps["source"]["with"]["ref"], "${{ steps.authority.outputs.base }}")
        self.assertFalse(self.steps["source"]["with"]["persist-credentials"])
        self.assertEqual(self.steps["eligibility"]["working-directory"], self.steps["source"]["with"]["path"])
        self.assertEqual(self.steps["eligibility"]["run"], "python3 -IB scripts/ci/verify_group_eligibility.py")
        self.assertEqual(self.steps["joined"]["if"], "always()")
        # Exercise the actual source-authentication action with provider-shaped
        # responses. Node does not contact GitHub in this test.
        js = """
const [script,mode] = JSON.parse(require('fs').readFileSync(0,'utf8'));
const b='a'.repeat(40),g='b'.repeat(40),ref='refs/heads/gh-readonly-queue/main/pr-7',p='.github/workflows/ci-group.yml';
const context={repo:{owner:'EffortlessMetrics',repo:'perl-lsp-swarm'},eventName:'merge_group',sha:g,ref,
 payload:{repository:{id:1244101844},action:'checks_requested',merge_group:{base_ref:'refs/heads/main',
 head_sha:g,base_sha:b,head_ref:ref}}};
process.env.GITHUB_WORKFLOW_SHA=g; process.env.GITHUB_WORKFLOW_REF='EffortlessMetrics/perl-lsp-swarm/'+p+'@'+ref;
const github={rest:{repos:{getBranch:async()=>({data:{name:'main',protected:mode!=='unprotected',commit:{sha:b}}}),
 getContent:async({ref})=>({data:{type:'file',path:p,sha:mode==='changed'&&ref===g?g:b}})},
 git:{getRef:async()=>({data:{ref:'refs/heads/main',object:{type:'commit',sha:mode==='moved'?g:b}}})}}};
const core={setOutput:(k,v)=>{if(k!=='base'||v!==b)throw Error('wrong source')}};
const AsyncFunction=Object.getPrototypeOf(async function(){}).constructor;
new AsyncFunction('context','github','core',script)(context,github,core).catch(()=>{process.exitCode=1});
"""
        for mode in ("exact", "unprotected", "changed", "moved"):
            r = subprocess.run(["node", "-e", js], input=json.dumps([self.steps["authority"]["with"]["script"], mode]), text=True)
            self.assertEqual(r.returncode == 0, mode == "exact")

    def test_actual_protected_job_and_native_result_fail_closed(self):
        terminal = self.file["jobs"]["ci-result"]
        self.assertEqual(set(terminal["needs"]), {"integration-required", "ripr-group-result"})
        fields = dict(COMPILE="success", DAP="success", AUTHORITY="success", SOURCE="success", ELIGIBILITY="success",
                      PORTFOLIO_RESULT="success", SECURITY_RESULT="success", SECURITY_SUBJECT=self.s, DAP_SUBJECT=self.s, MEMBER_SUBJECT=self.s, MEMBER_COUNT="1", MEMBER_RECEIPT="f"*64)
        controls = [{}] + [{k: state} for k in ("COMPILE", "DAP", "AUTHORITY", "SOURCE", "ELIGIBILITY", "PORTFOLIO_RESULT", "SECURITY_RESULT")
                           for state in ("failure", "skipped", "cancelled")]
        controls += [{"MEMBER_SUBJECT": self.s[:-1]+"2"}, {"MEMBER_COUNT": "0"}, {"MEMBER_RECEIPT": ""}]
        controls += [{"SECURITY_SUBJECT": wrong} for wrong in ("", self.s[:-1] + "2", "c" * 40 + self.s[40:])]
        for change in controls:
            with self.subTest(change=change), tempfile.NamedTemporaryFile() as output:
                env = {**os.environ, **fields, **change, "GITHUB_OUTPUT":output.name, "GITHUB_EVENT_NAME":"merge_group", "SUBJECT":self.s}
                result = subprocess.run(["bash", "-c", self.steps["joined"]["run"]], env=env)
                ok = result.returncode == 0
                self.assertEqual(ok, not change)
                self.assertEqual(output.read().decode(), f"subject={self.s}\n" if ok else "")
                jobs = {k:{"result":"success","outputs":{"subject":self.s}} for k in terminal["needs"]}
                if not ok:
                    jobs["integration-required"] = {"result":"failure","outputs":{"subject":""}}
                result = subprocess.run(["bash","-c",terminal["steps"][-1]["run"]],
                                        env={**env, "TERMINALS":json.dumps(jobs)})
                self.assertEqual(result.returncode == 0, ok)
