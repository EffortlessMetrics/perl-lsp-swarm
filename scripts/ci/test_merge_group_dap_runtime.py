"""Exercise DAP runtime evidence with controlled Cargo and real child processes."""
import contextlib
import importlib.util
import json
import itertools
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SPEC = importlib.util.spec_from_file_location("dap_runtime", Path(__file__).with_name("merge_group_dap_runtime.py"))
dap = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(dap)

FAKE_CARGO = """#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys
root = pathlib.Path.cwd()
metadata = json.loads((root / "metadata.json").read_text())
pkg = metadata["packages"][0]
target = pathlib.Path(metadata["target_directory"])
argv = sys.argv[1:]
if argv == ["metadata", "--locked", "--no-deps", "--format-version", "1"]:
    print(json.dumps(metadata))
elif argv == ["build", "--locked", "-p", "perllsp"]:
    server=target/"debug/perllsp"
    server.parent.mkdir(parents=True)
    server.write_text("#!/bin/sh\\nexit 0\\n")
    server.chmod(0o700)
else:
    assert argv[:6] == ["test","--locked","-p","perl-dap","--no-fail-fast","--message-format=json-render-diagnostics"]
    assert os.environ["PERL_LSP_DAP_REQUIRE_PERL"] == "1"
    assert pathlib.Path(os.environ["PERL_LSP_BIN"]).is_file()
    args = argv[6:]
    extra = args[:2] == ["--features","test-helpers"]
    if extra: args = args[2:]
    assert args[::2] == ["--test"] * len(args[1::2])
    names = args[1::2]
    defaults = set(json.loads((root/"expected.json").read_text()))
    assert set(names) == ({t["name"] for t in pkg["targets"] if t["kind"]==["test"]} - defaults if extra else defaults)
    mode=os.environ.get("DAP_TEST_CONTROL", "")
    for index, name in enumerate(names):
        exe = target/name
        exe.write_text("#!/bin/sh\\n" + ("exit 3" if mode=="red" and not index else "exit 0") + "\\n")
        exe.chmod(0o700)
        witness = os.environ["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER"]
        if mode != "compile-only":
            subprocess.run([witness,str(exe)],check=True)
        if mode=="canceled" and not index: sys.exit(130)
        if mode=="missing-artifact" and not index: continue
        print(json.dumps({"reason":"compiler-artifact","package_id":pkg["id"] if mode!="foreign" else "other",
            "target":{"name":name,"kind":["test"]},"profile":{"test":True},"executable":str(exe)}))
"""

