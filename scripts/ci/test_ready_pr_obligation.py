"""Offline provider-shaped PR captures fed into the protected obligation reader."""
from copy import deepcopy
import importlib.util
from pathlib import Path
import unittest

SCRIPT = Path(__file__).with_name("ready_pr_obligation.py")
SPEC = importlib.util.spec_from_file_location("ready_pr_obligation", SCRIPT)
pr = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(pr)


class PRReads:
    def __init__(self, base, head, preview):
        self.base, self.head, self.preview = base, head, preview
        b, h, p = base, head, preview
        self.url = f"/actions/workflows/27/runs?event=pull_request&head_sha={h}&per_page=100&page=1"
        self.joburl = "/actions/runs/49/attempts/2/jobs?per_page=100&page=1"
        self.run = dict(id=49, run_number=40, run_attempt=2, repository={"id":1244101844},
                        check_suite_id=31, path=pr.CI, event="pull_request", head_sha=h, workflow_id=27,
                        pull_requests=[dict(number=7, head={"sha":h}, base=dict(sha=b,ref="main",repo={"id":1244101844}))],
                        status="completed", conclusion="success")
        self.jobs = []
        for jid,(name,steps) in enumerate(pr.REQUIRED_STEPS.items(),121):
            self.jobs.append(dict(id=jid, name=name, run_id=49, run_attempt=2, head_sha=h, status="completed",
                                  conclusion="success", steps=[dict(name=n,status="completed",conclusion="success") for n in steps]))
        agg = self.jobs[-1]
        self.marker = dict(name=f"Ready admission {b} {h} {p} 49 2", status="completed", conclusion="success")
        agg["steps"].append(self.marker)
        jobid=agg["id"]
        self.check = dict(id=jobid, name=pr.AGGREGATE, head_sha=h, status="completed", conclusion="success",
                          app={"id":15368},check_suite={"id":31},
                          details_url=f"https://github.com/EffortlessMetrics/perl-lsp-swarm/actions/runs/49/job/{jobid}")
        self.rows = {
            "/actions/workflows/ci.yml": dict(path=pr.CI,state="active",id=27),
            self.url: dict(total_count=1,workflow_runs=[self.run]),
            self.joburl: dict(total_count=len(self.jobs),jobs=self.jobs),
            "/check-runs/"+str(jobid): self.check,
            "/git/commits/"+p: dict(sha=p, parents=[dict(sha=b),dict(sha=h)],tree={"sha":"b"*40}),
        }
        for other in (h,p):
            self.rows[f"/compare/{b}...{other}?per_page=1&page=1"] = dict(base_commit={"sha":b},
                merge_base_commit={"sha":b}, files=[dict(filename="docs/guide.md",status="modified")])

    def get(self,path):
        return deepcopy(self.rows[path.removeprefix(pr.REPO)])


