"""Run the protected shadow publisher against exact provider and local Git fixtures."""
from copy import deepcopy
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from urllib.parse import urlencode
from unittest.mock import patch

import yaml
from scripts.ci import queue_phase_shadow as q

ROOT = Path(__file__).resolve().parents[2]
B = "a"*40
G = "b"*40
BRANCH = "gh-readonly-queue/main/pr-37-" + B


class Provider:
    def __init__(self):
        self.reads = {}
        self.writes = []
        self.jobs = {}
        self.runs = {}
        self.checks = {}
        self.base = {"name":"main","protected":True,"commit":{"sha":B}}
        self.ref = {"ref":"refs/heads/" + BRANCH,"object":{"type":"commit","sha":G}}
        self.reads["branches/main"] = self.base
        self.reads["git/ref/heads/" + BRANCH] = self.ref
        self.reads["git/commits/" + G] = {"sha":G, "parents":[{"sha":B}]}
        self.shadow = self.list_checks(q.NAME)
        self.reads["actions/runs/80"] = dict(event="workflow_run", path=q.PUBLISHER, head_sha=B, repository={"id":q.ID})
        for i, (filename, names) in enumerate(q.ROOTS.items(), start=1):
            path = ".github/workflows/" + filename
            self.reads["actions/workflows/" + filename] = {"id":i,"path":path,"state":"active"}
            run = dict(id=i+10, workflow_id=i, path=path, event="merge_group", head_sha=G, head_branch=BRANCH,
                       repository={"id":q.ID}, head_repository={"id":q.ID}, run_attempt=1, check_suite_id=i+20,
                       status="completed", conclusion="success")
            self.runs[filename] = run
            self.reads[f"actions/runs/{run['id']}"] = run
            self.reads[f"actions/workflows/{i}/runs?" + urlencode({"head_sha":G,"event":"merge_group","per_page":2})] = {
                "total_count":1, "workflow_runs":[run]}
            batch = []
            for j,(name,nsteps) in enumerate(names.items()):
                jid=i*100+j
                url=f"{q.SITE}/actions/runs/{run['id']}/job/{jid}"
                job = dict(name=name,id=jid,run_id=run["id"],run_attempt=1,head_sha=G,html_url=url,
                           check_run_url=f"https://api.github.com/repos/{q.REPO}/check-runs/{jid+1000}",
                           status="completed",conclusion="success",
                           steps=[dict(name=step,status="completed",conclusion="success") for step in nsteps])
                job["labels"] = ["ubuntu-24.04" if filename in ("ci.yml","merge-group-title-check.yml")
                                 or name=="ripr+ on GitHub Hosted" else "ubuntu-latest"]
                self.jobs[name] = job
                batch.append(job)
                if name in q.REQUIRED:
                    chk=self.check(name,jid+1000,url)
                    chk["check_suite"]={"id":run["check_suite_id"]}
                    self.checks[name]=chk
                    self.list_checks(name,chk)
            self.reads[f"actions/runs/{run['id']}/attempts/1/jobs?per_page=100&page=1"] = {
                "total_count":len(batch),"jobs":batch}
        self.event = dict(action="completed", repository={"id":q.ID}, workflow_run=deepcopy(self.runs["ripr.yml"]))
        self.env = dict(GITHUB_SHA=B, GITHUB_EVENT_NAME="workflow_run",GITHUB_REF="refs/heads/main",
                        GITHUB_WORKFLOW_SHA=B,GITHUB_REPOSITORY=q.REPO,GITHUB_REPOSITORY_ID=str(q.ID),
                        GITHUB_WORKFLOW_REF=q.REPO+"/"+q.PUBLISHER+"@refs/heads/main",GITHUB_RUN_ID="80")

    def list_checks(self, name, *rows):
        key=f"commits/{G}/check-runs?" + urlencode({"filter":"all","check_name":name,"per_page":100})
        self.reads[key]={"total_count":len(rows),"check_runs":list(rows)}
        return self.reads[key]

    @staticmethod
    def check(name, cid, url):
        return dict(name=name,id=cid,head_sha=G,app={"id":q.APP,"slug":"github-actions"},
                    status="completed",conclusion="success",details_url=url)

    def call(self, path, method="GET", body=None):
        if method=="GET":
            return deepcopy(self.reads[path])
        self.writes.append((method,path,body))
        if method=="PATCH":
            assert path=="check-runs/88" and body["status"]=="completed"
            assert body["conclusion"] in ("success", "failure", "action_required")
            self.shadow["check_runs"][0].update(body)
            return deepcopy(self.shadow["check_runs"][0])
        assert path=="check-runs" and method=="POST" and body["name"]==q.NAME and body["head_sha"]==G
        result=self.check(q.NAME,88,body["details_url"]) | body
        self.shadow.update(total_count=1, check_runs=[result])
        return deepcopy(result)

    def fire(self, compare=lambda b,g:None):
        return q.reconcile(self.env,self.event,self.call,compare)


