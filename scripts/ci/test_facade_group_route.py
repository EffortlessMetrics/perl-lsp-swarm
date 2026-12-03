"""Offline native-group fixtures for the actual facade job steps and Compile fan-in."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from uuid import uuid4

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_bytes())
JOBS = WORKFLOW["jobs"]


def step(job, name, jobs=JOBS):
    return next(s for s in jobs[job]["steps"] if s.get("name") == name)


class FacadeGroup(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.repo = self.tmp / "repo"
        self.repo.mkdir()
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.crate = "perl-route-" + uuid4().hex
        self.output = self.tmp / "output"
        self.event = self.tmp / "event.json"
        self.env = {k:v for k,v in os.environ.items() if not k.startswith("GIT_")}
        self.env.update(GIT_CONFIG_GLOBAL=str(self.tmp/"gitconfig"), GIT_CONFIG_NOSYSTEM="1",
                        GIT_ALLOW_PROTOCOL="file", GITHUB_EVENT_NAME="merge_group", GITHUB_RUN_ID="19",
                        GITHUB_RUN_ATTEMPT="1", GITHUB_EVENT_PATH=str(self.event), GITHUB_OUTPUT=str(self.output),
                        PYTHONPATH=str(ROOT), PYTHONDONTWRITEBYTECODE="1",
                        PATH=str(self.bin)+os.pathsep+os.environ["PATH"], FACADE_CRATE=self.crate)
        self.git("init", "-q")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        self.inventory = self.repo/".ci/public-api-baselines"
        self.inventory.mkdir(parents=True)
        self.listing = self.inventory/"ratchet-crates.txt"
        self.listing.write_text(self.crate+"\n")
        self.surface = self.inventory/(self.crate+".txt")
        self.surface.write_text("pub struct perl_provider::Export\n")
        for path in ("justfile", "Cargo.toml", "rust-toolchain.toml", "scripts/ci/public_api_filter.awk",
                     "scripts/ci/semver_pr_check.sh", "scripts/lib/cargo-toolchain-guard.sh"):
            dest = self.repo/path
            dest.parent.mkdir(exist_ok=True, parents=True)
            shutil.copyfile(ROOT/path,dest)
        self.base = self.commit()
        self.change("docs/example.md")
        self.head = self.commit()
        self.bind(self.base, self.head)

    def git(self,*args):
        return subprocess.check_output(["git",*args], cwd=self.repo, env=self.env, text=True).strip()

    def change(self,path):
        p=self.repo/path
        p.parent.mkdir(parents=True,exist_ok=True)
        p.write_text("changed\n")

    def commit(self):
        self.git("add","-A")
        self.git("commit","-qm","fixture")
        return self.git("rev-parse","HEAD")

    def bind(self,base,head,action="checks_requested"):
        self.env["GITHUB_SHA"]=head
        self.event.write_text(json.dumps(dict(action=action,merge_group=dict(base_sha=base,head_sha=head))))

    def run_step(self,job,name,success,jobs=JOBS,**env):
        self.output.write_text("")
        result=subprocess.run(["bash","-eo","pipefail","-c",step(job,name,jobs)["run"]],
                              cwd=self.repo,env=self.env|env,capture_output=True,text=True)
        self.assertEqual(result.returncode==0,success,(name,result.stdout,result.stderr))
        return self.output.read_text().strip()

    def scope(self,want):
        actual=self.run_step("semver-pr","Select semver from base and group inventories",want is not None)
        self.assertEqual(actual,"" if want is None else "selected="+str(want).lower())

    def test_events_and_real_edges(self):
        self.assertEqual(set(WORKFLOW[True]),{"pull_request","merge_group","workflow_dispatch"})
        for name in ("public-api-pr","semver-pr"):
            j=JOBS[name]
            self.assertEqual(j["if"],"github.event_name == 'merge_group'")
            self.assertNotIn("needs",j)
            checkout=j["steps"][0]
            self.assertEqual(checkout["with"]["ref"],"${{ github.sha }}")
            self.assertEqual(checkout["with"]["fetch-depth"],0)
            for s in [j,*j["steps"]]:
                self.assertNotIn("continue-on-error",s)
        api=JOBS["public-api-pr"]
        self.assertTrue(all("if" not in s for s in api["steps"]))
        self.assertEqual(api["outputs"]["tested_sha"],"${{ steps.ratchet.outputs.tested_sha }}")
        self.assertEqual(api["steps"][-1]["id"],"ratchet")
        compile=JOBS["check-all-targets"]
        self.assertIn("public-api-pr",compile["needs"])
        first=compile["steps"][0]
        self.assertNotIn("if",first)
        self.assertEqual(first["env"]["API_RESULT"],"${{ needs.public-api-pr.result }}")
        self.assertEqual(first["env"]["API_TESTED_SHA"],"${{ needs.public-api-pr.outputs.tested_sha }}")
        sj=JOBS["semver-pr"]["steps"]
        self.assertEqual([s.get("id") for s in sj[:2]], [None,"scope"])
        self.assertEqual(sj[2]["env"]["SELECTED"],"${{ steps.scope.outputs.selected }}")
        self.assertTrue(all(s.get("if")=="steps.scope.outputs.selected == 'true'" for s in sj[3:]))
        for selected,ok in [("true",True),("false",True),("",False),("unknown",False)]:
            self.run_step("semver-pr","Require a semver scope decision",ok,SELECTED=selected)

    def test_scope_for_actual_changes_including_removed_paths(self):
        self.scope(False)
        for path in ["crates/perl-provider-other/src/lib.rs","crates/perl-provider/src/lib.rs",
                     f"crates/{self.crate}/src/lib.rs"]:
            parent=self.git("rev-parse","HEAD")
            self.change(path)
            self.bind(parent,self.commit())
            self.scope("provider-other" not in path)
        parent=self.git("rev-parse","HEAD")
        self.git("mv",f"crates/{self.crate}/src/lib.rs","docs/moved")
        self.bind(parent,self.commit())
        self.scope(True)
        parent=self.git("rev-parse","HEAD")
        self.surface.write_text("pub struct perl_successor::Export\n")
        self.bind(parent,self.commit())
        self.scope(True)

    def test_sublime_scope_runs_the_existing_product_jobs_only_on_selected_groups(self):
        scope_step = "Select Sublime proofs on the checked-out group"
        cases = (("docs/example-new.md", "false", "false"),
                 ("Cargo.lock", "true", "false"),
                 ("xtask/src/main.rs", "false", "true"),
                 ("clients/sublime/odd path.py", "true", "true"))
        for path, host, package in cases:
            with self.subTest(path=path):
                base = self.git("rev-parse", "HEAD")
                self.change(path)
                self.bind(base, self.commit())
                self.assertEqual(self.run_step("public-api-pr", scope_step, True),
                                 f"host={host}\npackage={package}")
        base = self.git("rev-parse", "HEAD")
        self.git("mv", cases[-1][0], "docs/renamed")
        self.bind(base, self.commit())
        self.assertEqual(self.run_step("public-api-pr", scope_step, True),
                         "host=true\npackage=true")
        for lane, workflow in (("host", "sublime-real-host"), ("package", "sublime-package-contract")):
            caller = JOBS["sublime-" + lane]
            self.assertEqual(caller["uses"], f"./.github/workflows/{workflow}.yml")
            self.assertEqual(caller["needs"], "public-api-pr")
            output = "sublime_" + lane
            self.assertEqual(caller["if"],
                f"github.event_name == 'merge_group' && needs.public-api-pr.outputs.{output} == 'true'")
            self.assertEqual(JOBS["public-api-pr"]["outputs"][output],
                             "${{ steps.sublime.outputs." + lane + " }}")
            target = yaml.safe_load((ROOT / caller["uses"]).read_bytes())
            self.assertEqual(set(target[True]), {"workflow_call", "workflow_dispatch"})

    def test_sublime_scope_refuses_a_wrong_event_or_stale_subject_without_outputs(self):
        name = "Select Sublime proofs on the checked-out group"
        for env in ({"GITHUB_EVENT_NAME": "pull_request"}, {"GITHUB_SHA": self.base}):
            self.assertEqual(self.run_step("public-api-pr", name, False, **env), "")
        self.bind(self.base, self.head, action="destroyed")
        self.assertEqual(self.run_step("public-api-pr", name, False), "")

    def test_dap_scorecard_enters_from_the_group_or_its_existing_maintenance_routes(self):
        caller = JOBS["dap-scorecard"]
        scorecard = yaml.safe_load((ROOT / caller["uses"]).read_bytes())
        events = scorecard[True]
        self.assertEqual(set(events), {"push", "workflow_dispatch", "workflow_call"})
        self.assertEqual(events["push"]["branches"], ["main", "master"])
        declared = ROOT / ".ci/editor-clients/group-paths/dap-scorecard.paths"
        self.assertEqual(declared.read_text().splitlines(), events["push"]["paths"])
        self.assertEqual(scorecard["env"]["DAP_SCORECARD_CANDIDATE_SHA"], "${{ github.sha }}")
        contexts = scorecard["jobs"]
        self.assertEqual(list(contexts), ["scorecard"])
        job = contexts["scorecard"]
        self.assertNotIn("continue-on-error", job)
        by_name = {s["name"]: s for s in job["steps"]}
        build = by_name["Build exact perl-dap candidate"]
        self.assertEqual(build["run"], "cargo build -p perl-dap --bin perl-dap --locked")
        self.assertNotIn("if", build)
        self.assertNotIn("continue-on-error", by_name["Validate exact packet identity and evidence"])
        self.assertEqual(by_name["Upload exact scorecard packet"]["if"], "success()")
        self.assertEqual(by_name["Upload failed-run diagnostics"]["if"], "failure()")

    def test_pr_and_manual_verify_with_declared_native_needs(self):
        helper = Path("scripts/ci/editor_group_scope.py")
        (self.repo / helper).parent.mkdir(parents=True, exist_ok=True)
        (self.repo / helper).write_bytes((ROOT / helper).read_bytes())
        from scripts.ci.editor_group_scope import LANES

        windows = "corpus-windows-reparse-proof"
        verifier = "Verify selected editor workflow results on the checked-out group"
        native = {name: {"result": "skipped", "outputs": {}} for name in JOBS["merge-gate"]["needs"]}
        self.assertEqual(set(native).intersection(LANES), set(LANES) - {windows})
        # Only the selector and editor jobs are consumed. Every ordinary gate
        # dependency, including a red one, must survive the projection unchanged.
        native["check-all-targets"] = {"result": "failure", "outputs": {}}
        other = {k: v for k, v in native.items() if k not in LANES and k != "public-api-pr"}
        for event in ("pull_request", "workflow_dispatch"):
            def verify(needs, succeeds):
                return self.run_step("merge-gate", verifier, succeeds,
                                     GITHUB_EVENT_NAME=event, EDITOR_NEEDS=json.dumps(needs))

            for needs in (native, {**native, windows: {"result": "skipped"}}):
                output = verify(needs, True)
                self.assertEqual(json.loads(output.removeprefix("remaining_needs=")), other)
            for result in ("success", "failure", "cancelled", "in_progress"):
                verify({**native, windows: {"result": result}}, False)
            verify({k: v for k, v in native.items() if k != "vim-hermetic-host"}, False)

    def test_windows_reparse_proof_uses_group_or_manual_checkout(self):
        lane = "corpus-windows-reparse-proof"
        paths = (ROOT / ".ci/editor-clients/group-paths" / (lane + ".paths")).read_text().splitlines()
        self.assertEqual(set(paths), {"Cargo.lock", "Cargo.toml", "crates/perl-corpus/**",
                                     "xtask/src/publication_drift/**", ".github/workflows/" + lane + ".yml",
                                     ".github/actions/" + lane + "/action.yml"})
        group = yaml.safe_load((ROOT / ".github/workflows/ci-group.yml").read_bytes())
        self.assertEqual(group[True], {"merge_group": {"types": ["checks_requested"]}})
        workflow = yaml.safe_load((ROOT / (".github/workflows/" + lane + ".yml")).read_bytes())
        self.assertEqual(workflow[True], {"workflow_dispatch": None})
        leaf = workflow["jobs"]["windows-reparse-proof"]
        self.assertEqual(leaf["runs-on"], "windows-2022")
        direct = group["jobs"][lane]
        self.assertEqual(direct["steps"], leaf["steps"])
        self.assertEqual(direct["permissions"], {"contents": "read"})
        self.assertEqual(direct["env"], {"CARGO_TERM_COLOR": "never"})
        self.assertEqual(leaf["steps"][-1]["uses"], "./.github/actions/" + lane)
        action = yaml.safe_load((ROOT / ".github/actions" / lane / "action.yml").read_bytes())
        self.assertEqual(action["runs"]["using"], "composite")
        self.assertEqual(len(action["runs"]["steps"]), 3)
        verify = next(st for st in leaf["steps"] if st.get("name") == "Verify exact candidate checkout")
        self.assertEqual(verify["env"], {"GROUP_HEAD": "${{ github.event.merge_group.head_sha }}",
                                        "GROUP_ACTION": "${{ github.event.action }}"})
        for event, action, group_head, sha, ok in [
            ("merge_group", "checks_requested", self.head, self.head, True),
            ("workflow_dispatch", "", "", self.head, True),
            ("workflow_dispatch", "", "", self.base, False),
            ("merge_group", "checks_requested", self.head, self.base, False),
            ("merge_group", "checks_requested", self.base, self.head, False),
            ("merge_group", "checks_requested", self.base, self.base, False),
            ("merge_group", "checks_requested", "", self.head, False),
            ("merge_group", "unknown", self.head, self.head, False),
            ("pull_request", "opened", "", self.head, False),
        ]:
            with self.subTest(event=event, action=action, group_head=group_head, sha=sha):
                env = self.env | dict(GITHUB_EVENT_NAME=event, GROUP_ACTION=action, GROUP_HEAD=group_head, GITHUB_SHA=sha)
                result = subprocess.run(["bash", "-c", verify["run"]], cwd=self.repo, env=env, capture_output=True)
                self.assertEqual(result.returncode == 0, ok)

    def test_editor_routes_bind_source_paths_and_native_outcomes(self):
        from scripts.ci.editor_group_scope import LANES, POLICY

        group_jobs = yaml.safe_load((ROOT / ".github/workflows/ci-group.yml").read_bytes())["jobs"]

        def run_group_step(job, name, success, **env):
            return self.run_step(job, name, success, jobs=group_jobs, **env)

        shutil.copytree(ROOT / POLICY, self.repo / POLICY, dirs_exist_ok=True)
        initial = self.commit()
        selector = "Select editor workflows on the checked-out group"
        verifier = "Verify selected editor workflow results on the checked-out group"
        self.assertEqual(step("public-api-pr", selector, group_jobs)["id"], "editors")
        self.assertEqual(group_jobs["public-api-pr"]["outputs"]["editor_lanes"],
                         "${{ steps.editors.outputs.selected }}")
        verify_step = step("merge-gate", verifier, group_jobs)
        self.assertEqual(verify_step["env"]["EDITOR_NEEDS"], "${{ toJSON(needs) }}")
        self.assertEqual(verify_step["if"], "always()")
        linux = "vscode-current-source-linux-smoke"
        windows = "vscode-installed-first-hour-windows"
        for lane in LANES:
            caller = group_jobs[lane]
            self.assertIn(lane, group_jobs["merge-gate"]["needs"])
            self.assertEqual(caller["needs"], "public-api-pr")
            self.assertEqual(caller["if"], "github.event_name == 'merge_group' && "
                             f"fromJSON(needs.public-api-pr.outputs.editor_lanes)['{lane}'] == true")
            if lane == "corpus-windows-reparse-proof":
                self.assertEqual(caller["runs-on"], "windows-2022")
                continue
            self.assertEqual(caller["uses"], f"./.github/workflows/{lane}.yml")
            events = yaml.safe_load((ROOT / caller["uses"]).read_bytes())[True]
            self.assertIn("workflow_call", events)
            if lane == windows:
                self.assertEqual(set(events), {"workflow_call"})
            else:
                self.assertIn("workflow_dispatch", events)
            self.assertNotIn("pull_request", events)
        for path, want in [
            ("docs/unrelated.md", []),
            ("crates/perl-dap/tests/dap_packaging_tests.rs", ["dap-scorecard", "ux-regression-gate", "dap-editor-transport", "vim-hermetic-host", linux, windows]),
            ("scripts/ci/dap_scorecard_packet.py", ["dap-scorecard"]),
            ("scripts/ci/dap_scorecard_packet.py.bak", []),
            ("xtask/src/main.rs", ["dap-scorecard", "ux-regression-gate", "vim-hermetic-host", "zed-integration-candidate",
                                   "emacs-train-context-contract", "emacs-train-packet-contract"]),
            ("crates/perl-lsp-perltidy/src/lib.rs", ["ux-regression-gate", "vim-hermetic-host", linux, windows]),
            ("vscode-extension/src/debugAdapter.ts", ["ux-regression-gate", "vscode-managed-binary-smoke", linux, windows, "dap-editor-transport"]),
            ("vscode-extension/package-lock.json", ["ux-regression-gate", "vscode-managed-binary-smoke", linux, windows, "vscode-prebuilt-payload-adapter"]),
            (".github/actions/corpus-windows-reparse-proof/action.yml", ["corpus-windows-reparse-proof"]),
            ("scripts/ci/qualified_definition_protocol_probe.py", [windows]),
            ("Cargo.lock", ["dap-scorecard", "vim-hermetic-host", linux, windows, "corpus-windows-reparse-proof"]),
            ("xtask/src/publication_drift/nested/example.rs", ["vim-hermetic-host", "corpus-windows-reparse-proof"]),
            ("scripts/ci/qualified_definition_protocol_probe.py.bak", []),
            (".github/workflows/ci.yml", list(LANES)),
        ]:
            with self.subTest(path=path):
                base = self.git("rev-parse", "HEAD")
                self.change(path)
                head = self.commit()
                self.bind(base, head)
                selected = run_group_step("public-api-pr", selector, True).removeprefix("selected=")
                self.assertEqual(json.loads(selected), {lane: lane in want for lane in LANES})
                needs = {lane: {"result": "success" if lane in want else "skipped"} for lane in LANES}
                subject = f"{base}:{head}:{self.env['GITHUB_RUN_ID']}:{self.env['GITHUB_RUN_ATTEMPT']}"
                needs["public-api-pr"] = {"result": "success", "outputs": {
                    "tested_sha": head, "editor_lanes": selected, "perimeter_subject": subject}}
                if "corpus-windows-reparse-proof" in want:
                    needs["corpus-windows-reparse-proof"]["outputs"] = {"group_subject": subject}
                    for result in ("failure", "cancelled", "skipped", None):
                        changed = needs.copy()
                        if result is None:
                            del changed["corpus-windows-reparse-proof"]
                        else:
                            changed["corpus-windows-reparse-proof"] = {"result": result}
                        run_group_step("merge-gate", verifier, False, EDITOR_NEEDS=json.dumps(changed))
                original = {"check-all-targets": {"result": "failure"}, "unexpected": {"result": "cancelled"}}
                needs.update(original)
                forwarded = run_group_step("merge-gate", verifier, True, EDITOR_NEEDS=json.dumps(needs))
                self.assertEqual(json.loads(forwarded.removeprefix("remaining_needs=")), original)
        # A rerun can retain successful native needs from an earlier attempt.
        # Reject either borrowed selector or Windows proof, even on the same G.
        for lane, key in [("public-api-pr", "perimeter_subject"), ("corpus-windows-reparse-proof", "group_subject")]:
            for wrong in [None, "", f"{initial}:{head}:19:1", f"{base}:{initial}:19:1",
                          f"{base}:{head}:18:1", f"{base}:{head}:19:2"]:
                row = needs[lane]
                outputs = dict(row["outputs"])
                if wrong is None:
                    del outputs[key]
                else:
                    outputs[key] = wrong
                changed = {**needs, lane: {**row, "outputs": outputs}}
                run_group_step("merge-gate", verifier, False, EDITOR_NEEDS=json.dumps(changed))
        run_group_step("merge-gate", verifier, False, GITHUB_RUN_ATTEMPT="2", EDITOR_NEEDS=json.dumps(needs))
        # Every lane is selected on a caller change. Refuse a failed, omitted or skipped callee.
        for lane in LANES:
            for result in ["failure", "cancelled", "skipped", None]:
                altered = dict(needs)
                if result is None:
                    del altered[lane]
                else:
                    altered[lane] = {"result": result}
                run_group_step("merge-gate", verifier, False, EDITOR_NEEDS=json.dumps(altered))
        for key, value in [("tested_sha", initial), ("editor_lanes", "[]"), ("editor_lanes", "")]:
            outputs = {**needs["public-api-pr"]["outputs"], key: value}
            altered = {**needs, "public-api-pr": {"result": "success", "outputs": outputs}}
            run_group_step("merge-gate", verifier, False, EDITOR_NEEDS=json.dumps(altered))
        manual = {lane: {"result": "skipped"} for lane in (*LANES, "public-api-pr")}
        manual.update(original)
        forwarded = run_group_step("merge-gate", verifier, True, GITHUB_EVENT_NAME="workflow_dispatch",
                                  EDITOR_NEEDS=json.dumps(manual))
        self.assertEqual(json.loads(forwarded.removeprefix("remaining_needs=")), original)
        forwarded_pr = run_group_step("merge-gate", verifier, True, GITHUB_EVENT_NAME="pull_request",
                                     EDITOR_NEEDS=json.dumps(manual))
        self.assertEqual(json.loads(forwarded_pr.removeprefix("remaining_needs=")), original)
        leaked = {**manual, "ux-regression-gate": {"result": "success"}}
        run_group_step("merge-gate", verifier, False, GITHUB_EVENT_NAME="pull_request",
                      EDITOR_NEEDS=json.dumps(leaked))
        manual[LANES[0]] = {"result": "success"}
        run_group_step("merge-gate", verifier, False, GITHUB_EVENT_NAME="workflow_dispatch",
                      EDITOR_NEEDS=json.dumps(manual))
        base = self.git("rev-parse", "HEAD")
        self.git("mv", "crates/perl-lsp-perltidy/src/lib.rs", "docs/renamed")
        self.bind(base, self.commit())
        selected = run_group_step("public-api-pr", selector, True).removeprefix("selected=")
        self.assertEqual(json.loads(selected), {lane: lane in {"ux-regression-gate", "vim-hermetic-host", linux, windows} for lane in LANES})
        for env in ({"GITHUB_EVENT_NAME": "pull_request"}, {"GITHUB_SHA": base}):
            self.assertEqual(run_group_step("public-api-pr", selector, False, **env), "")
        self.bind(base, self.git("rev-parse", "HEAD"), action="destroyed")
        self.assertEqual(run_group_step("public-api-pr", selector, False), "")
        base = self.git("rev-parse", "HEAD")
        (self.repo / POLICY / "vim-hermetic-host.paths").unlink()
        self.bind(base, self.commit())
        self.assertEqual(run_group_step("public-api-pr", selector, False), "")

    def test_invalid_subjects_refuse_both_rails(self):
        tree=self.git("rev-parse","HEAD^{tree}")
        self.git("tag","-a","base-tag",self.base,"-m","tag")
        for base,head,action in [("0"*40,self.head,"checks_requested"),(self.head,self.head,"checks_requested"),
                                 (tree,self.head,"checks_requested"),("invalid",self.head,"checks_requested"),
                                 (self.git("rev-parse","base-tag"),self.head,"checks_requested"),
                                 (self.base,self.base,"checks_requested"),(self.base,self.head,"destroyed")]:
            self.bind(base,head,action)
            self.scope(None)
            self.run_step("public-api-pr","Verify tested candidate identity",False)
        self.bind(self.base,self.head)
        self.env["GITHUB_SHA"]=self.base
        self.scope(None)
        self.run_step("public-api-pr","Verify tested candidate identity",False)

    def test_both_inventories_must_be_readable_and_complete(self):
        self.surface.unlink()
        bad=self.commit()
        self.bind(self.base,bad)
        self.scope(None)
        self.surface.write_text("pub struct perl_provider::Export\n")
        self.bind(bad,self.commit())
        self.scope(None)
        for contents in ("",self.crate+"\n"+self.crate+"\n","unsafe/entry\n"):
            self.listing.write_text(contents)
            self.bind(self.base,self.commit())
            self.scope(None)
        self.listing.write_text(self.crate+"\n")
        self.surface.write_text("unusable surface\n")
        self.bind(self.base,self.commit())
        self.scope(None)
        self.surface.write_bytes(b"\xff")
        self.bind(self.base,self.commit())
        self.scope(None)
        self.listing.unlink()
        self.bind(self.base,self.commit())
        self.scope(None)

    def executable(self,path,script):
        path.write_text("#!/bin/bash\nset -eu\n"+script+"\n")
        path.chmod(0o755)

    def test_release_comparison_uses_canonical_commit_and_propagates_breaks(self):
        remote=self.tmp/"releases.git"
        self.git("init","--bare","-q",str(remote))
        self.git("config","--global",f"url.{remote.as_uri()}.insteadOf",
                 "https://github.com/EffortlessMetrics/perl-lsp.git")
        self.executable(self.bin/"cargo", """