class NativePRObligation(unittest.TestCase):
    def fixture(self):
        return PRReads("1"*40,"2"*40,"3"*40)

    def verify(self, f):
        return pr.verify(f, 7, f.base, f.head)

    def test_requires_genuine_successful_source_and_preview(self):
        f=self.fixture()
        self.assertEqual(self.verify(f),dict(phase="admission_passed",base=f.base,head=f.head,preview=f.preview,
                                            run_id=49,run_attempt=2))
        self.assertEqual(pr.REQUIRED_STEPS.keys(),{"CI Gate (Advisory Aggregate)", "Draft PR guard",
                                                "Conflict marker check", "Rust formatting"})

    def test_denies_skipped_empty_red_stale_and_wrong_attempt(self):
        for change in (lambda f: f.marker.update(conclusion="skipped"), lambda f: f.jobs[-1]["steps"].pop(),
                       lambda f: f.jobs[-1]["steps"].append(dict(f.marker)),
                       lambda f: f.jobs[2]["steps"][2].update(conclusion="skipped"),
                       lambda f: f.jobs[1].update(conclusion="cancelled"), lambda f: f.run.update(run_attempt=1),
                       lambda f: f.run.update(event="workflow_dispatch"),lambda f:f.run.update(head_sha=f.preview),
                       lambda f: f.run.update(pull_requests=[]),lambda f: f.check.update(app={"id":2}),
                       lambda f: f.check.update(check_suite={"id":42}), lambda f: f.jobs[0].update(run_attempt=1),
                       lambda f: f.jobs.append(dict(f.jobs[0])),lambda f: f.rows[f.joburl].update(total_count=102),
                       lambda f: f.rows["/git/commits/"+f.preview]["parents"].reverse(),
                       lambda f: f.run.update(conclusion="failure"), lambda f: f.run.update(status="queued"),
                       lambda f: f.marker.update(name=f.marker["name"].replace(f.head,f.base))):
            f=self.fixture()
            change(f)
            with self.assertRaises((ValueError, KeyError)):
                self.verify(f)

    def test_newer_unfinished_run_cannot_fall_back_to_previous_success(self):
        f=self.fixture()
        f.rows[f.url].update(total_count=2)
        f.rows[f.url]["workflow_runs"].append(dict(f.run, id=88,run_number=41,status="in_progress",conclusion=None))
        with self.assertRaises(ValueError):
            self.verify(f)

    def test_changed_canary_generation_refuses_on_head_and_preview(self):
        group = ".github/workflows/ci-group.yml"
        for target in ("head", "preview"):
            for path in (group, "scripts/ci/native_group_members.py", "scripts/ci/verify_group_eligibility.py",
                         "scripts/ci/merge_group_dap_runtime.py", "scripts/ci/required_merge_group_suites.py"):
                f = self.fixture()
                revision = getattr(f, target)
                compare = f.rows[f"/compare/{f.base}...{revision}?per_page=1&page=1"]
                compare["files"] = [{"filename": path, "status": "modified"}]
                for rev, tree in ((f.base, "c"*40), (revision, "d"*40)):
                    commit = f.rows.setdefault("/git/commits/" + rev, {"sha": rev})
                    commit["tree"] = {"sha": tree}
                    files = [{"path": filename, "mode": "100644", "type": "blob",
                              "sha": "9"*40 if filename == path and rev == revision else "4"*40}
                             for filename in sorted(pr.POLICY_FILES)]
                    f.rows["/git/trees/" + tree + "?recursive=1"] = {"sha": tree, "truncated": False, "tree": files}
                with self.subTest(target=target, path=path), self.assertRaisesRegex(ValueError, "different workflow"):
                    self.verify(f)

    def test_capped_or_divergent_diff_requires_complete_identical_policy_trees(self):
        for mutation in ("wide", "divergent", "rename"):
            f=self.fixture()
            change=f.rows[f"/compare/{f.base}...{f.head}?per_page=1&page=1"]
            if mutation=="wide":
                change["files"] *= 300
            elif mutation=="divergent":
                change["merge_base_commit"]["sha"]="8"*40
            else:
                change["files"]=[dict(filename="moved.py",status="renamed",previous_filename=pr.CI)]
            for rev,tree in [(f.base,"c"*40),(f.head,"d"*40)]:
                f.rows["/git/commits/"+rev]=dict(sha=rev,tree=dict(sha=tree))
                f.rows["/git/trees/"+tree+"?recursive=1"]=dict(sha=tree,truncated=False,tree=[
                    dict(path=p,mode="100644",type="blob",sha="4"*40) for p in sorted(pr.POLICY_FILES)])
            self.assertEqual(self.verify(f)["run_id"],49)
            f.rows["/git/trees/"+"d"*40+"?recursive=1"]["tree"][0]["sha"]="5"*40
            with self.assertRaises(ValueError):
                self.verify(deepcopy(f))


