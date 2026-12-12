"""Run the actual PR verifier loader with a protected base and a conflicting preview."""
import base64
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import yaml

from scripts.ci import test_verify_bootstrap_pr as fixtures
from scripts.ci.verify_bootstrap_pr import ROUTES

ROOT = Path(__file__).resolve().parents[2]
PATH = "scripts/ci/verify_bootstrap_pr.py"


FROZEN = "92928657bd97896f741f4cd92971a79dfa70c7f8"
POLICY_BLOB = "7f729f73df1b4c4474f205e86684a27f5229df81"
CI_TREE = "a965faef947c0c0cac5d173e27c252f990737889"
SCRIPTS_TREE = "0035a2813041ccc88f95bfb9a23965327a0ac34d"
BASE_TREE = "b04fd1617d27adf2e019a747b8aaaa480e1e3723"


def tree_row(path, sha, mode="100644"):
    return dict(path=path, sha=sha, mode=mode, type="tree" if mode == "040000" else "blob")


def policy_trees(base, installed):
    trees = {"git/commits/"+base: {"sha":base, "tree":{"sha":BASE_TREE}}}
    for oid, rows in [(BASE_TREE, [tree_row("scripts", SCRIPTS_TREE,"040000")]),
                      (SCRIPTS_TREE, [tree_row("ci", CI_TREE,"040000")]),
                      (CI_TREE, [tree_row("verify_bootstrap_pr.py",POLICY_BLOB)] if installed else [])]:
        trees["git/trees/"+oid] = dict(sha=oid, truncated=False, tree=rows)
    return trees


def install_gh(directory):
    gh = directory / "gh"
    gh.write_text(f"#!{sys.executable}\n" + '''import json, os, sys
from pathlib import Path
here = Path(__file__).parent
prefix = "repos/EffortlessMetrics/perl-lsp-swarm/"
assert os.environ["GH_HOST"] == "github.com"
args = sys.argv[1:]
assert args.pop(0) == "api"
if args[:2] == ["--hostname","github.com"]:
    del args[:2]
provider = json.loads((here / "provider.json").read_text())
if args[:2] == ["-H","Accept: application/vnd.github.raw+json"]:
    assert len(args) == 3 and args[2].startswith(prefix+"contents/scripts/ci/verify_bootstrap_pr.py?ref=")
    ref = args[2].split("=")[-1]
    (here / "fetched").write_text(ref)
    sys.stdout.buffer.write((here / ref).read_bytes())
elif args == [prefix+"branches/main", "--jq", 'select(.protected == true and .name == "main") | .commit.sha']:
    b = provider["branches/main"]
    print(b["commit"]["sha"] if b["name"]=="main" and b["protected"] else "")
else:
    assert len(args) == 1 and args[0].startswith(prefix)
    key = args[0][len(prefix):]
    row = provider[key]
    if key == "issues/19705/events?per_page=100&page=1" and (here / "withdraw").exists():
        if (here / "observed").exists():
            row = row+[dict(row[0],event="unlabeled",id=203)]
        (here / "observed").touch()
    print(json.dumps(row))
''')
    gh.chmod(0o755)