class QueueShadow(unittest.TestCase):
    def test_protected_workflow_entry_and_real_check_identity(self):
        w=yaml.safe_load((ROOT/q.PUBLISHER).read_bytes())
        self.assertEqual(set(w[True]),{"workflow_run"})
        expected=[yaml.safe_load((ROOT/".github/workflows"/n).read_bytes())["name"] for n in q.ROOTS]
        self.assertCountEqual(w[True]["workflow_run"]["workflows"],expected)
        job=w["jobs"]["publish"]
        self.assertEqual(job["permissions"],{"actions":"read","checks":"write","contents":"read"})
        self.assertIn("github.event.workflow_run.event == 'merge_group'",job["if"])
        self.assertEqual(job["steps"][0]["with"]["ref"],"${{ github.sha }}")
        cmd=job["steps"][1]["run"]
        self.assertEqual(cmd,"python3 -IB scripts/ci/queue_phase_shadow.py")
        for filename, jobs in q.ROOTS.items():
            wf=yaml.safe_load((ROOT/".github/workflows"/filename).read_bytes())
            for name, steps in jobs.items():
                matches=[j for j in wf["jobs"].values() if j.get("name","")==name
                         or ("'" + name + "'") in j.get("name","")]
                self.assertEqual(len(matches),1,name)
                actual=[step.get("name") for step in matches[0]["steps"]]
                for step in steps:
                    self.assertEqual(actual.count(step),1,(name,step))
        provider=Provider()
        provider.fire()
        provider.fire()
        self.assertEqual(len(provider.writes),1)
        self.assertEqual(provider.writes[0][2]["external_id"],f"queue-phase-shadow/v1/{B}/{G}")
        for name in q.REQUIRED:
            self.assertIn(name,provider.writes[0][2]["output"]["summary"])

    def test_wrong_native_evidence_never_publishes(self):
        variants=[
            lambda p:p.runs["ci.yml"].update(run_attempt=2),
            lambda p:p.runs["ripr.yml"].update(conclusion="cancelled"),
            lambda p:p.runs["ripr.yml"].update(event="workflow_dispatch"),
            lambda p:p.checks["validate-title"]["app"].update(id=99),
            lambda p:p.checks["validate-title"].update(details_url="unrelated"),
            lambda p:p.checks["validate-title"].update(check_suite={"id":56}),
            lambda p:p.jobs["ripr+ on GitHub Hosted"].update(conclusion="skipped"),
            lambda p:p.jobs["ripr+ on GitHub Hosted"].update(labels=["self-hosted"]),
            lambda p:p.jobs["Perl LSP Rust Small Result"]["steps"][-1].update(conclusion="cancelled"),
            lambda p:p.jobs["Compile All Targets (bit-rot guard)"]["steps"].pop(),
            lambda p:p.list_checks("Conflict marker check",p.checks["Conflict marker check"],p.checks["Conflict marker check"]),
            lambda p:p.ref["object"].update(sha=B),
            lambda p:p.reads["git/commits/"+G].update(sha=B),
            lambda p:p.reads["git/commits/"+G].update(parents=[]),
            lambda p:p.reads["git/commits/"+G].update(parents=[{"sha":B},{"sha":G}]),
            lambda p:p.reads["git/commits/"+G].update(parents=[{"sha":G}]),
            lambda p:p.event["workflow_run"].update(event="pull_request"),
            lambda p:p.env.update(GITHUB_SHA=G),
        ]
        for i,mutation in enumerate(variants):
            with self.subTest(i=i):
                p=Provider()
                mutation(p)
                with self.assertRaises(q.Refused):
                    p.fire()
                self.assertEqual(p.writes,[])

    def test_early_callback_and_late_revocation(self):
        p=Provider()
        p.runs["ci.yml"]["status"]="in_progress"
        p.jobs["Conflict marker check"]["status"]="queued"
        p.fire()
        self.assertEqual(p.writes,[])
        p.jobs["Conflict marker check"]["status"]="completed"
        roster=p.reads["actions/runs/11/attempts/1/jobs?per_page=100&page=1"]
        roster["total_count"] += 1
        roster["jobs"].append({"name":"Optional advisory", "id":9999, "status":"in_progress", "conclusion":None})
        p.fire()
        self.assertEqual(len(p.writes),1)
        p.runs["ci.yml"].update(status="completed",conclusion="failure")
        p.fire()
        p.runs["ci.yml"]["run_attempt"]=2
        with self.assertRaises(q.Refused):
            p.fire()
        self.assertEqual([op for op,_,_ in p.writes],["POST","PATCH"])
        self.assertEqual(p.shadow["check_runs"][0]["conclusion"],"failure")

    def test_authenticated_timeout_recovers_only_after_current_proof(self):
        def timeout(base, group):
            raise subprocess.TimeoutExpired("git fetch", 12)

        for change in ("unchanged", "retried", "ref moved"):
            with self.subTest(change=change):
                p=Provider()
                p.fire()
                with self.assertRaises(subprocess.TimeoutExpired):
                    p.fire(timeout)
                with self.assertRaises(subprocess.TimeoutExpired):
                    p.fire(timeout)
                if change == "unchanged":
                    p.fire()
                    expected="success"
                else:
                    p.runs["ci.yml"]["run_attempt"] = 2 if change == "retried" else 1
                    p.ref["object"]["sha"] = B if change == "ref moved" else G
                    with self.assertRaises(q.Refused):
                        p.fire()
                    p.runs["ci.yml"]["run_attempt"]=1
                    p.ref["object"]["sha"]=G
                    with self.assertRaisesRegex(q.Refused, "previous shadow was revoked"):
                        p.fire()
                    expected="failure"
                self.assertEqual([body["conclusion"] for _,_,body in p.writes],
                                 ["success", "action_required", expected])
        p=Provider()
        with self.assertRaises(subprocess.TimeoutExpired):
            p.fire(timeout)
        self.assertEqual(p.writes,[])
        p.fire()
        p.shadow["check_runs"][0].update(conclusion="action_required", output={"title": "other"})
        with self.assertRaisesRegex(q.Refused, "previous shadow was revoked"):
            p.fire()
        self.assertEqual(len(p.writes), 1)

    def test_retired_group_revokes_only_its_previous_authenticated_success(self):
        def new_observer(p):
            p.env.update(GITHUB_SHA="c"*40, GITHUB_WORKFLOW_SHA="c"*40)
            p.base["commit"]["sha"]="c"*40

        for mutate in (lambda p:p.ref["object"].update(sha=B),
                       lambda p:p.base["commit"].update(sha=G),
                       lambda p:p.reads.pop("git/ref/heads/" + BRANCH),
                       new_observer):
            p=Provider()
            p.fire()
            mutate(p)
            with self.assertRaises((q.Refused,KeyError)):
                p.fire()
            self.assertEqual([method for method,_,_ in p.writes],["POST","PATCH"])
            self.assertEqual(p.shadow["check_runs"][0]["conclusion"],"failure")

        p=Provider()
        p.fire()
        p.shadow["check_runs"][0]["external_id"]="foreign"
        new_observer(p)
        with self.assertRaises(q.Refused):
            p.fire()
        self.assertEqual([method for method,_,_ in p.writes],["POST"])

    def test_retry_after_final_ref_check_denies_new_and_revokes_old_success(self):
        for previous in (True,False):
            p=Provider()
            if previous:
                p.fire()
            original=p.call
            main_reads=0
            def call(path,*args):
                nonlocal main_reads
                if path=="branches/main":
                    main_reads+=1
                    if main_reads==2:
                        p.runs["ci.yml"]["run_attempt"]=2
                return original(path,*args)
            with self.assertRaisesRegex(q.Refused,"before publication"):
                q.reconcile(p.env,p.event,call,lambda base,group:None)
            self.assertEqual([method for method,_,_ in p.writes],["POST","PATCH"] if previous else [])

    def test_late_head_change_and_foreign_shadow_fail_closed(self):
        p=Provider()
        with self.assertRaises(q.Refused):
            p.fire(lambda base,group:p.ref["object"].update(sha=B))
        self.assertEqual(p.writes,[])
        p=Provider()
        p.list_checks(q.NAME,p.check(q.NAME,81,"wrong")|{"external_id":"foreign"})
        with self.assertRaises(q.Refused):
            p.fire()
        self.assertEqual(p.writes,[])

    def test_real_git_trees_distinguish_product_and_control_edits(self):
        with tempfile.TemporaryDirectory() as directory:
            repo=Path(directory)
            def git(*args):
                return subprocess.check_output(["git","-C",repo,*args],text=True).strip()
            git("init","-q")
            git("config","user.name","test")
            git("config","user.email","fixture@example.invalid")
            (repo/"justfile").write_text("original\n")
            (repo/"rustfmt.toml").write_text("edition = \"2021\"\n")
            git("add","justfile","rustfmt.toml")
            git("commit","-qm","protected baseline")
            base=git("rev-parse","HEAD")
            (repo/"product.txt").write_text("candidate\n")
            git("add","product.txt")
            git("commit","-qm","product")
            group=git("rev-parse","HEAD")
            (repo/"justfile").write_text("changed\n")
            git("commit","-qam","control")
            changed=git("rev-parse","HEAD")
            git("checkout","-q",group)
            (repo/"rustfmt.toml").write_text("edition = \"2024\"\n")
            git("commit","-qam","formatter control only")
            fmt=git("rev-parse","HEAD")
            git("checkout","-q",base)
            original=os.getcwd()
            os.chdir(repo)
            try:
                with patch.object(q,"SITE",str(repo/"local-origin")):
                    subprocess.run(["git","clone","--bare","-q",str(repo),str(repo/"local-origin.git")],check=True)
                    git("remote","add","origin",str(repo/"local-origin.git"))
                    q.compare_sources(base,group)
                    with self.assertRaises(q.Refused):
                        q.compare_sources(base,changed)
                    with self.assertRaises(q.Refused):
                        q.compare_sources(base,fmt)
            finally:
                os.chdir(original)


if __name__=="__main__":
    unittest.main()