if [[ $* == --version ]]; then echo 'cargo 1.100.0'; exit 0; fi
[[ $* == "semver-checks check-release -p $FACADE_CRATE --baseline-rev $EXPECTED_BASE" ]]
echo invoked >> "$TRACE"
exit "$COMPARISON_EXIT"
""")
        trace=self.tmp/"trace"
        def compare(ok,code=0):
            self.run_step("semver-pr","Compare API-ratcheted crates with the canonical release",ok,
                          EXPECTED_BASE=self.base,TRACE=str(trace),COMPARISON_EXIT=str(code))
        self.git("tag","v99.0.0",self.head)  # A local tag cannot supply a canonical baseline.
        compare(False)
        self.assertFalse(trace.exists())
        self.git("push",str(remote),self.base+":refs/tags/v2.10.0",self.head+":refs/tags/v2.9.0")
        compare(True)
        compare(False,1)
        self.assertEqual(trace.read_text().splitlines(),["invoked","invoked"])
        self.git("push",str(remote),":refs/tags/v2.10.0",":refs/tags/v2.9.0")
        compare(False)
        self.assertEqual(len(trace.read_text().splitlines()),2)

    def test_actual_api_recipe_and_compile_fan_in(self):
        # Only the expensive tool output is simulated. The real just recipe folds and diffs both sides.
        self.executable(self.bin/"cargo-public-api","exit 94")
        self.executable(self.bin/"rustc","echo fixture-rustdoc")
        self.executable(self.repo/"scripts/cargo-safe", """
