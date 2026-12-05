"""Exercise the protected publisher with Git objects and controlled provider reads."""

import copy
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("ready", ROOT / "scripts/ci/ready_admission_result.py")
ready = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ready)


class Provider:
    def __init__(self, base, head, review, preview="f"*40):
        repo = {"id": ready.REPO_ID, "full_name": ready.REPO, "node_id": "R_fixture", "default_branch": "main"}
        label = {"id": 55, "name": "queue-admission"}
        user = {"id": 100, "type": "User", "login": "requester"}
        pr = {"number": 7, "merge_commit_sha":preview, "state": "open", "draft": False, "head": {"sha": head, "repo": {"id":ready.REPO_ID}},
              "base": {"sha": base, "ref": "main", "repo": repo}, "labels": [label]}
        self.event = copy.deepcopy({"repository": repo, "sender": user, "action": "labeled", "number": 7,
                                    "label": label, "pull_request": pr})
        self.env = {"GITHUB_EVENT_NAME": "pull_request", "GITHUB_REPOSITORY": ready.REPO,
                    "GITHUB_WORKFLOW_SHA": preview, "GITHUB_SHA":preview, "GITHUB_REF":"refs/pull/7/merge", "ADMISSION_SOURCE_SHA": base, "GITHUB_ACTOR": "requester",
                    "GITHUB_TRIGGERING_ACTOR": "requester", "GITHUB_ACTOR_ID": "100", "GITHUB_RUN_ID": "41",
                    "GITHUB_RUN_ATTEMPT": "1", "GITHUB_WORKFLOW_REF": f"{ready.REPO}/{ready.WORKFLOW}@refs/pull/7/merge"}
        self.pr = pr
        self.run = {"id": 41, "run_attempt": 1, "event": "pull_request", "status": "in_progress",
                    "repository": repo, "actor": user, "triggering_actor": user, "conclusion": None,
                    "head_sha": head, "pull_requests": [pr], "check_suite_id": 93, "path": ready.WORKFLOW, "workflow_id": 71}
        self.job = {"id": 777, "name": ready.CHECK, "head_sha": head, "status": "in_progress", "conclusion": None,
                    "run_id": 41, "run_attempt": 1, "check_run_url": f"https://api.github.com{ready.PREFIX}/check-runs/803"}
        self.check = {"id": 803, "app": {"id": ready.APP_ID}, "head_sha": head, "name": ready.CHECK,
                      "check_suite": {"id": 93}, "status": "in_progress", "conclusion": None,
                      "details_url": f"https://github.com/{ready.REPO}/actions/runs/41/job/777"}
        self.rows = {"": repo, "/branches/main": {"name": "main", "protected": True, "commit": {"sha": base}},
                     "/git/ref/heads/main": {"ref": "refs/heads/main", "object": {"type": "commit", "sha": base}},
                     "/pulls/7": pr, "/pulls/7/reviews": [review],
                     "/actions/workflows/queue-admission-request.yml": {"id": 71, "path": ready.WORKFLOW, "state": "active"},
                     "/actions/runs/41/attempts/1": self.run,
                     "/actions/runs/41/attempts/1/jobs?per_page=100": {"total_count": 1, "jobs": [self.job]},
                     "/check-runs/803": self.check}
        self.review = True
        for name in ("requester", "reviewer"):
            self.rows[f"/collaborators/{name}/permission"] = {"user": {"login": name}, "permission": "write"}
        self.proof = {"base": base, "head": head, "preview": preview, "phase": "pr_preview_metadata",
                      "preview_tree": "e"*40}

    def get(self, path):
        assert path == ready.PREFIX or path.startswith(ready.PREFIX + "/")
        return copy.deepcopy(self.rows[path.removeprefix(ready.PREFIX)])

    def pages(self, path):
        return self.get(path)

    def threads(self, number):
        assert number == 7
        return [{"isResolved": self.review}]

    def verify_pr(self, api, number, base, head):
        assert api is self and number == 7 and base and head
        return copy.deepcopy(self.proof)