class NativePreview(unittest.TestCase):
    def setUp(self):
        f = PRReads("1"*40,"2"*40,"3"*40)
        self.f = f
        f.rows["/pulls/7"] = dict(number=7,state="open",draft=False,mergeable=True,merge_commit_sha=f.preview,
                                  base={"ref":"main","sha":f.base,"repo":{"id":1244101844}},head={"sha":f.head,"repo":{"id":1244101844}})
        self.ref = "/git/ref/pull%2F7%2Fmerge"
        f.rows[self.ref] = dict(ref="refs/pull/7/merge",object=dict(type="commit",sha=f.preview))

    def verify(self):
        return pr.verify_metadata(self.f,7,self.f.base,self.f.head)

    def test_no_ordinary_ci_receipt_even_when_ci_definition_changes(self):
        f = self.f
        f.rows = {p:r for p,r in f.rows.items() if not p.startswith(("/actions/","/check-runs/"))}
        for sha in (f.head,f.preview):
            f.rows[f"/compare/{f.base}...{sha}?per_page=1&page=1"]["files"]=[dict(status="modified",filename=pr.CI)]
        self.assertEqual(self.verify(),dict(phase="pr_preview_metadata", base=f.base, head=f.head,
                                           preview=f.preview,preview_tree="b"*40))

    def test_red_or_forged_preview_and_replaced_group_policy_refuse_despite_green_ci(self):
        f=self.f
        # All old passing workflow/job fixtures remain available. None can
        # supply the current two-parent metadata or rescue a policy mismatch.
        for which in ("draft","mergeability","wrong ref","wrong head","foreign fork","wrong parents","missing tree","policy"):
            with self.subTest(which=which):
                self.setUp()
                f=self.f
                if which=="draft": f.rows["/pulls/7"]["draft"]=True
                elif which=="mergeability": f.rows["/pulls/7"]["mergeable"]=None
                elif which=="wrong ref": f.rows[self.ref]["ref"]="refs/pull/8/merge"
                elif which=="wrong head": f.rows[self.ref]["object"]["sha"]=f.head
                elif which=="foreign fork": f.rows["/pulls/7"]["head"]["repo"]["id"]=4321
                elif which=="wrong parents": f.rows["/git/commits/"+f.preview]["parents"].reverse()
                elif which=="missing tree": f.rows["/git/commits/"+f.preview]["tree"]["sha"]="0"*40
                else:
                    changed = ".github/workflows/queue-admission-request.yml"
                    f.rows[f"/compare/{f.base}...{f.head}?per_page=1&page=1"]["files"]=[dict(status="modified",filename=changed)]
                    for rev,tree in ((f.base,"8"*40),(f.head,"9"*40)):
                        f.rows["/git/commits/"+rev]=dict(sha=rev,tree={"sha":tree})
                        f.rows["/git/trees/"+tree+"?recursive=1"] = dict(sha=tree,truncated=False,tree=[
                            dict(path=name,mode="100644",type="blob",sha=(tree if name==changed else "5"*40))
                            for name in pr.watched_files(True)])
                with self.assertRaises(ValueError): self.verify()