class AdmissionPolicySource(unittest.TestCase):
    def test_all_six_paid_readers_require_one_exact_receipt(self):
        sites = {
            "em-ci-routed-rust.yml": ("route-rust-small", "rust-small-github", "rust-small-result"),
            "ripr.yml": ("route-ripr", "ripr-github", "ripr"),
        }
        base, head, preview = (char * 40 for char in "bac")
        subject = f"subject={base}:{head}:{preview}:987:1\n"
        cases = {
            "valid": (subject, 0),
            "missing": ("", 0),
            "wrong base": (subject.replace(base, "d" * 40), 0),
            "wrong head": (subject.replace(head, "d" * 40), 0),
            "wrong preview": (subject.replace(preview, "d" * 40), 0),
            "wrong run": (subject.replace(":987:", ":986:"), 0),
            "wrong attempt": (subject.replace(":1\n", ":2\n"), 0),
            "extra field": (subject + "other=1\n", 0),
            "duplicate subject": (subject * 2, 0),
            "extra newline": (subject + "\n", 0),
            "missing newline": (subject.rstrip("\n"), 0),
            "invalid bytes": (subject + "\x00", 0),
            "failed after write": (subject, 9),
        }
        # Substitute the process result *after* the real protected verifier bytes are authenticated.
        with tempfile.TemporaryDirectory() as directory:
            temp = Path(directory)
            install_gh(temp)
            (temp/base).write_bytes((ROOT/PATH).read_bytes())
            provider = policy_trees(base, True)
            provider["branches/main"] = {"name":"main","protected":True,"commit":{"sha":base}}
            (temp/"provider.json").write_text(json.dumps(provider))
            policy = temp / "policy.py"
            policy.write_text("""import os
from pathlib import Path
with Path(os.environ["GITHUB_OUTPUT"]).open("ab") as output:
    output.write(Path(os.environ["FIXTURE_BYTES"]).read_bytes())
raise SystemExit(int(os.environ["FIXTURE_EXIT"]))
""")
            python = temp / "python3"
            python.write_text(f'''#!/bin/sh
test "$1" = -IB || exit 97
if [ "$2" = "-" ]; then exec "{sys.executable}" "$@"; fi
test -f "$2" || exit 97
exec "{sys.executable}" -IB "$FIXTURE_POLICY"
''')
            python.chmod(0o755)
            output, payload = temp / "output", temp / "payload"
            for filename, jobs in sites.items():
                workflow = yaml.safe_load((ROOT / ".github/workflows" / filename).read_bytes())
                for job, step_id in zip(jobs, ("bootstrap", "prework", "bootstrap")):
                    loader = next(s for s in workflow["jobs"][job]["steps"] if s.get("id") == step_id)
                    condition = "github.event_name == 'pull_request'"
                    if job == jobs[-1]:
                        condition = "success() && " + condition
                    self.assertEqual(loader["if"], condition)
                    self.assertNotIn("continue-on-error", loader)
                    self.assertNotIn("continue-on-error", workflow["jobs"][job])
                    for case, (data, status) in cases.items():
                        with self.subTest(workflow=filename, job=job, case=case):
                            output.write_bytes(b"")
                            payload.write_bytes(data.encode())
                            env = dict(PATH=f"{temp}:{os.environ['PATH']}", ADMISSION_BASE=base,
                                       PAID_PR_ENTRY=workflow["env"]["PAID_PR_ENTRY"], PR_HEAD=head, GITHUB_SHA=preview, GITHUB_RUN_ID="987",
                                       GITHUB_RUN_ATTEMPT="1", GITHUB_OUTPUT=str(output),
                                       PROTECTED_VERIFIER=str(ROOT / PATH), FIXTURE_POLICY=str(policy), FIXTURE_BYTES=str(payload),
                                       FIXTURE_EXIT=str(status))
                            proc = subprocess.run(["bash", "-c", loader["run"]], env=env,
                                                  cwd=temp, capture_output=True, text=True)
                            self.assertEqual(proc.returncode == 0, case == "valid", proc.stderr)
                            self.assertEqual(output.read_bytes(), subject.encode() if case == "valid" else b"")
                    with self.subTest(workflow=filename, job=job, case="head wiring"):
                        self.assertEqual(loader["env"].get("PR_HEAD"), "${{ github.event.pull_request.head.sha }}")


    def test_all_verified_jobs_load_the_same_protected_policy(self):
        sources = {}
        total = 0
        for workflow in sorted(ROUTES):
            source = yaml.safe_load((ROOT / ".github/workflows" / workflow).read_bytes())
            self.assertEqual(source["env"]["ADMISSION_BASE"], "${{ github.event.pull_request.base.sha }}")
            self.assertNotIn("ADMISSION_POLICY", source["env"])
            guards = [step["run"] for job in source["jobs"].values() for step in job.get("steps", [])
                      if step.get("id") in {"bootstrap", "prework"}]
            self.assertEqual(len(guards), 5 if workflow == "ci.yml" else 3)
            total += len(guards)
            self.assertEqual(len(set(guards)), 1)
            sources[workflow] = (guards[0], source["env"]["PAID_PR_ENTRY"])
        self.assertEqual(total, 11)
        self.assertEqual(len(set(sources.values())), 1)
        # The protected base/first-install lookup is identical in every paid caller.
        selections = {entry.split("fi\n", 1)[0] for _,entry in sources.values()}
        self.assertEqual(len(selections), 1)
        for command,entry in set(sources.values()):
            self.exercise_loader(command,entry)

    def exercise_loader(self, command, entry):
        with tempfile.TemporaryDirectory() as directory:
            temp = Path(directory)
            install_gh(temp)
            policy = (ROOT / PATH).read_bytes()
            parent = fixtures.Bootstrap()
            for renamed in (False, True):
                for head_ref in ("feature/consumer", "ci/19705-restore-ordinary-qualification"):
                    with self.subTest(head=head_ref, changed=renamed):
                        env, event, provider = parent.fixture(True, head_ref=head_ref)
                        b = event["pull_request"]["base"]["sha"]
                        p = env["GITHUB_SHA"]
                        provider.update(policy_trees(b, True))
                        (temp / b).write_bytes(policy)
                        (temp / p).write_text("raise SystemExit('untrusted preview verifier executed')\n")
                        if renamed:
                            provider[f"pulls/{event['number']}"]["head"]["ref"] += "-new"
                        (temp / "provider.json").write_text(json.dumps(provider))
                        (temp / "event").write_text(json.dumps(event))
                        (temp / "outputs").write_text("")
                        # A candidate process can export an ordinary environment variable.
                        # Neither that ref nor the deliberately invalid P verifier is authoritative.
                        env.update(PAID_PR_ENTRY=entry, ADMISSION_BASE=b, PR_HEAD=event["pull_request"]["head"]["sha"], ADMISSION_POLICY=p, GH_HOST="untrusted.invalid", GITHUB_EVENT_PATH=str(temp/"event"),
                                   GITHUB_OUTPUT=str(temp/"outputs"))
                        run = subprocess.run(["bash","-c",command], cwd=temp, text=True, capture_output=True,
                                             env={**os.environ,**env,"PATH":str(temp)+":"+os.environ["PATH"]})
                        self.assertEqual((temp/"fetched").read_text(), b)
                        self.assertEqual(run.returncode == 0, not renamed, run.stderr)
                        self.assertEqual(bool((temp/"outputs").read_text()), not renamed)
                        self.assertNotIn("untrusted preview verifier executed", run.stderr)


