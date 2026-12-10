"""Replay the protected publisher and actual producer receipt with synthetic REST."""
import base64
import copy
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
import zipfile

import yaml
from scripts.ci import publish_native_sarif as pub

ROOT = Path(__file__).resolve().parents[2]
B, G, T = "a"*40, "b"*40, "c"*40
BRANCH = f"gh-readonly-queue/main/pr-7-{B}"
REF = "refs/heads/"+BRANCH
TICKET = "60b5bebd-ed0a-4afd-baee-d0054215bed1"
SUBJECT = f"{B}:{G}:81:2"
SARIF = {"version":"2.1.0","runs":[{"tool":{"driver":{"name":"Trivy"}},"originalUriBaseIds":{"ROOTPATH":{"uri":"file:///from/producer/"}},
         "results":[{"locations":[{"physicalLocation":{"artifactLocation":{"uri":"Cargo.lock","uriBaseId":"ROOTPATH"}}}]}]}]}


def wf(name):
    return yaml.safe_load((ROOT/f".github/workflows/{name}.yml").read_bytes())


def zipped(data, path="trivy-results.sarif"):
    stream = io.BytesIO()
    with zipfile.ZipFile(stream,"w",zipfile.ZIP_DEFLATED) as archive:
        archive.writestr(path,data)
    return stream.getvalue()


class Fixture:
    def __init__(self, result="success"):
        self.run = dict(id=81,event="merge_group",status="completed",head_sha=G,head_branch=BRANCH,run_attempt=2,
                        path=pub.ROOT,workflow_id=73,repository={"id":pub.REPO_ID},head_repository={"id":pub.REPO_ID})
        self.event = {"action":"completed","repository":{"id":pub.REPO_ID,"full_name":pub.REPO,"default_branch":"main"},
                      "workflow":{"id":73},"workflow_run":copy.deepcopy(self.run)}
        flow = wf("ci-security-group")["jobs"]["trivy"]
        self.job = dict(id=52,name=pub.WORKER,run_id=81,run_attempt=2,head_sha=G,labels=["ubuntu-24.04"],
            status="completed",conclusion=result,steps=[{"name":s["name"],"status":"completed","conclusion":
                     result if s.get("id")=="high" else "success"} for s in flow["steps"] if "name" in s])
        self.selector=copy.deepcopy(self.job)
        self.selector.update(id=51,name="select",conclusion="success",steps=[
            {"name":n,"status":"completed","conclusion":"success"} for n in
            ("Record protected Trivy scope","Select contracts on the base and group")])
        self.scope=(f"NATIVE_TRIVY_SCOPE_V1 {SUBJECT} {B} "+pub.protected_blob("scripts/ci/group_pr_portfolio.py")+" selected\n").encode()
        self.jobs=[self.selector,self.job]
        self.artifact=dict(id=45,name=f"trivy-repo-scan-{G}-2",expired=False,
            workflow_run=dict(id=81,repository_id=pub.REPO_ID,head_repository_id=pub.REPO_ID,head_sha=G,head_branch=BRANCH))
        self.records=[self.artifact]
        self.paths=[]
        self.writes=[]
        self.protected=T
        self.live=G
        self.controls={p:pub.protected_blob(p) for p in (pub.ROOT,pub.LEAF)}
        self.parents=[B]
        self.status="complete"
        self.analysis={"commit_sha":G,"ref":REF,"tool":{"name":"Trivy"},"sarif_id":TICKET,"category":"trivy-repository","error":"","warning":""}
        self.set_document(SARIF)

    def set_document(self,doc,name="trivy-results.sarif"):
        data=json.dumps(doc).encode()
        self.raw=zipped(data,name)
        self.log=f"2026-12-05T00:12:34.1234567Z NATIVE_TRIVY_ARCHIVE_V1 {SUBJECT} 45 {hashlib.sha256(data).hexdigest()}\n".encode()
        self.artifact.update(digest="sha256:"+hashlib.sha256(self.raw).hexdigest(),size_in_bytes=len(self.raw))

    def request(self,path,*,json_body=None,**kwargs):
        self.paths.append(path)
        if json_body is not None:
            assert path=="code-scanning/sarifs"
            self.writes.append(json_body)
            return {"id":TICKET}
        if path=="actions/workflows/native-pr-contracts.yml": return {"id":73,"path":pub.ROOT}
        if path=="actions/runs/81": return self.run
        if path=="actions/runs/81/attempts/2/jobs?per_page=100&page=1": return {"total_count":len(self.jobs),"jobs":self.jobs}
        if path.startswith("actions/runs/81/artifacts?"): return {"total_count":len(self.records),"artifacts":self.records}
        if path=="git/commits/"+G: return {"sha":G,"parents":[{"sha":p} for p in self.parents],"tree":{"sha":"1"*40}}
        if path.startswith("git/trees/"):
            n=path[-1]
            if n in ("1","2"): rows=[dict(type="tree",mode="040000",sha=str(int(n)+1)*40,path=(".github" if n=="1" else "workflows"))]
            else: rows=[dict(type="blob",mode="100644",sha=value,path=key.split("/")[-1]) for key,value in self.controls.items()]
            return {"truncated":False,"tree":rows}
        if path=="actions/jobs/51/logs":return self.scope
        if path=="actions/jobs/52/logs":return self.log
        if path=="actions/artifacts/45/zip":return self.raw
        if path=="branches/main":return {"protected":True,"commit":{"sha":self.protected}}
        if path=="git/ref/heads/"+BRANCH:return {"ref":REF,"object":{"type":"commit","sha":self.live}}
        if path=="code-scanning/sarifs/"+TICKET:return {"processing_status":self.status}
        if path.startswith("code-scanning/analyses?"):return [self.analysis]
        raise AssertionError(path)


