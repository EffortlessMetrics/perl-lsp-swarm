"""Protected-source replay of receipt issuance, consumption, and same-H revocation."""

import copy
import hashlib
import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
import importlib.util
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]


def module(path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


q = module(ROOT / "scripts/ci/queue_eligibility.py")
label_controls = module(ROOT / "scripts/ci/test_ready_admission_result.py")


class Eligibility(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.root = Path(temp.name) / "source"; cls.root.mkdir()
        def git(*args):
            return subprocess.check_output(["git","-C",str(cls.root),*args])
        git("init","-q")
        git("config","user.name","Test");git("config","user.email","test@example.invalid")
        for path in q.GENERATION:
            dest = cls.root / path;dest.parent.mkdir(parents=True,exist_ok=True);shutil.copyfile(ROOT/path,dest)
        git("add",".");git("commit","-qm","protected source")
        cls.b = git("rev-parse","HEAD").decode().strip()
        (cls.root/"change").write_text("candidate bytes\n");git("add",".");git("commit","-qm","candidate")
        cls.h = git("rev-parse","HEAD").decode().strip()
        cls.p = git("commit-tree",git("rev-parse","HEAD^{tree}").decode().strip(),"-p",cls.b,"-p",cls.h,
                    "-m","controlled preview").decode().strip()
        sha = hashlib.sha256(git("diff","--binary","--full-index","--no-ext-diff",cls.b,cls.h,"--")).hexdigest()
        mk={"pr":7,"head":cls.h,"merge_base":cls.b,"subject_sha256":sha,"result":"REVIEW_CURRENT"}
        body="\n".join(["## Review scope","Controlled diff","## Evidence and falsifiers","Actual Git hash",
                        "## What this establishes","Bounded source proof","## Residual risk / not proved","No hosted run",
                        "## No material findings","## Substantive review result","- REVIEW_CURRENT",
                        "<!-- semantic-review:v1 "+json.dumps(mk)+" -->"])
        cls.review={"id":444,"user":{"login":"reviewer","id":200,"type":"User"},"body":body,
                    "commit_id":cls.h,"state":"COMMENTED","submitted_at":"2026-12-01T11:59:00Z"}
        git("checkout","-q","--detach",cls.b)
        cls.ready = module(cls.root / "scripts/ci/ready_admission_result.py")
        cls.pr_reader = module(cls.root / "scripts/ci/ready_pr_obligation.py")
        cls.policy = cls.ready.protected_policy(cls.root,cls.b)

    def setUp(self):
        a = label_controls.Provider(self.b,self.h,copy.deepcopy(self.review),self.p)
        self.a = a
        a.pr.update(node_id="PR_fixture",mergeable=True,title="Queue proof (#123)",user={"login":"author"})
        for login,i in (("requester",100),("reviewer",200)):
            a.rows[f"/collaborators/{login}/permission"]["user"]["id"]=i
        a.run.update(run_number=51,created_at="2026-12-01T12:00:05Z")
        self.url=f"/actions/workflows/71/runs?event=pull_request&head_sha={self.h}&per_page=100&page=1"
        a.rows[self.url]={"total_count":1,"workflow_runs":[a.run]}
        self.joburl="/actions/runs/41/attempts/1/jobs?per_page=100&page=1"
        a.rows[self.joburl]={"total_count":1,"jobs":[a.job]}
        self.events=[{"event":"labeled","label":{"name":"queue-admission"},"id":801,
                      "created_at":"2026-12-01T12:00:02Z","actor":{"id":100}}]
        a.rows["/issues/7/events"]=self.events
        a.pr["merge_commit_sha"] = self.p
        # This is a metadata-only request. No ordinary CI workflow, job or check is supplied.
        preview_tree = subprocess.check_output(["git","-C",self.root,"rev-parse",self.p+"^{tree}"],text=True).strip()
        a.rows["/git/commits/"+self.p] = {"sha":self.p,"tree":{"sha":preview_tree},
                                          "parents":[{"sha":self.b},{"sha":self.h}]}
        a.rows["/git/ref/pull%2F7%2Fmerge"] = dict(ref="refs/pull/7/merge",object=dict(type="commit",sha=self.p))
        for rev in (self.h,self.p):
            a.rows[f"/compare/{self.b}...{rev}?per_page=1&page=1"] = dict(base_commit={"sha":self.b},
                merge_base_commit={"sha":self.b},files=[dict(filename="change",status="added")])

    def publish(self):
        a=self.a
        result,accepted,rows,proof=self.ready._admit(self.policy,a,a.event,a.env,self.root,self.pr_reader.verify_metadata)
        witness=q.record_current(a,self.root,7,self.b,self.h,41,1,accepted,rows,proof)
        self.assertEqual(result["check_id"],witness["ready_check_id"])
        a.job["steps"]=[{"name":name,"status":"completed","conclusion":"success"} for name in q.STEPS]
        a.job["steps"].insert(-1,{"name":q.MARKER+witness["receipt_sha256"],"status":"completed","conclusion":"success"})
        for row in (a.run,a.job,a.check):
            row.update(status="completed",conclusion="success")
        return witness

    def current(self):
        return q.verify_current(self.a,self.root,7,self.b,self.h,41,1)

    def test_exact_completed_receipt(self):
        w=self.publish()
        self.assertEqual(w,self.current())
        self.assertEqual((w["label_event_id"],w["review_id"],w["requester_id"],w["reviewer_id"],w["phase"],
                          w["schema"],w["ready_job_id"],w["ready_check_id"]),(801,444,100,200,"ready_metadata_admission","native-enqueue-eligibility.v2",777,803))
        self.events.append(dict(event="added_to_merge_queue"))
        self.assertEqual(w,self.current())

    def test_group_rejects_substituted_caller_on_either_immutable_subject(self):
        # Use real commit/tree entries. Equal labels, step markers, and regular
        # file names cannot authorize edited bytes or a symlink on H or P.
        # The temporary index keeps the protected working tree on B.
        import os
        with tempfile.TemporaryDirectory() as td:
            env = {**os.environ, "GIT_INDEX_FILE": str(Path(td) / "index")}
            def git(*args, data=None):
                return subprocess.check_output(["git", "-C", self.root, *args], env=env,
                                               input=data, text=True).strip()
            for mode, data in (("100644", "changed caller"), ("120000", "other.yml")):
                with self.subTest(mode=mode):
                    git("read-tree", self.h)
                    blob = git("hash-object", "-w", "--stdin", data=data)
                    git("update-index", "--cacheinfo", f"{mode},{blob},{q.WORKFLOW}")
                    changed = git("commit-tree", git("write-tree"), "-p", self.b, "-m", "substitution")
                    for head, preview in ((changed, self.p), (self.h, changed)):
                        with self.assertRaisesRegex(ValueError, "untrusted admission workflow"):
                            q.check_caller(self.root, self.b, head, preview)

    def test_changed_title_function_is_not_executed(self):
        # A locally materialized immutable control, without changing fixture B.
        with tempfile.TemporaryDirectory() as work:
            candidate=Path(work)
            subprocess.run(["git","init","-q",candidate],check=True)
            path=candidate/q.TITLE_WORKFLOW
            path.parent.mkdir(parents=True)
            original=(self.root/q.TITLE_WORKFLOW).read_text()
            self.assertIn("const title = pr.title || '';",original)
            path.write_text(original.replace("const title = pr.title || '';", "return {ok:true};"))
            subprocess.run(["git","-C",work,"add","."],check=True)
            subprocess.run(["git","-C",work,"-c","user.name=Test","-c","user.email=test@example.invalid",
                            "commit","-qm","changed title validator"],check=True)
            revision=subprocess.check_output(["git","-C",work,"rev-parse","HEAD"],text=True).strip()
            with self.assertRaisesRegex(ValueError,"unreviewed title validator"):
                q.verify_title(candidate,revision,("No issue","author",False,"requester"))

    def test_title_runs_the_actual_protected_verdict_and_binds_mutable_title(self):
        for title,author,skip,actor,ok in (
                ("No issue", "author", False, "requester", False), ("Ref #0", "author", False, "requester", True),
                ("Ref #000", "author", False, "requester", True), ("v1.2.3", "author", False, "requester", True),
                ("No issue", "dependabot[bot]", False, "requester", True),
                ("No issue", "author", False, "dependabot[bot]", True), ("No issue", "author", True, "requester", True),
                ("String; process.exit(0)", "author", False, "requester", False),
                ("x#42", "author", False, "requester", False), ("Ref #42", "author", False, "requester", True)):
            with self.subTest(title=title,author=author,skip=skip,actor=actor):
                if ok:
                    q.verify_title(self.root,self.b,(title,author,skip,actor))
                else:
                    with self.assertRaisesRegex(ValueError,"title failed"):
                        q.verify_title(self.root,self.b,(title,author,skip,actor))
        self.a.pr["title"] = "No issue"
        with self.assertRaisesRegex(ValueError,"title failed"):
            self.publish()
        self.a.pr["title"] = "Original (#1)"
        self.publish()
        self.a.pr["title"] = "Edited (#2)"
        with self.assertRaisesRegex(ValueError,"receipt differs"):
            self.current()

    def test_unlabeled_or_same_H_remove_and_readd_refuses(self):
        self.publish()
        self.a.pr["labels"]=[]
        with self.assertRaisesRegex(ValueError,"Ready H/B"):self.current()
        self.a.pr["labels"]=[{"name":"queue-admission","id":55}]
        for i,name in ((802,"unlabeled"),(803,"labeled")):
            self.events.append({"event":name,"label":{"name":"queue-admission"},"id":i,
                                "created_at":f"2026-12-01T12:01:0{i-802}Z","actor":{"id":100}})
        with self.assertRaisesRegex(ValueError,"superseded"):self.current()

    def test_dismissal_reapproval_and_authority_refusal(self):
        self.publish()
        reviews=self.a.rows["/pulls/7/reviews"]
        reviews[0]["state"]="DISMISSED"
        row={**self.review,"id":445,"submitted_at":"2026-12-01T12:03:00Z"}
        reviews.append(row)
        self.events.append({"event":"review_dismissed","id":850,"created_at":"2026-12-01T12:02:00Z","actor":{"id":100}})
        with self.assertRaisesRegex(ValueError,"differs"): self.current()
        reviews[:]=[copy.deepcopy(self.review)];self.events.pop()
        for name in ("requester","reviewer"):
            permission=self.a.rows[f"/collaborators/{name}/permission"]
            permission["permission"]="read"
            with self.assertRaisesRegex(ValueError,"authority"):self.current()
            permission["permission"]="write"

    def test_missing_forged_or_skipped_receipt_and_obligation(self):
        self.publish()
        steps=self.a.job["steps"];saved=copy.deepcopy(steps)
        for remove in (q.MARKER,q.STEPS[2],q.STEPS[-1]):
            steps[:]=[s for s in saved if not s["name"].startswith(remove)]
            with self.assertRaises(ValueError):self.current()
        steps[:]=copy.deepcopy(saved);steps[-2]["conclusion"]="skipped"
        with self.assertRaisesRegex(ValueError,"missing versioned"):self.current()
        steps[:]=copy.deepcopy(saved);steps[-2]["name"]=q.MARKER+"0"*64
        with self.assertRaisesRegex(ValueError,"differs"):self.current()
        steps[:]=copy.deepcopy(saved);steps[-2]["name"]="Enqueue eligibility v1 "+saved[-2]["name"][-64:]
        with self.assertRaisesRegex(ValueError,"missing versioned"):self.current()
        steps[:]=copy.deepcopy(saved);self.a.rows["/git/commits/"+self.p]["parents"].reverse()
        with self.assertRaisesRegex(ValueError,"wrong preview"):self.current()

    def test_newer_inactive_is_distinct_from_newer_unproven_or_failed(self):
        w=self.publish()
        newer={**self.a.run,"id":42,"run_number":52}
        self.a.rows[self.url]={"total_count":2,"workflow_runs":[newer,self.a.run]}
        extra={**self.a.job,"id":888,"run_id":42,"name":q.INACTIVE,"conclusion":"skipped"}
        self.a.rows["/actions/runs/42/attempts/1/jobs?per_page=100&page=1"]={"total_count":1,"jobs":[extra]}
        self.assertEqual(w,self.current())
        extra["name"]=q.CHECK;extra["conclusion"]="failure"
        with self.assertRaisesRegex(ValueError,"newer eligible"):self.current()
        newer["status"]="queued"
        with self.assertRaisesRegex(ValueError,"not settled"):self.current()

    def test_enqueue_time_mergeability_is_strict_for_each_provider_observation(self):
        witness = self.publish()
        for value in (None, False):
            self.a.pr["mergeable"] = value
            with self.assertRaisesRegex(ValueError, "mergeable"): self.current()
        self.a.pr["mergeable"] = True
        self.assertEqual((witness["repository_node_id"],witness["pr_node_id"]),("R_fixture","PR_fixture"))
        self.assertEqual(witness,self.current())

    def test_installed_provider_paginates_reviews_and_graphql_threads(self):
        provider = self.policy.API()
        pages = ([{"id": i} for i in range(100)], [{"id": 100}])
        with mock.patch.object(provider, "get", side_effect=pages) as get:
            self.assertEqual(len(provider.pages(q.PREFIX + "/pulls/7/reviews")), 101)
        self.assertTrue(get.call_args_list[0].args[0].endswith("per_page=100&page=1"))
        self.assertTrue(get.call_args_list[1].args[0].endswith("per_page=100&page=2"))

        def page(nodes, more, cursor):
            body = {"data": {"repository": {"pullRequest": {"reviewThreads": {
                "nodes": nodes, "pageInfo": {"hasNextPage": more, "endCursor": cursor}
            }}}}}
            return subprocess.CompletedProcess([], 0, json.dumps(body))
        one = page([{"isResolved": True}] * 100, True, "next-page")
        two = page([{"isResolved": False}], False, None)
        with mock.patch.object(subprocess, "run", side_effect=[one, two]) as acquired:
            rows = provider.threads(7)
            self.assertEqual((len(rows), rows[-1]), (101, {"isResolved": False}))
            self.assertIn("cursor=next-page", acquired.call_args_list[1].args[0])
        with mock.patch.object(subprocess, "run", side_effect=[one, one]):
            with self.assertRaisesRegex(RuntimeError, "thread pagination"):
                provider.threads(7)
        partial = subprocess.CompletedProcess([], 0, '{"data":{},"errors":[{"message":"partial"}]}')
        with mock.patch.object(subprocess, "run", return_value=partial):
            with self.assertRaisesRegex(RuntimeError, "thread read error"):
                provider.threads(7)

    def test_moved_generation_or_subject_and_wrong_attempt(self):
        self.publish()
        self.a.rows["/git/ref/heads/main"]["object"]["sha"]=self.h
        with self.assertRaisesRegex(ValueError,"deployment"):self.current()
        self.a.rows["/git/ref/heads/main"]["object"]["sha"]=self.b
        for who,key,val in ((self.a.check,"head_sha",self.b),(self.a.check,"app",{"id":1}),
                            (self.a.job,"conclusion","cancelled"),(self.a.run,"run_attempt",2)):
            old=who[key];who[key]=val
            with self.assertRaises(ValueError):self.current()
            who[key]=old

if __name__ == "__main__":
    unittest.main()