class FirstInstallRequest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.temp = Path(directory.name)
        install_gh(self.temp)
        self.repo = "EffortlessMetrics/perl-lsp-swarm"
        self.sites = []
        for workflow in sorted(ROUTES):
            document = yaml.safe_load((ROOT/".github/workflows"/workflow).read_bytes())
            for job, definition in document["jobs"].items():
                for step in definition.get("steps", []):
                    if step.get("id") in ("prework","bootstrap"):
                        self.sites.append((workflow, job, step["run"], document["env"]["PAID_PR_ENTRY"]))
        self.assertEqual(len(self.sites), 11)
        self.assertEqual(len({site[2] for site in self.sites}), 1)

    def fixture(self):
        env,event,provider = fixtures.Bootstrap().fixture()
        old = event["pull_request"]["base"]["sha"]
        env,event,provider = json.loads(json.dumps((env,event,provider)).replace(old,FROZEN))
        h,p = event["pull_request"]["head"]["sha"], env["GITHUB_SHA"]
        provider.update(policy_trees(FROZEN, False))
        head_tree = preview_tree = "1"*40
        provider["git/commits/"+h] = dict(sha=h, tree={"sha":head_tree})
        provider["git/commits/"+p]["tree"] = {"sha":preview_tree}
        # Resolve frozen worker inputs from this checkout's Git objects. Shallow
        # clones contain every selected tree entry of the checked-out revision.
        import ast
        code = self.sites[0][3].split("<<'LEGACY_REQUEST'\n",1)[1].split("\nLEGACY_REQUEST\n",1)[0]
        assignment = next(n for n in ast.parse(code).body if isinstance(n,ast.Assign)
                          and isinstance(n.targets[0],ast.Name) and n.targets[0].id=="inputs")
        inputs = ast.literal_eval(assignment.value)
        rows=[]
        for path in inputs:
            meta = subprocess.check_output(["git","ls-tree","HEAD","--",path],cwd=ROOT,text=True)
            mode,_,oid = meta.split("\t")[0].split()
            rows.append(tree_row(path,oid,mode))
        for name in sorted(ROUTES):
            path=".github/workflows/"+name
            content=(ROOT/path).read_bytes()
            rows.append(tree_row(path,self.blob(provider,content)))
        for tree in (head_tree,preview_tree):
            provider["git/trees/"+tree+"?recursive=1"] = dict(sha=tree,truncated=False,tree=[dict(r) for r in rows])
        env.update(PR_HEAD=h,ADMISSION_BASE=FROZEN,GITHUB_EVENT_PATH=str(self.temp/"event"),
                   GITHUB_OUTPUT=str(self.temp/"output"),PATH=str(self.temp)+":"+os.environ["PATH"])
        return env,event,provider

    @staticmethod
    def blob(provider,content):
        oid=hashlib.sha1(b"blob "+str(len(content)).encode()+b"\0"+content).hexdigest()
        provider["git/blobs/"+oid] = dict(sha=oid,size=len(content),encoding="base64",
                                         content=base64.b64encode(content).decode())
        return oid

    def run_site(self,site,fixture,valid=False):
        env,event,provider=fixture
        workflow,_,command,entry = site
        env.setdefault("PAID_PR_ENTRY",entry)
        env["GITHUB_WORKFLOW_REF"]=f"{self.repo}/.github/workflows/{workflow}@{env['GITHUB_REF']}"
        (self.temp/"provider.json").write_text(json.dumps(provider))
        (self.temp/"event").write_text(json.dumps(event))
        (self.temp/"output").write_text("")
        proc=subprocess.run(["bash","-c",command],cwd=self.temp,env=env,capture_output=True,text=True,timeout=15)
        self.assertEqual(proc.returncode==0,valid,proc.stderr)
        expected=f"legacy_execution={FROZEN}:{env['PR_HEAD']}:{env['GITHUB_SHA']}:987:1\n"
        self.assertEqual((self.temp/"output").read_text(),expected if valid else "")
        self.assertFalse((self.temp/"fetched").exists(), "cold selection read verifier bytes")

    def test_all_eleven_source_sites_only_select_the_full_legacy_execution(self):
        for site in self.sites:
            with self.subTest(workflow=site[0],job=site[1]):
                self.run_site(site,self.fixture(),valid=True)
                fixture=self.fixture()
                fixture[1]["pull_request"]["labels"]=[]
                self.run_site(site,fixture)

    def test_absence_identity_worker_and_consent_controls(self):
        for case in ("draft", "ready", "foreign repo", "wrong branch", "stale live H", "wrong parents",
                     "diverging product trees", "replaced shared source", "advertised historical base", "bad role", "withdraw during verification", "ambiguous label",
                     "truncated", "tree error", "wrong scripts subtree", "false absence", "wrong run attempt",
                     "changed protected command input", "changed worker budget", "changed product command"):
            with self.subTest(case=case):
                self.temp.joinpath("withdraw").unlink(missing_ok=True)
                self.temp.joinpath("observed").unlink(missing_ok=True)
                env,e,db=self.fixture()
                h,p=env["PR_HEAD"],env["GITHUB_SHA"]
                if case=="diverging product trees": db["git/commits/"+h]["tree"]["sha"]="2"*40
                if case=="replaced shared source": env["PAID_PR_ENTRY"]="true"
                if case=="draft": e["pull_request"]["draft"]=True
                if case=="ready": e["action"]="ready_for_review"
                if case=="foreign repo": e["pull_request"]["head"]["repo"]["id"]=1
                if case=="wrong branch": e["pull_request"]["head"]["ref"]=env["GITHUB_HEAD_REF"]="other"
                if case=="stale live H": db["git/ref/heads/"+env["GITHUB_HEAD_REF"]]["object"]["sha"]="f"*40
                if case=="wrong parents": db["git/commits/"+p]["parents"].reverse()
                if case=="advertised historical base": db["pulls/19705"]["base"]["sha"]=fixtures.STOCK
                if case=="bad role": db["collaborators/maintainer/permission"]["role_name"]="write"
                if case=="withdraw during verification": (self.temp/"withdraw").touch()
                if case=="ambiguous label": e["pull_request"]["labels"].append(dict(e["label"],id=44))
                if case=="truncated": db["git/trees/"+CI_TREE]["truncated"]=True
                if case=="tree error": del db["git/trees/"+CI_TREE]
                if case=="wrong scripts subtree": db["git/trees/"+BASE_TREE]["tree"][0]["sha"]="f"*40
                if case=="false absence": db["git/trees/"+CI_TREE]["tree"].append(tree_row("verify_bootstrap_pr.py",POLICY_BLOB,"120000"))
                if case=="wrong run attempt": env["GITHUB_RUN_ATTEMPT"]="2"
                head_rows=db["git/trees/"+"1"*40+"?recursive=1"]["tree"]
                if case=="changed protected command input":
                    next(r for r in head_rows if r["path"]==".ci/gate-policy.yaml")["sha"]="f"*40
                if case in ("changed worker budget", "changed product command"):
                    row=next(r for r in head_rows if r["path"]==".github/workflows/ci.yml")
                    source=base64.b64decode(db["git/blobs/"+row["sha"]]["content"])
                    a,b=(b"timeout-minutes: 75",b"timeout-minutes: 1") if case=="changed worker budget" else (b"just check-all-targets",b"true")
                    self.assertIn(a,source)
                    row["sha"]=self.blob(db,source.replace(a,b))
                self.run_site(self.sites[0],(env,e,db))

    def test_deleted_or_replaced_installed_source_cannot_select_legacy(self):
        for case in ("missing","wrong type","wrong digest","tree unavailable","root truncated"):
            with self.subTest(case=case):
                env,event,provider = self.fixture()
                later="9"*40
                env["ADMISSION_BASE"]=later
                provider["branches/main"]["commit"]["sha"]=later
                provider.update(policy_trees(later,True))
                rows=provider["git/trees/"+CI_TREE]["tree"]
                if case=="missing": rows.clear()
                if case=="wrong type": rows[0]["mode"]="120000"
                if case=="wrong digest": rows[0]["sha"]="3"*40
                if case=="tree unavailable": del provider["git/trees/"+CI_TREE]
                if case=="root truncated": provider["git/trees/"+BASE_TREE]["truncated"]=True
                self.run_site(self.sites[0],(env,event,provider))