class PublisherTests(unittest.TestCase):
    def test_valid_native_pass_and_high_failure_publish_only_to_group(self):
        for status in ("success","failure"):
            f=Fixture(status)
            self.assertIn(TICKET, pub.publish(f,f.event,T))
            target,=f.writes
            self.assertEqual((target["ref"],target["commit_sha"],target["tool_name"]),(REF,G,"Trivy"))
            doc=json.loads(gzip.decompress(base64.b64decode(target["sarif"])))
            self.assertEqual(doc["runs"][0]["automationDetails"],{"id":pub.CATEGORY})
            self.assertEqual(doc["runs"][0]["originalUriBaseIds"]["ROOTPATH"]["uri"],target["checkout_uri"])
            self.assertIn("actions/runs/81/attempts/2/jobs?per_page=100&page=1",f.paths)

    def test_fail_before_write_on_changed_scope_stale_run_or_bad_archive(self):
        def update_job(f):
            f.job["steps"][-1]["conclusion"]="skipped"
        def malicious_uri(f):
            doc=copy.deepcopy(SARIF)
            doc["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"]="../outside"
            f.set_document(doc)
        for mutate in (lambda f:f.run.update(run_attempt=3),lambda f:f.run.update(path="other.yml"),
                lambda f:f.run["head_repository"].update(id=9),lambda f:f.parents.append(T),
                lambda f:f.job.update(labels=["self-hosted"]),update_job,lambda f:f.records.clear(),
                lambda f:f.jobs.append(f.job),lambda f:f.controls.update({pub.LEAF:"0"*40}),
                lambda f:setattr(f,"log",f.log+f.log),lambda f:setattr(f,"log",f.log.replace(b":81:2",b":81:1")),
                lambda f:f.artifact.update(digest="sha256:"+"0"*64),lambda f:f.artifact.update(size_in_bytes=pub.ZIP_MAX+1),
                lambda f:f.set_document(SARIF,"../bad"),malicious_uri,lambda f:setattr(f,"live",B),
                lambda f:setattr(f,"protected",G)):
            with self.subTest(mutation=mutate):
                f=Fixture();mutate(f)
                with self.assertRaises((ValueError,KeyError)):pub.publish(f,f.event,T)
                self.assertEqual(f.writes,[])

    def test_processing_pending_error_and_wrong_analysis_are_not_confirmation(self):
        for key in ("pending","failed","wrong_commit"):
            f=Fixture()
            if key=="wrong_commit":f.analysis["commit_sha"]=B
            else:f.status=key
            with self.assertRaises(ValueError):pub.publish(f,f.event,T,wait=lambda unused:None)
            self.assertEqual(len(f.writes),1)

    def test_unselected_group_and_workflow_job_scope(self):
        f=Fixture();f.records=[];f.jobs=[f.selector]
        with self.assertRaises(ValueError):pub.publish(f,f.event,T)
        f.scope=f.scope.replace(b" selected",b" excluded")
        self.assertIn("excluded Trivy",pub.publish(f,f.event,T))
        for conclusion in ("cancelled","failure","skipped"):
            f.selector["conclusion"]=conclusion
            with self.assertRaises(ValueError):pub.publish(f,f.event,T)
        f.selector["conclusion"]="success"
        f.scope=f.scope.replace(b":81:2",b":81:1")
        with self.assertRaises(ValueError):pub.publish(f,f.event,T)
        f.scope=b""
        with self.assertRaises(ValueError):pub.publish(f,f.event,T)
        self.assertEqual(f.writes,[])
        security=wf("ci-security")
        self.assertEqual(security[True]["workflow_run"],{"workflows":["Native PR contracts (advisory)"],"types":["completed"],"branches":["gh-readonly-queue/main/**"]})
        self.assertEqual(security["jobs"]["preflight-latest-check"]["if"],"github.event_name != 'workflow_run'")
        job=security["jobs"]["publish-native-sarif"]
        self.assertEqual(job.get("permissions",security["permissions"]),{"contents":"read","actions":"read","security-events":"write"})
        self.assertTrue(all("permissions" in value for key,value in security["jobs"].items() if key!="publish-native-sarif"))
        self.assertEqual(job["steps"][0]["with"]["ref"],"${{ github.workflow_sha }}")
        self.assertEqual(job["steps"][1]["run"],"python3 -IB scripts/ci/publish_native_sarif.py")
        self.assertEqual(wf("ci-security-group")["permissions"],{"contents":"read"})

    def test_actual_scope_entry_uses_only_protected_evaluator_and_cumulative_diff(self):
        command=next(s["run"] for s in wf("native-pr-contracts")["jobs"]["select"]["steps"]
                     if s.get("name")=="Record protected Trivy scope")
        with tempfile.TemporaryDirectory() as td:
            root=Path(td)/"source";root.mkdir()
            def git(*args):
                return subprocess.check_output(["git",*args],cwd=root,text=True).strip()
            def commit(path, text):
                path=root/path;path.parent.mkdir(parents=True,exist_ok=True);path.write_text(text)
                git("add",".");git("commit","-qm","fixture")
                return git("rev-parse","HEAD")
            git("init","-qb","main");git("config","user.name","fixture");git("config","user.email","fixture@example.invalid")
            commit("scripts/ci/group_pr_portfolio.py",(ROOT/"scripts/ci/group_pr_portfolio.py").read_text())
            p=commit(".github/workflows/ci-security.yml",(ROOT/".github/workflows/ci-security.yml").read_text())
            git("update-ref","refs/remotes/origin/main",p)
            # A malicious G module must never execute in the provenance step.
            doc=commit("scripts/ci/group_pr_portfolio.py","raise AssertionError('unexpected candidate execution')")
            def check(base, group, wanted):
                ref="refs/heads/gh-readonly-queue/main/pr-7-"+base
                event=Path(td)/"event.json"
                event.write_text(json.dumps({"action":"checks_requested","merge_group":{
                  "base_sha":base,"head_sha":group,"base_ref":"refs/heads/main","head_ref":ref}}))
                env={"PATH":os.environ["PATH"],"GITHUB_REF":ref,"GITHUB_SHA":group,
                     "GITHUB_RUN_ID":"81","GITHUB_RUN_ATTEMPT":"2","GITHUB_EVENT_NAME":"merge_group",
                     "GITHUB_EVENT_PATH":str(event),"RUNNER_TEMP":td}
                evaluator=git("rev-parse",p+":scripts/ci/group_pr_portfolio.py")
                out=subprocess.check_output(["bash","-ec",command],cwd=root,env=env,text=True).strip()
                self.assertEqual(out,f"NATIVE_TRIVY_SCOPE_V1 {base}:{group}:81:2 {p} {evaluator} {wanted}")
            check(p,doc,"excluded")
            predecessor=commit("Cargo.lock","changed")
            group=commit("docs/note.md","note")
            check(predecessor,group,"selected")

            # A replaced protected evaluator must fail even when it would exit zero.
            altered = commit("scripts/ci/group_pr_portfolio.py", "raise SystemExit(0)\n")
            git("update-ref", "refs/remotes/origin/main", altered)
            child = commit("docs/note.md", "next")
            with self.assertRaises(subprocess.CalledProcessError):
                check(altered, child, "excluded")

    def test_stock_install_runs_actual_selector_without_a_publishable_scope(self):
        self.check_cold_selector("c0f1524410e458fc11ecfcec447d89f3155cb3bd")

    def test_frozen_929_install_runs_actual_selector_without_a_publishable_scope(self):
        self.check_cold_selector("92928657bd97896f741f4cd92971a79dfa70c7f8")

    def check_cold_selector(self, stock):
        steps = wf("native-pr-contracts")["jobs"]["select"]["steps"]
        witness = next(s["run"] for s in steps if s.get("name") == "Record protected Trivy scope")
        select = next(s["run"] for s in steps if s.get("id") == "scope")

        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "fixture"
            subprocess.run(["git", "clone", "--shared", "--no-checkout", "-q", str(ROOT), str(root)], check=True)

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=root, text=True).strip()

            git("config", "user.name", "fixture")
            git("config", "user.email", "fixture@example.invalid")
            self.assertEqual(git("ls-tree", stock, "--", "scripts/ci/group_pr_portfolio.py"), "")
            # Only stock and its synthetic child participate in the comparison.
            # An object-limited source mirror may lack earlier stock ancestry.
            (root / ".git" / "shallow").write_text(stock + "\n")
            group = git("commit-tree", "HEAD^{tree}", "-p", stock, "-m", "native install rehearsal")
            git("sparse-checkout", "set", ".github/workflows", "scripts/ci")
            output = Path(td) / "output"
            event = Path(td) / "event.json"

            def group_environment(base, head):
                git("update-ref", "refs/remotes/origin/main", base)
                git("checkout", "-q", "--detach", head)
                ref = f"refs/heads/gh-readonly-queue/main/pr-19705-{base}"
                event.write_text(json.dumps({"action": "checks_requested", "merge_group": {
                    "base_ref": "refs/heads/main", "head_ref": ref, "base_sha": base, "head_sha": head}}))
                return {
                    "PATH": os.environ["PATH"], "GITHUB_EVENT_NAME": "merge_group", "GITHUB_EVENT_PATH": str(event),
                    "GITHUB_REPOSITORY": pub.REPO, "GITHUB_REPOSITORY_ID": str(pub.REPO_ID), "GITHUB_REF": ref,
                    "GITHUB_SHA": head, "GITHUB_WORKFLOW_SHA": head, "GITHUB_RUN_ID": "81", "GITHUB_RUN_ATTEMPT": "2",
                    "GITHUB_WORKFLOW_REF": f"{pub.REPO}/.github/workflows/native-pr-contracts.yml@{ref}",
                    "GITHUB_WORKSPACE": td, "GITHUB_OUTPUT": str(output), "RUNNER_TEMP": td,
                    "BASE": base, "PROTECTED": base, "GROUP": head,
                }

            def execute(command, env):
                return subprocess.run(["bash", "-ec", command], cwd=root, env=env, text=True, capture_output=True)

            env = group_environment(stock, group)
            receipt = execute(witness, env)
            self.assertEqual(receipt.returncode, 0, receipt.stderr)
            self.assertIn("NATIVE_TRIVY_SCOPE_UNAVAILABLE_V1", receipt.stdout)
            self.assertNotIn("NATIVE_TRIVY_SCOPE_V1", receipt.stdout)

            native = execute(select, env)
            self.assertEqual(native.returncode, 0, native.stderr)
            outputs = dict(line.split("=", 1) for line in output.read_text().splitlines())
            self.assertEqual(outputs["subject"], f"{stock}:{group}:81:2")
            self.assertEqual(outputs["protected_main"], stock)
            self.assertTrue({"ci-security", "dependency-review"} <= set(json.loads(outputs["selected"])))

            security = wf("ci-security-group")["jobs"]
            leaves = [security[name] for name in ("cargo-audit", "cargo-deny", "trivy")]
            leaves.append(wf("dependency-review")["jobs"]["dependency-review"])
            for leaf in leaves:
                output.unlink()
                verify = next(s["run"] for s in leaf["steps"] if s.get("id") == "identity")
                verified = execute(verify, env)
                self.assertEqual(verified.returncode, 0, verified.stderr)
                self.assertIn("subject=" + outputs["subject"], output.read_text().splitlines())

            fixture = Fixture()
            fixture.scope = receipt.stdout.encode()
            with self.assertRaises(ValueError):
                pub.publish(fixture, fixture.event, T)
            self.assertEqual(fixture.writes, [])

            payload = json.loads(event.read_bytes())
            payload["merge_group"]["base_sha"] = group
            event.write_text(json.dumps(payload))
            self.assertNotEqual(execute(witness, env).returncode, 0)

            env = group_environment(stock, group)
            self.assertNotEqual(execute(witness, env | {"GITHUB_WORKFLOW_REF": "wrong"}).returncode, 0)
            path = "scripts/ci/group_pr_portfolio.py"
            (root / path).chmod(0o755)
            git("add", path)
            wrong_mode = git("commit-tree", git("write-tree"), "-p", stock, "-m", "different selector mode")
            self.assertNotEqual(execute(witness, group_environment(stock, wrong_mode)).returncode, 0)
            group_environment(stock, group)
            (root / path).write_text("raise SystemExit(0)\n")
            git("add", path)
            altered = git("commit-tree", git("write-tree"), "-p", stock, "-m", "changed cold evaluator")
            self.assertNotEqual(execute(witness, group_environment(stock, altered)).returncode, 0)
            git("update-ref", "-d", "refs/remotes/origin/main")
            self.assertNotEqual(execute(witness, env).returncode, 0)

            # A subsequent otherwise valid group with the same missing policy must fail.
            other = git("commit-tree", stock + "^{tree}", "-p", stock, "-m", "different protected commit")
            later = git("commit-tree", group + "^{tree}", "-p", other, "-m", "subsequent group")
            self.assertNotEqual(execute(witness, group_environment(other, later)).returncode, 0)

    def test_actual_producer_marker_drives_protected_entry(self):
        f=Fixture()
        with tempfile.TemporaryDirectory() as td:
            d=Path(td)
            (d/"trivy-results.sarif").write_text(json.dumps(SARIF))
            file=d/"event"
            file.write_text(json.dumps(f.event))
            with_env={"GITHUB_SHA":G,"BASE":B,"SUBJECT":SUBJECT,"ARTIFACT_ID":"45",
                      "GITHUB_RUN_ATTEMPT":"2","GITHUB_RUN_ID":"81","GITHUB_OUTPUT":str(d/"out"),
                      "GITHUB_STEP_SUMMARY":str(d/"summary"),"RUNNER_TEMP":td}
            archived=wf("ci-security-group")["jobs"]["trivy"]["steps"][-1]
            f.log=subprocess.check_output(["bash","-ec",archived["run"]],env={"PATH":os.environ["PATH"]}|with_env)
            head=subprocess.check_output(["git","rev-parse","HEAD"],text=True).strip()
            f.protected=head
            env={"GITHUB_EVENT_NAME":"workflow_run","GITHUB_REPOSITORY":pub.REPO,"GITHUB_REPOSITORY_ID":str(pub.REPO_ID),
                 "GITHUB_REF":"refs/heads/main","GITHUB_WORKFLOW_REF":f"{pub.REPO}/{pub.PUBLISHER}@refs/heads/main",
                 "GITHUB_WORKFLOW_SHA":head,"GITHUB_EVENT_PATH":str(file),"GH_TOKEN":"inert","GITHUB_STEP_SUMMARY":str(d/"summary")}
            with patch.dict(os.environ,env),patch.object(pub,"GitHub",return_value=f):
                pub.main()
            self.assertIn("Published Trivy SARIF", (d/"summary").read_text())

    def test_redirect_never_forwards_token_and_limits_payload(self):
        from unittest.mock import MagicMock
        service=pub.GitHub("fixture")
        url="https://example.blob.core.windows.net/signed"
        error=HTTPError("https://api.github.com",302,"redirect",{"Location":url},None)
        response=io.BytesIO(b"proof")
        response.headers={"Content-Length":"5"}
        service.http=MagicMock()
        service.http.open.side_effect=[error,response]
        self.assertEqual(service.request("actions/jobs/1/logs",download=True,limit=5),b"proof")
        second=service.http.open.call_args_list[-1].args[0]
        self.assertEqual(dict(second.header_items()),{})
        for headers, payload in (({"Content-Length": "6"}, b"proof"), ({}, b"proof!")):
            with self.subTest(headers=headers):
                response = io.BytesIO(payload)
                response.headers = headers
                service.http.open.side_effect = [error, response]
                with self.assertRaisesRegex(ValueError, "response exceeds byte limit"):
                    service.request("actions/jobs/1/logs", download=True, limit=5)
        for location in ("http://example.blob.core.windows.net/a","https://example.invalid/a"):
            service.http.open.side_effect=[HTTPError("",302,"redirect",{"Location":location},None)]
            with self.assertRaises(ValueError):service.request("actions/jobs/1/logs",download=True,limit=5)
