"""Offline controls. Every native record, acceptance and artifact here is simulated."""
import json
import subprocess
import tempfile
import unittest
from unittest.mock import patch
from dataclasses import replace
from hashlib import sha256
from io import BytesIO
from pathlib import Path
from zipfile import ZipFile

import sys
sys.path.insert(0, str(Path(__file__).resolve().parent))
import landed_rust_baselines as q

AT = "2026-01-01T00:00:00Z"


def job(name, identifier, run, steps=(), result="success"):
    url = f"https://github.com/{q.REPOSITORY}/actions/runs/{run['id']}/job/{identifier}"
    return dict(name=name, id=identifier, run_id=run["id"], run_attempt=1, status="completed",
                conclusion=result, head_sha=run["head_sha"], completed_at=AT, html_url=url,
                steps=[dict(name=s, status="completed", conclusion="success") for s in steps])


def capture(group, ref, base, rust):
    workflow, number = 400, 81
    path = q.FORMATTER
    run = dict(id=number, workflow_id=workflow, run_attempt=1, event="merge_group", path=path,
               head_sha=group, head_branch=ref, status="completed", conclusion="success", check_suite_id=40,
               repository_id=1244101844, head_repository_id=1244101844)
    prefix = "Rust Small proof / "
    selected = job(prefix + q.PRODUCT_JOBS["github"][0], 80, run, [q.PRODUCT_JOBS["github"][1], q.UPLOAD])
    formatter = job("Rust formatting", 81, run, ["Bind formatter evidence to the checked-out tree",
                    "Run candidate-bound rustfmt check", "Verify candidate-bound rustfmt receipt",
                    "Upload candidate-bound rustfmt receipt"])
    terminal = selected if rust else formatter
    jobs = [terminal, job("CI Gate (Advisory Aggregate)", 51, run, ["Gate summary"]),
            formatter if rust else selected,
            job(prefix + "Route Perl LSP Rust Small", 41, run, ["Select GitHub-hosted qualification for the native group"]),
            job(prefix + "Perl LSP Rust Small Result", 40, run, [*q.TERMINAL_STEPS, "Bind successful direct hosted group proof"]),
            job("Perl LSP Rust Small Result", 47, run, ["Verify native Rust Small result"]),
            job("Perl LSP CI Result", 48, run, ["Require terminal integration and native RIPR on this group attempt"])]
    for i, (lane, (name, _)) in enumerate(q.PRODUCT_JOBS.items(), 42):
        if lane != "github":
            jobs.append(job(prefix + name, i, run, result="skipped"))
    check = {k: terminal[k] for k in ("id", "name", "head_sha", "status", "conclusion")}
    check.update(app_id=15368, suite_id=40, details_url=terminal["html_url"])
    return dict(run=run, workflow=dict(id=workflow,path=path), parents=[base], attempt=run, final=run,
                list=dict(total_count=1,runs=[run]), jobs=jobs, total_jobs=len(jobs), check=check)


class SimulatedOwner:
    def __init__(self, path, base, group, tree):
        self.m = group
        ref = "gh-readonly-queue/main/pr-9-" + base
        self.snapshots = {}
        self.archives = {}
        proofs = {}
        for rust in (True, False):
            c = capture(group, ref, base, rust)
            r = c["run"]
            if rust:
                member = "rust-small-proof.json"
                name = f"rust-small-proof-{group}-{r['id']}-1-rust-small-github"
                payload = dict(schema_version="rust_small_proof.v1", result="success",
                               subject=dict(git_sha=group,worktree_dirty=False))
            else:
                member = "rustfmt-check.json"
                name = f"rustfmt-check-{group}-{r['id']}-1"
                payload = dict(schema_version="rustfmt_check.v1", receipt_kind="rustfmt_check", result="pass",
                               subject=dict(repository_sha=group,repository_tree_sha=tree))
            data = json.dumps(payload).encode()
            buf = BytesIO()
            with ZipFile(buf,"w") as archive:
                archive.writestr(member,data)
            raw = buf.getvalue()
            proof = q.Proof(r["workflow_id"], r["id"], 1, c["check"]["id"], 100 + c["check"]["id"],
                            sha256(raw).hexdigest(), sha256(data).hexdigest())
            meta = dict(id=proof.artifact_id, name=name, digest="sha256:"+proof.archive_sha256, expired=False, created_at=AT,
                        workflow_run={k:r[k] for k in ("id","head_sha","repository_id","head_repository_id")})
            self.snapshots[proof.job_id] = c
            self.archives[proof.job_id] = (meta,raw)
            proofs["rust_small" if rust else "formatter"] = proof
        self.landing = q.Landing(q.REPOSITORY,"refs/heads/main",ref,base,group,group,tree,group,AT,AT,"fixture-entry",51,**proofs)
        self.update = q.ProtectedUpdate(q.REPOSITORY,"refs/heads/main","fixture-entry",group,base,group,61,"pass","pass","pass")

    def protected_update(self, m): return self.update
    def current_main(self): return self.m
    def accepted_landing(self, m): return self.landing
    def native_capture(self, proof): return self.snapshots[proof.job_id]
    def native_artifact(self, proof): return self.archives[proof.job_id]


class LandingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(tmp.cleanup)
        root = cls.root = Path(tmp.name)
        def g(*args):
            return subprocess.check_output(["git", "-c","user.name=fixture", "-c","user.email=f@example.invalid",
                *args],cwd=root,text=True,stderr=subprocess.DEVNULL).strip()
        g("init","-q")
        for key,kind in q.GENERATION.items():
            path = root/key if kind=="blob" else root/key/"fixture"
            path.parent.mkdir(parents=True,exist_ok=True)
            path.write_text("fixture")
        g("add",".")
        g("commit","-qm","base")
        cls.base = g("rev-parse","HEAD")
        (root/"product").write_text("group")
        g("add","product")
        g("commit","-qm","group")
        cls.group = g("rev-parse","HEAD")
        cls.tree = g("rev-parse","HEAD^{tree}")
        cls.other = g("commit-tree",cls.tree,"-p",cls.base,"-m","other commit, identical tree")

    def setUp(self):
        self.owner = SimulatedOwner(self.root,self.base,self.group,self.tree)
        # Transport-only controls simulate a verified digest. The semantic
        # integration replay invokes the actual canonical verifier programs.
        self.verifiers = q.CanonicalVerifiers(Path("/fixture/xtask"),Path("/fixture"),("",)*4)
        mock = patch.object(q.CanonicalVerifiers,"verify", lambda _v,_root,_rail,data,_land: sha256(data).hexdigest())
        mock.start()
        self.addCleanup(mock.stop)

    def reject(self, msg):
        verdict, reason = q.evaluate(self.root,self.owner,self.verifiers)
        self.assertEqual(verdict,"CURRENT_NOT_PROVEN")
        self.assertIn(msg,reason)

    def test_simulated_exact_positive(self):
        self.assertEqual(q.evaluate(self.root,self.owner,self.verifiers),("CURRENT_PROVEN",self.group))

    def test_missing_semantic_verifier_refuses(self):
        self.assertEqual(q.evaluate(self.root,self.owner)[0],"CURRENT_NOT_PROVEN")

    def test_no_installed_issuer(self):
        self.assertEqual(q.evaluate(self.root)[0],"CURRENT_NOT_PROVEN")

    def test_no_witness(self):
        self.owner.landing = None
        self.reject("missing accepted landing")

    def test_distinct_commit_even_with_same_tree(self):
        self.owner.m = self.other
        self.owner.landing = replace(self.owner.landing,landed=self.other)
        self.reject("protected transition")
        self.owner.update = replace(self.owner.update, merged_commit=self.other)
        self.assertEqual(q.evaluate(self.root,self.owner,self.verifiers), ("CURRENT_PROVEN", self.other))

    def test_tree_or_generation_mismatch(self):
        for field,why in [("tree","tree mismatch"),("approved_generation","unapproved transitive")]:
            with self.subTest(field=field):
                self.setUp()
                self.owner.landing = replace(self.owner.landing,**{field:self.base})
                self.reject(why)

    def test_side_branch_and_wrong_group_base(self):
        self.owner.landing = replace(self.owner.landing,branch="refs/heads/test")
        self.reject("wrong landing")
        self.setUp()
        self.owner.landing = replace(self.owner.landing,base=self.other)
        self.reject("protected transition")

    def test_stale_or_withdrawn_during_read(self):
        self.owner.current_main = iter([self.group,self.other]).__next__
        self.reject("stale landing")
        self.setUp()
        values=iter([self.owner.landing,None])
        self.owner.accepted_landing = lambda _:next(values)
        self.reject("stale landing")

    def test_stale_attempt_wrong_app_missing_step_or_red(self):
        for run in (80,81):
            for key in ("stale","wrong app","missing","red"):
                with self.subTest(run=run,key=key):
                    self.setUp()
                    c=self.owner.snapshots[run]
                    if key=="stale":
                        c["final"] = dict(c["run"],run_attempt=2)
                    elif key=="wrong app":
                        c["check"]["app_id"]=1
                    elif key=="missing":
                        for j in c["jobs"]:
                            j["steps"]=[s for s in j["steps"] if s["name"] not in
                                        (q.UPLOAD,"Verify candidate-bound rustfmt receipt")]
                    elif key=="red":
                        c["jobs"][0]["conclusion"]="failure"
                        c["check"]["conclusion"]="failure"
                    self.assertEqual(q.evaluate(self.root,self.owner,self.verifiers)[0],"CURRENT_NOT_PROVEN")

    def test_unaccepted_group_gate_refuses_even_with_green_leaves(self):
        for change in ({"run_attempt":2},{"id":52},{"conclusion":"failure"},{"steps":[]}):
            with self.subTest(change=change):
                self.setUp()
                self.owner.snapshots[81]["jobs"][1].update(change)
                self.assertEqual(q.evaluate(self.root,self.owner,self.verifiers)[0], "CURRENT_NOT_PROVEN")

    def test_exact_owner_registration_and_group_dependencies(self):
        import yaml
        root = Path(__file__).resolve().parents[2]
        w = yaml.safe_load((root/q.FORMATTER).read_text())
        self.assertEqual(w[True], {"merge_group": {"types": ["checks_requested"]}})
        jobs = w["jobs"]
        call = jobs["rust-small-proof"]
        self.assertEqual(call["name"], "Rust Small proof")
        self.assertEqual(call["uses"], "./.github/workflows/em-ci-routed-rust.yml")
        self.assertEqual(jobs["rust-small-result"]["needs"], "rust-small-proof")
        self.assertIn("rust-small-result", jobs["merge-gate"]["needs"])
        self.assertIn("rust-formatting", jobs["merge-gate"]["needs"])
        self.assertEqual(jobs["rust-formatting"]["name"], "Rust formatting")

    def test_caller_or_forged_leaf_refuses(self):
        for case in ("standalone", "wrong group", "wrong leaf", "missing upload", "missing router",
                     "missing binding", "cancelled wrapper", "missing final result", "duplicate archive",
                     "different run", "different attempt", "late archive", "failed suite", "absent queue rule", "bypassed checks", "foreign entry", "changed inventory"):
            with self.subTest(case=case):
                owner = SimulatedOwner(self.root,self.base,self.group,self.tree)
                c = owner.snapshots[80]
                if case == "standalone": c["workflow"]["path"] = ".github/workflows/em-ci-routed-rust.yml"
                if case == "changed inventory": owner.snapshots[81]["jobs"][4]["id"] = 99
                if case == "wrong group": c["run"]["head_sha"] = self.other
                if case == "wrong leaf": c["check"]["id"] = 40
                if case == "missing upload": c["jobs"][0]["steps"].pop()
                if case == "missing router": c["jobs"][3]["steps"].clear()
                if case == "missing binding": c["jobs"][4]["steps"].pop()
                if case == "cancelled wrapper": c["jobs"][5]["conclusion"] = "cancelled"
                if case == "missing final result": c["jobs"][6]["steps"].clear()
                proof = owner.landing.rust_small
                if case == "duplicate archive": proof = replace(proof, artifact_id=owner.landing.formatter.artifact_id)
                if case == "different run": proof = replace(proof, run_id=82)
                if case == "different attempt": proof = replace(proof, attempt=2)
                if case == "late archive": owner.archives[80][0]["created_at"] = "2026-01-02T00:00:00Z"
                if case == "failed suite": owner.update = replace(owner.update, suite_result="fail")
                if case == "absent queue rule": owner.update = replace(owner.update, merge_queue_evaluation=None)
                if case == "bypassed checks": owner.update = replace(owner.update, required_checks_evaluation="bypass")
                if case == "foreign entry": owner.update = replace(owner.update, entry_id="other-entry")
                owner.landing = replace(owner.landing, rust_small=proof)
                self.assertEqual(q.evaluate(self.root,owner,self.verifiers)[0], "CURRENT_NOT_PROVEN")

    def test_late_producer(self):
        for run in (80,81):
            self.setUp()
            self.owner.snapshots[run]["jobs"][0]["completed_at"]="2026-01-01T00:00:01Z"
            self.reject("after acceptance")

    def test_missing_expired_changed_artifact_or_payload(self):
        for run in (80,81):
            for why in ("missing","changed","expired","name","payload"):
                with self.subTest(run=run,why=why):
                    self.setUp()
                    meta,raw=self.owner.archives[run]
                    if why=="missing": del self.owner.archives[run]
                    if why=="expired": meta["expired"]=True
                    if why=="changed": self.owner.archives[run]=(meta,raw+b"x")
                    if why=="name": meta["name"]+="wrong-attempt"
                    if why=="payload":
                        key="rust_small" if run==80 else "formatter"
                        proof=replace(getattr(self.owner.landing,key),receipt_sha256="0"*64)
                        self.owner.landing=replace(self.owner.landing,**{key:proof})
                    self.assertEqual(q.evaluate(self.root,self.owner,self.verifiers)[0],"CURRENT_NOT_PROVEN")


if __name__ == "__main__":
    unittest.main()