class ActualPRSteps(unittest.TestCase):
    def test_real_gate_exports_only_current_passing_admission(self):
        import json
        import os
        import subprocess
        import tempfile
        import yaml
        root = SCRIPT.parents[2]
        jobs = yaml.safe_load((root/".github/workflows/ci.yml").read_bytes())["jobs"]
        gate = next(s for s in jobs["merge-gate"]["steps"] if s.get("name")=="Gate summary")
        witness = next(s for s in jobs["merge-gate"]["steps"] if s.get("name","").startswith("Ready admission "))
        self.assertEqual(gate["id"],"aggregate")
        self.assertEqual(witness["if"],"success() && github.event_name == 'pull_request' && steps.aggregate.outputs.phase == 'admission_passed'")
        self.assertEqual(witness["name"], "Ready admission ${{ github.event.pull_request.base.sha }} ${{ steps.aggregate.outputs.head }} ${{ github.sha }} ${{ github.run_id }} ${{ github.run_attempt }}")
        needs = {k: {"result": "skipped","outputs": {}} for k in
                 ("draft-pr-check","preflight-latest-check","conflict-markers","check-all-targets","ux-tests","merge-gate-shards","rust-formatting")}
        for k in ("draft-pr-check","conflict-markers","rust-formatting"):
            needs[k]["result"]="success"
        needs["draft-pr-check"]["outputs"]["run_ci"]="false"
        h = "a"*40
        with tempfile.TemporaryDirectory() as td:
            output = Path(td)/"outputs"
            for draft, latest, fmt, expected in (("false",h,"success",True),("true",h,"success",False),
                                                ("false","b"*40,"success",False),("false",h,"skipped",False)):
                output.write_text("")
                needs["rust-formatting"]["result"]=fmt
                env=dict(os.environ, GITHUB_OUTPUT=str(output),NEEDS_JSON=json.dumps(needs),
                         EVENT_NAME="pull_request",PULL_REQUEST_DRAFT=draft,
                         RUN_HEAD_SHA=h,LATEST_HEAD_SHA=latest,READY_HEAD_SHA=h)
                run=subprocess.run(["bash","-ec",gate["run"]],cwd=root,env=env,capture_output=True)
                if expected:
                    self.assertEqual(run.returncode,0,run.stderr)
                self.assertEqual(output.read_text().splitlines(),["phase=admission_passed","head="+h] if expected else [])

    def test_actual_conflict_scan_propagates_instrument_failure(self):
        import subprocess
        import tempfile
        import yaml
        root = SCRIPT.parents[2]
        jobs = yaml.safe_load((root/".github/workflows/ci.yml").read_bytes())["jobs"]
        cmd=next(s["run"] for s in jobs["conflict-markers"]["steps"] if s.get("name")=="Check for conflict markers")
        with tempfile.TemporaryDirectory() as td:
            def run(*args):
                return subprocess.run(args,cwd=td,capture_output=True)
            self.assertNotIn(run("bash","-ec",cmd).returncode,(0,1))
            run("git","init","-q")
            for data,expected in [("ok\n",0),("<<<<<<< HEAD\n",1)]:
                (Path(td)/"tracked").write_text(data)
                run("git","add","tracked")
                self.assertEqual(run("git","-c","user.name=Test","-c","user.email=test@example.invalid",
                                     "commit","-qm","fixture").returncode,0)
                self.assertEqual(run("bash","-ec",cmd).returncode,expected)