class RuntimeTests(unittest.TestCase):
    def run_cargo_fixture(self, mode="", source_metadata=None):
        with tempfile.TemporaryDirectory() as tmp, contextlib.chdir(tmp):
            root=Path(tmp)
            if source_metadata:
                package=next(p for p in source_metadata["packages"] if p["name"]=="perl-dap").copy()
            else:
                package={"name":"perl-dap","id":"fixture#perl-dap","features":{"default":["a"],"a":["b"]},
                         "targets":[{"name":"first","kind":["test"]},{"name":"second","kind":["test"],"required-features":["b"]},
                                    {"name":"disabled","kind":["test"],"required-features":["test-helpers"]}]}
            package["manifest_path"]=str(root/"crates/perl-dap/Cargo.toml")
            selected=dap.default_targets(package)
            metadata={"packages":[package],"workspace_members":[package["id"]],"target_directory":str(root/"target")}
            (root/"metadata.json").write_text(json.dumps(metadata))
            (root/"expected.json").write_text(json.dumps(selected))
            cargo=root/"cargo";cargo.write_text(FAKE_CARGO);cargo.chmod(0o700)
            with mock.patch.dict(os.environ,PATH=str(root)+os.pathsep+os.environ["PATH"],DAP_TEST_CONTROL=mode):
                dap.execute(root)
            return selected

    def test_execution(self):
        self.assertEqual(self.run_cargo_fixture(),["first","second"])

    def test_no_silent_omission(self):
        for mode in ("red","canceled","compile-only","missing-artifact","foreign"):
            with self.subTest(mode=mode), self.assertRaises((ValueError,subprocess.CalledProcessError)):
                self.run_cargo_fixture(mode)

    def test_group_selector_and_refusals(self):
        with tempfile.TemporaryDirectory() as tmp:
            outside=Path(tmp); repo=outside/"repo";repo.mkdir()
            with contextlib.chdir(repo):
                def git(*args):
                    return subprocess.check_output(["git", "-c","user.name=fixture","-c","user.email=f@invalid",*args],text=True).strip()
                git("init","-q")
                (repo/"README.md").write_text("base\n");git("add",".");git("commit","-qm","base");base=git("rev-parse","HEAD")
                d=repo/"crates/perl-dap";d.mkdir(parents=True);(d/"changed").write_text("G\n")
                pkg={"name":"perl-dap","id":"native-fixture","manifest_path":str(d/"Cargo.toml"),
                     "features":{"default":[]},"targets":[{"name":"backend_error_class","kind":["test"]}]}
                (repo/"metadata.json").write_text(json.dumps({"workspace_members":[pkg["id"]],"packages":[pkg],"target_directory":str(repo/"target")}))
                (repo/"expected.json").write_text(json.dumps(["backend_error_class"]))
                cargo=repo/"cargo"; cargo.write_text(FAKE_CARGO);cargo.chmod(0o700)
                git("add",".");git("commit","-qm","group");head=git("rev-parse","HEAD")
                ref="refs/heads/gh-readonly-queue/main/group-fixture"
                event={"action":"checks_requested","merge_group":{"head_sha":head,"base_sha":base,
                       "head_ref":ref,"base_ref":"refs/heads/main"}}
                payload=outside/"event";payload.write_text(json.dumps(event));out=outside/"out"
                env={"GITHUB_EVENT_NAME":"merge_group","GITHUB_EVENT_PATH":str(payload),"GITHUB_SHA":head,
                     "GITHUB_RUN_ID":"17","GITHUB_RUN_ATTEMPT":"2","GITHUB_REF":ref,"GITHUB_OUTPUT":str(out)}
                with mock.patch.dict(os.environ,env):
                    dap.main("--select")
                    self.assertEqual(out.read_text().splitlines(),["selected=true",f"subject={base}:{head}:17:2"])
                    identity=f"{base}:{head}:17:2"
                    with mock.patch.dict(os.environ, DAP_SELECTION_SUBJECT=identity,PATH=str(repo)+os.pathsep+os.environ["PATH"]):
                        out.write_text("")
                        dap.main("--execute")
                        self.assertEqual(out.read_text(), "subject="+identity+"\n")
                    with mock.patch.dict(os.environ,DAP_SELECTION_SUBJECT=f"{base}:{head}:17:1"), self.assertRaises(ValueError):
                        dap.main("--execute")
                    for key,value in [("base_ref","refs/heads/dev"),("head_ref","refs/heads/wrong"),("head_sha",base)]:
                        payload.write_text(json.dumps({**event,"merge_group":{**event["merge_group"],key:value}}))
                        with self.subTest(key=key),self.assertRaises(ValueError):
                            dap.main("--select")
                    payload.write_text(json.dumps({**event,"action":"destroyed"}))
                    with self.assertRaises(ValueError): dap.main("--select")

    def test_protected_prose_workflow_entry(self):
        import shutil
        import textwrap
        root = Path(__file__).resolve().parents[2]
        workflow = (root / ".github/workflows/ci-group.yml").read_text()
        selection = workflow.split("        id: dap_scope\n", 1)[1].split("        run: |\n", 1)[1]
        shell = textwrap.dedent("\n".join(itertools.takewhile(
            lambda line: line.startswith("          "), selection.splitlines())))

        with tempfile.TemporaryDirectory() as tmp:
            outside = Path(tmp)
            repo = outside / "repo"
            repo.mkdir()
            def git(*args):
                return subprocess.check_output(["git", "-c", "user.name=fixture", "-c", "user.email=f@invalid",
                                                *args], cwd=repo, text=True).strip()

            def commit(message):
                git("add", "-A")
                git("commit", "-qm", message)
                return git("rev-parse", "HEAD")

            git("init", "-q")
            proof = repo / "scripts/ci"
            proof.mkdir(parents=True)
            for file in ("required_merge_group_suites.py", "merge_group_dap_runtime.py"):
                shutil.copyfile(root / "scripts/ci" / file, proof / file)
            note = repo / os.fsdecode(dap.FIELD_NOTE)
            note.parent.mkdir(parents=True)
            note.write_text("original field note\n")
            product = repo / "crates/perl-dap/src/lib.rs"
            product.parent.mkdir(parents=True)
            product.write_text("original product\n")
            base = commit("protected main")
            tracking = "refs/remotes/origin/main"
            git("update-ref", tracking, base)
            note.write_text("edited field note\n")
            note_head = commit("one ordinary prose edit")
            queue = "refs/heads/gh-readonly-queue/main/group-fixture"
            gh = outside / "gh"
            gh.write_text('#!/bin/sh\n'
                          'test "$GH_TOKEN" = fixture && test "$*" = "api --hostname github.com '
                          'repos/EffortlessMetrics/perl-lsp-swarm/branches/main" || exit 3\n'
                          'test "$READER_STATUS" = 0 || exit 2\n'
                          'cat "$BRANCH_FIXTURE"\n')
            gh.chmod(0o700)
            live = {"name": "main", "protected": True, "commit": {"sha": base}}
            real_repo = {"id": 1244101844, "full_name": dap.REPOSITORY}

            def replay(expected, event_base=base, branch=live, event_repo=real_repo,
                       group_changes=None, reader_status=0):
                head = git("rev-parse", "HEAD")
                group = {"base_sha": event_base, "head_sha": head,
                         "base_ref": "refs/heads/main", "head_ref": queue}
                group.update(group_changes or {})
                payload = outside / "event"
                payload.write_text(json.dumps({"action": "checks_requested", "repository": event_repo,
                                               "merge_group": group}))
                fixture = outside / "branch"
                fixture.write_text(json.dumps(branch) if not isinstance(branch, str) else branch)
                out = outside / "output"
                out.write_text("")
                env = dict(os.environ, PATH=str(outside) + os.pathsep + os.environ["PATH"],
                           GITHUB_EVENT_NAME="merge_group", GITHUB_EVENT_PATH=str(payload),
                           GITHUB_SHA=head, GITHUB_REF=queue, GITHUB_REPOSITORY=dap.REPOSITORY,
                           GITHUB_RUN_ID="17", GITHUB_RUN_ATTEMPT="2", GITHUB_OUTPUT=str(out),
                           RUNNER_TEMP=tmp, GH_TOKEN="fixture", READER_STATUS=str(reader_status),
                           BRANCH_FIXTURE=str(fixture), DAP_PROTECTED_MAIN_SHA=base)
                result = subprocess.run(["bash", "-c", shell], cwd=repo, env=env, capture_output=True)
                if expected is None:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(out.read_text(), "")
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(out.read_text().splitlines(),
                                     [f"selected={expected}", f"subject={event_base}:{head}:17:2"])

            replay("false")
            for invalid in ({"name": "main", "protected": False, "commit": {"sha": base}},
                            {**live, "name": "other"}, {**live, "commit": {"sha": note_head}},
                            None, "broken json"):
                with self.subTest(branch=invalid):
                    replay("true", branch=invalid)
            replay("true", reader_status=1)
            replay("true", event_repo={**real_repo, "id": 1})
            for wrong in ({"base_ref": "refs/heads/dev"}, {"head_ref": queue + "-old"}, {"head_sha": base}):
                replay(None, group_changes=wrong)
            git("update-ref", "-d", tracking)
            replay("true")
            git("update-ref", tracking, note_head)
            replay("true")
            git("update-ref", tracking, base)
            note.write_text("dirty\n")
            replay(None)

            for case in ("rename", "delete", "binary", "symlink", "executable", "mixed", "unknown"):
                with self.subTest(case=case):
                    git("reset", "--hard", note_head)
                    git("clean", "-fdq")
                    if case == "rename":
                        note.rename(note.with_name("other.md"))
                    elif case == "delete":
                        note.unlink()
                    elif case == "binary":
                        note.write_bytes(b"bad\0data")
                    elif case == "symlink":
                        note.unlink()
                        note.symlink_to("other.md")
                    elif case == "executable":
                        note.chmod(0o755)
                    elif case == "mixed":
                        product.write_text("product edit\n")
                    else:
                        (repo / "new-input").write_text("unknown\n")
                    commit(case)
                    replay("true")

            git("reset", "--hard", base)
            product.write_text("queued predecessor changes product\n")
            predecessor = commit("admitted predecessor")
            note.write_text("one more note after product\n")
            commit("field-note tip")
            replay("true", event_base=predecessor)
            # Even a poisoned local main reference pointing at that predecessor
            # cannot overrule the authenticated protected branch.
            git("update-ref", tracking, predecessor)
            replay("true", event_base=predecessor)

    def test_required_disposition_shell(self):
        import textwrap
        workflow=(Path(__file__).resolve().parents[2]/".github/workflows/ci-group.yml").read_text()
        name="      - name: Require the exact group DAP disposition\n"
        step=workflow.split(name,1)[1].split("        run: |\n",1)[1]
        shell=textwrap.dedent("\n".join(itertools.takewhile(lambda line:line.startswith("          "),step.splitlines())))
        subject=f"{'a'*40}:{'b'*40}:17:2"
        def run(selected,job,result,stamp,semver="success",selection_stamp=subject):
            env=dict(os.environ,SELECTOR=json.dumps({"result":result,"outputs":{"dap_selected":selected,"dap_subject":selection_stamp}}),
                     DAP=json.dumps({"result":job,"outputs":{"subject":stamp}}),SUBJECT=subject,SEMVER=semver)
            with tempfile.NamedTemporaryFile() as output:
                env["GITHUB_OUTPUT"] = output.name
                code = subprocess.run(["bash", "-c", shell], env=env).returncode
                self.assertEqual(output.read().decode(), f"subject={subject}\n" if code == 0 else "")
                return code
        self.assertEqual(run("true","success","success",subject),0)
        self.assertEqual(run("false","skipped","success",""),0)
        for selected,job,result,stamp in [("true","skipped","success",""),("true","cancelled","success",subject),
                ("true","success","cancelled",subject),("true","failure","success",subject),
                ("","success","success",subject),("false","success","success",subject),
                ("true","success","success",subject[:-1]+"1")]:
            self.assertNotEqual(run(selected,job,result,stamp),0)
        self.assertNotEqual(run("true","success","success",subject,semver="failure"),0)
        self.assertNotEqual(run("false","skipped","success","",selection_stamp=""),0)