class ReadyAdmission(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.temp.cleanup)
        cls.repo = Path(cls.temp.name) / "repository"
        cls.repo.mkdir()
        def git(*args):
            return subprocess.check_output(["git", "-C", str(cls.repo), *args])
        git("init", "-q")
        for path in ready.POLICY:
            target = cls.repo / path
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / path, target)
        def commit(message):
            git("add", "--all")
            git("-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", message)
            return git("rev-parse", "HEAD").decode().strip()
        cls.base = commit("protected publisher generation")
        (cls.repo/"reviewed.txt").write_text("real candidate diff\n")
        cls.head = commit("reviewed change")
        cls.preview = git("-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit-tree",
                          git("rev-parse", "HEAD^{tree}").decode().strip(), "-p", cls.base, "-p", cls.head,
                          "-m", "controlled two-parent PR preview").decode().strip()
        diff = git("diff","--binary","--full-index","--no-ext-diff",cls.base,cls.head,"--")
        marker = {"pr":7,"head":cls.head,"merge_base":cls.base,"subject_sha256":hashlib.sha256(diff).hexdigest(),
                  "result":"REVIEW_CURRENT"}
        body = "\n".join(["## Review scope","Entire controlled diff","## Evidence and falsifiers","Mutation controls",
                          "## What this establishes","Exact exercise","## Residual risk / not proved","No hosted run",
                          "## No material findings","## Substantive review result","- REVIEW_CURRENT",
                          "<!-- semantic-review:v1 "+json.dumps(marker)+" -->"])
        cls.review = {"user":{"login":"reviewer","type":"User"},"body":body,"commit_id":cls.head,"state":"COMMENTED",
                      "submitted_at":"2026-11-30T00:00:00Z"}
        git("checkout","-q","--detach",cls.base)
        cls.policy = ready.protected_policy(cls.repo,cls.base)
        cls.wf = yaml.safe_load((ROOT / ready.WORKFLOW).read_bytes())

    def setUp(self):
        self.api = Provider(self.base,self.head,self.review)

    def admit(self, api=None):
        api = api or self.api
        return ready.admit(self.policy,api,api.event,api.env,self.repo,api.verify_pr)

    def test_bounded_shallow_fetch_accepts_exact_range_and_holds_long_divergence(self):
        with tempfile.TemporaryDirectory() as td:
            work=Path(td)/"repo"
            work.mkdir()
            def git(*args):
                return subprocess.check_output(["git","-C",str(work),*args],text=True).strip()
            git("init","-q")
            git("config","user.name","Test")
            git("config","user.email","test@example.invalid")
            tree=subprocess.check_output(["git","-C",str(work),"mktree"],input=b"").decode().strip()
            def chain(parent,count):
                for i in range(count):
                    parent=git("commit-tree",tree,"-p",parent,"-m",str(i))
                return parent
            root=git("commit-tree",tree,"-m","root")
            base=chain(root,3)
            direct=chain(base,1)
            distant=chain(direct,132)
            other=git("commit-tree",tree,"-p",root,"-m","other lineage")
            long_other=chain(other,132)
            for name,ref in (("main",base),("direct",direct),("other",other),("long",long_other),("long-main",distant)):
                git("update-ref","refs/heads/"+name,ref)
            # Never change the shared repository. Each source is at immutable B.
            for b,h,ok in ((base,direct,True),(base,other,True),(distant,long_other,False)):
                clone=Path(td)/("snapshot-"+h)
                subprocess.run(["git","clone","-q","--no-checkout","--depth=1","--branch",
                                "main" if b==base else "long-main",work.as_uri(),clone],check=True)
                if ok:
                    ready.complete_history(clone,b,h)
                    self.assertEqual(ready.git(clone,"merge-base",b,h),b if h==direct else root)
                else:
                    with self.assertRaisesRegex(ValueError,"bounded history"):
                        ready.complete_history(clone,b,h)
                    self.assertEqual(ready.git(clone,"rev-parse","--is-shallow-repository"),"true")

    def test_native_metadata_result(self):
        result = self.admit()
        self.assertEqual(result, {"phase":"ready_metadata_admission","subject":f"{self.base}:{self.head}:41:1",
                                  "check_id":803,"preview_tree":"e"*40,"preview":"f"*40})

    def test_real_metadata_and_protected_review_compose_without_a_pr_ci_run(self):
        spec = importlib.util.spec_from_file_location("native_metadata", ROOT / "scripts/ci/ready_pr_obligation.py")
        reader = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(reader)
        api = self.api
        api.env.update(GITHUB_SHA=self.preview,GITHUB_WORKFLOW_SHA=self.preview)
        api.event["pull_request"]["merge_commit_sha"] = self.preview
        api.pr.update(mergeable=True, merge_commit_sha=self.preview)
        api.rows["/git/ref/pull%2F7%2Fmerge"] = {"ref":"refs/pull/7/merge","object":{"type":"commit","sha":self.preview}}
        tree = subprocess.check_output(["git","-C",self.repo,"rev-parse",self.preview+"^{tree}"],text=True).strip()
        api.rows["/git/commits/"+self.preview] = {"sha":self.preview,"tree":{"sha":tree},
                                                 "parents":[{"sha":self.base},{"sha":self.head}]}
        for rev in (self.head,self.preview):
            api.rows[f"/compare/{self.base}...{rev}?per_page=1&page=1"] = {
                "base_commit":{"sha":self.base},"merge_base_commit":{"sha":self.base},
                "files":[{"filename":"reviewed.txt","status":"added"}]}
        def verify():
            return ready.admit(self.policy, api, api.event, api.env, self.repo, reader.verify_metadata)
        self.assertEqual(verify()["preview_tree"],tree)
        api.rows["/git/commits/"+self.preview]["parents"].reverse()
        with self.assertRaisesRegex(ValueError,"wrong preview"):
            verify()

    def test_wrong_native_identities_refuse(self):
        changes = [
            ("check","head_sha",self.base),("check","app",{"id":1}),("check","check_suite",{"id":94}),
            ("check","details_url","https://github.com/other"),("check","status","completed"),
            ("job","check_run_url","https://api.github.com/other"),("job","head_sha",self.base),
            ("job","run_attempt",2),("job","conclusion","skipped"),("check","conclusion","skipped"),
            ("run","status","completed"),("run","conclusion","cancelled"),("run","workflow_id",72),("run","event","pull_request_target"),
            ("run","head_sha",self.base),("run","triggering_actor",{"id":10}),("run","pull_requests",[{"number":8}]),("run","pull_requests",[]),
            ("env","GITHUB_RUN_ATTEMPT","2"),("env","GITHUB_WORKFLOW_SHA",self.head),
            ("env","GITHUB_EVENT_NAME","workflow_dispatch"),("env","GITHUB_ACTOR_ID","99")]
        for field,key,value in changes:
            with self.subTest(field=field,key=key):
                a=Provider(self.base,self.head,self.review)
                getattr(a,field)[key]=value
                with self.assertRaises((ValueError,RuntimeError)): self.admit(a)

    def test_current_request_and_authority(self):
        for kind in ("head","base","draft","withdrawn","other-id","sender","requester","reviewer","review","thread","event"):
            with self.subTest(kind=kind):
                a=Provider(self.base,self.head,self.review)
                if kind=="head": a.pr["head"]["sha"]=self.base
                if kind=="base": a.pr["base"]["sha"]=self.head
                if kind=="draft": a.pr["draft"]=True
                if kind=="withdrawn": a.pr["labels"]=[]
                if kind=="other-id": a.pr["labels"]=[{"id":88,"name":"queue-admission"}]
                if kind=="sender": a.env["GITHUB_TRIGGERING_ACTOR"]="other"
                if kind in {"reviewer","requester"}: a.rows[f"/collaborators/{kind}/permission"]["permission"]="read"
                if kind=="review": a.rows["/pulls/7/reviews"]=[]
                if kind=="thread": a.review=False
                if kind=="event": a.event["action"]="synchronize"
                with self.assertRaises((ValueError,RuntimeError)): self.admit(a)

    def test_replaced_while_proving(self):
        attempts = 0
        original = self.api.verify_pr
        def move(*args):
            nonlocal attempts
            attempts += 1
            if attempts == 2: self.api.pr["labels"] = []
            return original(*args)
        self.api.verify_pr=move
        with self.assertRaisesRegex(ValueError,"withdrawn"): self.admit()

    def test_independent_pr_obligation_cannot_disappear_or_change(self):
        for key,value in [("phase","scoped_noop"),("base",self.head),("head",self.base),("preview_tree","0"*40),
                          ("preview_tree",None),("preview",self.head),("preview",self.base),("preview","0"*40)]:
            with self.subTest(key=key):
                a=Provider(self.base,self.head,self.review);a.proof[key]=value
                with self.assertRaises(ValueError): self.admit(a)
        calls = 0
        def rerun(*args):
            nonlocal calls
            calls += 1
            return {**self.api.proof,"preview_tree":str(calls)*40}
        self.api.verify_pr=rerun
        with self.assertRaisesRegex(ValueError,"changed"): self.admit()

    def test_actual_caller_action_only_releases_protected_base_for_the_current_preview(self):
        script = self.wf["jobs"]["ready-result"]["steps"][0]["with"]["script"]
        harness = """
const [source, fixture] = JSON.parse(require('node:fs').readFileSync(0));
const { event, env, mode } = fixture;
Object.assign(process.env, env);
const base = event.pull_request.base.sha, preview = process.env.GITHUB_SHA;
const context = {repo:{owner:'EffortlessMetrics',repo:'perl-lsp-swarm'}, payload:event, eventName:process.env.GITHUB_EVENT_NAME};
const github = {rest:{
  repos:{
    get: async () => ({data:event.repository}),
    getBranch: async () => ({data:{protected:mode!=='unprotected',commit:{sha:base}}}),
    getContent: async ({path,ref}) => ({data:{type:'file',path,sha:(mode==='caller' && ref===preview?'b':'a').repeat(40)}}),
  },
  git:{getRef:async () => ({data:{ref:'refs/heads/main',object:{type:'commit',sha:mode==='moved'?preview:base}}})},
}};
const core = {setOutput:(key,value) => {
  if(key!=='sha' || value!==base || value===preview) throw Error('wrong protected checkout');
  console.log(value);
}};
const AsyncFunction = Object.getPrototypeOf(async()=>{}).constructor;
new AsyncFunction('context','github','core',source)(context,github,core).catch(()=>{process.exitCode=1});
"""
        for mode in ("valid", "unprotected", "moved", "caller", "wrong-ref", "head-source", "target"):
            with self.subTest(mode=mode):
                env = dict(self.api.env)
                if mode == "wrong-ref":
                    env["GITHUB_REF"] = "refs/pull/8/merge"
                if mode == "head-source":
                    env["GITHUB_WORKFLOW_SHA"] = self.head
                if mode == "target":
                    env["GITHUB_EVENT_NAME"] = "pull_request_target"
                record = dict(mode=mode, event=self.api.event, env=env)
                run = subprocess.run(["node", "-e", harness], input=json.dumps([script, record]),
                                     capture_output=True, text=True)
                self.assertEqual(run.returncode == 0, mode == "valid", run.stderr)
                self.assertEqual(run.stdout.strip(), self.base if mode == "valid" else "")

    def test_exact_source_and_no_candidate_checkout(self):
        self.assertEqual(set(self.wf["jobs"]),{"ready-result"})
        self.assertEqual(self.wf[True],{"pull_request":{"branches":["main"],"types":["labeled"]}})
        self.assertTrue(all(v=="read" for v in self.wf["permissions"].values()))
        job=self.wf["jobs"]["ready-result"]
        steps=job["steps"]
        self.assertEqual(steps[1]["with"]["ref"],"${{ steps.source.outputs.sha }}")
        self.assertIs(steps[1]["with"]["persist-credentials"],False)
        self.assertEqual(steps[2]["run"],"python3 -IB scripts/ci/ready_admission_result.py")
        self.assertFalse(any("if" in s or "continue-on-error" in s for s in steps[:3]))
        self.assertFalse("needs" in job or "strategy" in job or "continue-on-error" in job)
        with self.assertRaises(ValueError): ready.protected_policy(self.repo,self.head)
        path=self.repo/"scripts/ci/hosted_queue_admission.py"
        orig=path.read_bytes()
        try:
            path.write_bytes(orig+b"\n# other generation\n")
            with self.assertRaisesRegex(ValueError,"differs"): ready.protected_policy(self.repo,self.base)
        finally: path.write_bytes(orig)

    def test_unconditional_terminal_requires_all_outcomes_and_exact_subject(self):
        step=self.wf["jobs"]["ready-result"]["steps"][-1]
        self.assertEqual(step["if"],"always()")
        env={**os.environ,**self.api.env,"EXPECTED_BASE":self.base,"EXPECTED_HEAD":self.head,
             "VERIFIED_SOURCE":self.base,"SOURCE_OUTCOME":"success","CHECKOUT_OUTCOME":"success",
             "RECORDING_OUTCOME":"success","RECEIPT":"1"*64,
             "ADMISSION_OUTCOME":"success","PHASE":"ready_metadata_admission","SUBJECT":f"{self.base}:{self.head}:41:1",
             "CHECK_ID":"803","PREVIEW":"f"*40,"PREVIEW_TREE":"e"*40,
             "GITHUB_STEP_SUMMARY":os.devnull}
        def run(ok,**overrides):
            proc=subprocess.run(["bash","-c",step["run"]],env={**env,**overrides},capture_output=True)
            self.assertEqual(proc.returncode==0,ok,overrides)
        run(True)
        for key in ("SOURCE_OUTCOME","CHECKOUT_OUTCOME","ADMISSION_OUTCOME","RECORDING_OUTCOME"):
            for value in ("cancelled","skipped","failure",""): run(False,**{key:value})
        run(False,SOURCE_OUTCOME="skipped",CHECKOUT_OUTCOME="skipped",ADMISSION_OUTCOME="skipped")
        for key,value in dict(RECEIPT="",GITHUB_EVENT_NAME="workflow_dispatch",GITHUB_RUN_ATTEMPT="2",CHECK_ID="",
                              SUBJECT=self.head,VERIFIED_SOURCE=self.head,EXPECTED_HEAD=self.base,PHASE="scoped_noop",
                              PREVIEW_TREE="0"*40,PREVIEW=self.base).items():
            run(False,**{key:value})

if __name__ == "__main__":
    unittest.main()