class NativeGroupConflictScan(unittest.TestCase):
    def test_checkout_and_scan_use_only_the_event_commit(self):
        import os
        import subprocess
        import tempfile
        import yaml

        source = yaml.safe_load((SCRIPT.parents[2] / ".github/workflows/ci-group.yml").read_bytes())
        job = source["jobs"]["conflict-markers"]
        guard, checkout, scan = job["steps"]
        self.assertEqual(job["env"]["GROUP_HEAD"], "${{ github.event.merge_group.head_sha }}")
        self.assertEqual(checkout["with"], {"ref": "${{ github.event.merge_group.head_sha }}",
                                           "fetch-depth": 1, "persist-credentials": False})
        self.assertEqual(checkout["uses"], "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1")
        self.assertNotIn("if", checkout)
        self.assertNotIn("continue-on-error", guard)
        self.assertEqual(job["if"], "always()")
        self.assertEqual(guard["env"], {
            "GUARD_RESULT": "${{ needs.draft-pr-check.result }}",
            "PREFLIGHT_RESULT": "${{ needs.preflight-latest-check.result }}",
            "RUN_CI": "${{ needs.draft-pr-check.outputs.run_ci }}",
            "IS_LATEST": "${{ needs.preflight-latest-check.outputs.is_latest }}",
        })

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            origin = root / "origin"
            origin.mkdir()
            def git(repo, *args, ok=True):
                result = subprocess.run(["git", "-C", str(repo), "-c", "user.name=Test",
                                         "-c", "user.email=test@example.invalid", *args],
                                        capture_output=True, text=True)
                if ok:
                    self.assertEqual(result.returncode, 0, result.stderr)
                return result

            git(origin, "init", "-qb", "main")
            path = origin / "tracked"
            path.write_text("base\n")
            git(origin, "add", ".")
            git(origin, "commit", "-qm", "base")
            base = git(origin, "rev-parse", "HEAD").stdout.strip()
            queue = "gh-readonly-queue/main/pr-1-fixture"
            git(origin, "checkout", "-qb", queue)
            path.write_text("group\n")
            (origin / "a\npath").write_text("clean\n")
            git(origin, "add", ".")
            git(origin, "commit", "-qm", "group")
            head = git(origin, "rev-parse", "HEAD").stdout.strip()

            def shell(repo, step, group_head=head, action_sha=head, **overrides):
                env = dict(os.environ, GIT_NO_REPLACE_OBJECTS="1", GITHUB_EVENT_NAME="merge_group",
                           GROUP_HEAD=group_head, GITHUB_SHA=action_sha, GUARD_RESULT="success",
                           PREFLIGHT_RESULT="success", RUN_CI="true", IS_LATEST="true")
                env.update(overrides)
                return subprocess.run(["bash", "-c", step["run"]], cwd=repo, env=env, capture_output=True)

            fetch = ("-c", "protocol.version=2", "fetch", "--no-tags", "--prune",
                     "--no-recurse-submodules", "--depth=1", "origin")
            for state in ("live", "pruned"):
                client = root / state
                client.mkdir()
                git(client, "init", "-q")
                git(client, "remote", "add", "origin", origin.as_uri())
                if state == "pruned":
                    git(origin, "checkout", "-q", "main")
                    git(origin, "branch", "-D", queue)
                self.assertEqual(shell(client, guard).returncode, 0)
                for wrong in ("", "0" * 40, "short", queue, base):
                    self.assertNotEqual(shell(client, guard, wrong).returncode, 0)
                for name in ("GUARD_RESULT", "PREFLIGHT_RESULT", "RUN_CI", "IS_LATEST"):
                    for invalid in ("", "failure", "skipped", "cancelled", "false"):
                        self.assertNotEqual(shell(client, guard, **{name: invalid}).returncode, 0)
                # Raw SHA refspec and detached checkout from the pinned action.
                git(client, *fetch, head)
                git(client, "checkout", "--progress", "--force", head)
                self.assertEqual(git(client, "rev-parse", "--is-shallow-repository").stdout.strip(), "true")
                checked = shell(client, scan)
                self.assertEqual(checked.returncode, 0, checked.stderr)
                self.assertNotEqual(shell(client, scan, base, base).returncode, 0)

            self.assertNotEqual(git(client, *fetch, "1" * 40, ok=False).returncode, 0)
            # Exit 1 only means "no matches" when Git produced no diagnostic.
            from shutil import which
            shim = root / "git"
            real_git = which("git")
            shim.write_text('#!/bin/sh\nif [ "$1" = grep ]; then echo unreadable >&2; exit 1; fi\n'
                            'exec "$REAL_GIT" "$@"\n')
            shim.chmod(0o755)
            self.assertNotEqual(shell(client, scan, PATH=str(root) + os.pathsep + os.environ["PATH"],
                                      REAL_GIT=real_git).returncode, 0)
            (client / "tracked").write_text("changed worktree\n")
            self.assertNotEqual(shell(client, scan).returncode, 0)
            git(client, "add", "tracked")
            self.assertNotEqual(shell(client, scan).returncode, 0)
            git(client, "reset", "--hard", head)
            for number, marker in enumerate(("<<<<<<< HEAD\n", "=======\n", ">>>>>>> other\n")):
                (client / "a\npath").write_text(marker)
                git(client, "add", ".")
                git(client, "commit", "-qm", f"marker {number}")
                marked = git(client, "rev-parse", "HEAD").stdout.strip()
                self.assertNotEqual(shell(client, scan, marked, marked).returncode, 0)
            (client / "a\npath").unlink()
            (client / "a\npath").symlink_to("=======")
            git(client, "add", ".")
            git(client, "commit", "-qm", "marker in symlink blob")
            marked = git(client, "rev-parse", "HEAD").stdout.strip()
            self.assertNotEqual(shell(client, scan, marked, marked).returncode, 0)
            (client / "tracked").write_text("clean locally but missing from object database\n")
            (client / "a\npath").unlink()
            git(client, "add", "-A")
            git(client, "commit", "-qm", "clean")
            clean = git(client, "rev-parse", "HEAD").stdout.strip()
            self.assertEqual(shell(client, scan, clean, clean).returncode, 0)
            blob = git(client, "rev-parse", "HEAD:tracked").stdout.strip()
            (client / ".git/objects" / blob[:2] / blob[2:]).unlink()
            self.assertNotEqual(shell(client, scan, clean, clean).returncode, 0)