[[ $* == "public-api -p $FACADE_CRATE --simplified" ]]
case "$API_MODE" in
    good) cat ".ci/public-api-baselines/$FACADE_CRATE.txt";;
    drift) echo 'pub struct perl_provider::Changed';;
    error) exit 77;;
esac
""")
        for mode in ("good","drift","error"):
            try:
                receipt=self.run_step("public-api-pr","Check public API surface (.ci/public-api-baselines/ratchet-crates.txt)",
                                      mode=="good",API_MODE=mode)
                self.assertEqual(receipt,"tested_sha="+self.head if mode=="good" else "")
            finally:
                for suffix in ("raw","err","current","baseline","diff"):
                    Path("/tmp",f"{self.crate}-{suffix}.txt").unlink(missing_ok=True)
        for status,sha,ok in [("success",self.head,True),("failure",self.head,False),("cancelled",self.head,False),
                              ("skipped",self.head,False),("",self.head,False),("success",self.base,False),
                              ("success","",False)]:
            self.run_step("check-all-targets","Require cheap prerequisite proof",ok,EVENT_NAME="merge_group",
                          API_RESULT=status,API_TESTED_SHA=sha,CONFLICT_RESULT="success",FORMAT_RESULT="success")
        self.run_step("check-all-targets","Require cheap prerequisite proof",True,EVENT_NAME="workflow_dispatch",
                      API_RESULT="skipped",API_TESTED_SHA="",CONFLICT_RESULT="success",FORMAT_RESULT="success")
