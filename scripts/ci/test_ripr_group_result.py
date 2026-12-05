"""Native group RIPR output contract including bounded, same-attempt recovery."""

import ast
import copy
import json
import os
import re
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/ci/ripr_group_result.py"
WORKFLOWS = ROOT / ".github/workflows"


def job(result, **outputs):
    return {"result": result, "outputs": outputs}


def phase_value(source, **contexts):
    """Interpret only the scalar predicates and display-name operators used by RIPR."""
    if source.startswith("${{") and source.endswith("}}"):
        source = source[3:-2]
    # Preserve quoted literals while translating dotted Actions keys (including
    # hyphenated job IDs) and logical operators into a restricted expression tree.
    def token(match):
        word = match.group(0)
        if word.startswith("'"):
            return word
        if "." in word:
            root, *keys = word.split(".")
            return root + "".join(f"[{key!r}]" for key in keys)
        return {"&&": " and ", "||": " or ", "true": "True", "false": "False"}.get(word, word)

    translated = re.sub(r"'[^']*'|[A-Za-z_][\w-]*(?:\.[\w-]+)*|&&|\|\|", token, source)
    def visit(node):
        if isinstance(node, ast.Constant) and type(node.value) in (str, bool, int):
            return node.value
        if isinstance(node, ast.Name):
            return contexts[node.id]
        if isinstance(node, ast.Subscript) and isinstance(node.slice, ast.Constant):
            parent = visit(node.value)
            return parent.get(node.slice.value) if isinstance(parent, dict) else None
        if isinstance(node, ast.Compare) and len(node.ops) == 1 and isinstance(node.ops[0], (ast.Eq, ast.NotEq)):
            left, right = visit(node.left), visit(node.comparators[0])
            if isinstance(left, str) and isinstance(right, str):
                left, right = left.casefold(), right.casefold()
            elif left is None and isinstance(right, bool):
                left = False  # Actions compares null and booleans numerically.
            return (left == right) == isinstance(node.ops[0], ast.Eq)
        if isinstance(node, ast.BoolOp):
            for part in node.values:
                result = visit(part)
                if bool(result) == isinstance(node.op, ast.Or):
                    break
            return result
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and not node.keywords:
            if node.func.id == "format" and len(node.args) == 2 and visit(node.args[0]) == "codex/19326-native-queue-bootstrap-{0}":
                return "codex/19326-native-queue-bootstrap-" + str(visit(node.args[1]))
            if node.func.id == "always" and not node.args:
                return True
            if node.func.id == "format" and len(node.args) == 3 and visit(node.args[0]) == "{0}/.github/workflows/ci-group.yml@{1}":
                return f"{visit(node.args[1])}/.github/workflows/ci-group.yml@{visit(node.args[2])}"
        raise AssertionError(f"unsupported RIPR expression: {source}")

    return visit(ast.parse("(" + translated + ")", mode="eval").body)


class GroupResult(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        git = lambda *args: subprocess.check_output(["git", "-C", str(self.repo), *args], text=True).strip()
        git("init", "--quiet")
        def commit(message):
            git("-c", "user.name=test", "-c", "user.email=test@example.invalid", "commit", "--allow-empty", "-qm", message)
            return git("rev-parse", "HEAD")
        base, head = commit("B"), commit("G")
        self.subject = f"{base}:{head}:234:1"
        ref = "refs/heads/gh-readonly-queue/main/pr-12-" + base
        repository = "EffortlessMetrics/perl-lsp-swarm"
        event = {"action": "checks_requested", "merge_group": {
            "base_sha": base, "head_sha": head, "base_ref": "refs/heads/main", "head_ref": ref}}
        (self.repo / "event.json").write_text(json.dumps(event))
        self.env = {**os.environ, "GITHUB_EVENT_PATH": str(self.repo / "event.json"), "GITHUB_EVENT_NAME": "merge_group",
                    "GITHUB_SHA": head, "GITHUB_REPOSITORY": repository, "GITHUB_REPOSITORY_ID": "1244101844",
                    "GITHUB_REF": ref, "GITHUB_WORKFLOW_SHA": head, "GITHUB_RUN_ID": "234", "GITHUB_RUN_ATTEMPT": "1",
                    "GITHUB_WORKFLOW_REF": f"{repository}/.github/workflows/ci-group.yml@{ref}",
                    "GITHUB_OUTPUT": str(self.repo / "outputs")}
        self.group = yaml.safe_load((WORKFLOWS / "ci-group.yml").read_bytes())["jobs"]
        self.workflow = yaml.safe_load((WORKFLOWS / "ripr.yml").read_bytes())
        self.lanes = {"route-ripr": job("success",target="github",reason="native_group_github_hosted"),
                      "ripr-selfhosted": job("skipped"), "ripr-github": job("success"), "ripr-fallback": job("skipped")}
        self.classification = {"classification": "infra-no-proof", "lane_job_id": "920", "head_sha": head,
                               "router_target": "github", "lane_name": "RIPR proof / ripr+ on GitHub Hosted",
                               "run_id": "234", "run_attempt": "1", "evidence": "api-evidence"}
        data = self.repo / "target/receipts/quality/quality-gate-ripr.json"
        data.parent.mkdir(parents=True)
        data.write_bytes(b'{"controlled":"quality gate bytes"}\n')

    def command(self, cli, ok=True, **env):
        out = self.repo / "outputs"
        out.write_text("")
        run = subprocess.run(["python3", str(SCRIPT), cli], env={**self.env, **env}, cwd=self.repo,
                             text=True, capture_output=True)
        self.assertEqual(run.returncode == 0, ok, (cli, run.stdout, run.stderr))
        return dict(row.split("=", 1) for row in out.read_text().splitlines())

    def success(self, role="primary"):
        outputs = self.command("lane", PROOF_PASS=role, QUALITY_OUTCOME="success", UPLOAD_OUTCOME="success",
                               ARTIFACT_ID="139")
        needs = copy.deepcopy(self.lanes)
        needs["ripr-github"]["outputs"]["group_receipt"] = outputs["receipt"]
        native = self.command("emit", PROOF_PASS=role, ANALYSIS_NEEDS=json.dumps(needs), DECISION="success")
        return job("success", terminal="success", seed="skipped", **native)

    def eviction(self, ok=True, **changes):
        rows = {**self.classification, **changes}
        (self.repo / "ripr-gate-classification.env").write_text("".join(f"{k}={v}\n" for k,v in rows.items()))
        needs = {**self.lanes, "ripr-github": job("failure")}
        out = self.command("infra", ok, ANALYSIS_NEEDS=json.dumps(needs), ARTIFACT_ID="881")
        return job("failure", terminal="failure", seed="skipped",
                   recovery=out.get("recovery", ""), recovery_subject=out.get("subject", ""))

    def verify(self, one, two, ok=True, **env):
        return self.command("verify", ok, RIPR_NEEDS=json.dumps({"ripr-proof": one, "ripr-recovery": two}), **env)

    def test_primary_and_bounded_recovery(self):
        self.assertEqual(self.verify(self.success(), job("skipped")), {"subject": self.subject})
        self.assertEqual(self.verify(self.eviction(), self.success("recovery")), {"subject": self.subject})

    def test_wrong_class_artifact_or_lane_never_authorizes(self):
        for field, value in [("classification", "ripr-failure"), ("classification", "cancelled-no-verdict"),
                             ("classification","configured-timeout-no-proof"), ("run_attempt","2"), ("run_id","1"),
                             ("head_sha","f"*40), ("lane_job_id","unknown"), ("lane_name", "ripr+ on GitHub Hosted"),
                             ("evidence","unavailable")]:
            with self.subTest(field=field, value=value):
                self.eviction(False, **{field:value})

    def test_actor_and_attempt_binding(self):
        good, skip = self.success(), job("skipped")
        for key,value in {"GITHUB_EVENT_NAME":"workflow_dispatch", "GITHUB_SHA":"f"*40,
                          "GITHUB_RUN_ATTEMPT":"2", "GITHUB_WORKFLOW_REF":"unrelated",
                          "GITHUB_REPOSITORY_ID":"99"}.items():
            self.verify(good, skip, False, **{key:value})
        self.verify(good, self.success("recovery"), False)
        self.verify(self.eviction(), self.success(), False)
        for disposition in ("failure", "cancelled", "skipped"):
            self.verify(job(disposition), self.success("recovery"), False)
            self.verify(self.eviction(), job(disposition), False)
        recovered = self.success("recovery")
        claim = json.loads(recovered["outputs"]["receipt"])
        recovered["outputs"]["receipt"] = json.dumps({**claim,"artifact_id":"881"})
        self.verify(self.eviction(), recovered, False)
        self.command("verify", False, RIPR_NEEDS='{"ripr-proof":{},"ripr-proof":{}}')

    def test_actual_quality_upload_and_decision_are_required(self):
        for key,value in [("QUALITY_OUTCOME","skipped"),("UPLOAD_OUTCOME","cancelled"),("ARTIFACT_ID","")]:
            env = dict(QUALITY_OUTCOME="success",UPLOAD_OUTCOME="success",ARTIFACT_ID="128",PROOF_PASS="primary")
            self.command("lane",False,**{**env,key:value})
        needs = copy.deepcopy(self.lanes)
        self.command("emit",False,PROOF_PASS="primary",ANALYSIS_NEEDS=json.dumps(needs),DECISION="success")
        needs["ripr-github"]["outputs"]["group_receipt"] = self.success()["outputs"]["receipt"]
        self.command("emit",False,PROOF_PASS="primary",ANALYSIS_NEEDS=json.dumps(needs),DECISION="failure")
        needs["ripr-selfhosted"] = job("success")
        self.command("emit",False,PROOF_PASS="primary",ANALYSIS_NEEDS=json.dumps(needs),DECISION="success")

    def test_real_terminal_refuses_lost_semver_ripr_or_previous_attempt(self):
        terminal = self.group["ci-result"]
        self.assertEqual(set(terminal["needs"]), {"integration-required", "ripr-group-result"})
        self.assertEqual(terminal["if"], "always()")
        body = terminal["steps"][-1]["run"]
        statuses = {key:job("success",subject=self.subject) for key in terminal["needs"]}
        def evaluate(rows, expected, event="merge_group"):
            env={**self.env, "TERMINALS":json.dumps(rows), "SUBJECT":self.subject, "GITHUB_EVENT_NAME":event}
            process=subprocess.run(["bash","-c",body],env=env,capture_output=True)
            self.assertEqual(process.returncode==0,expected)
        evaluate(statuses,True)
        evaluate(statuses,False,"workflow_dispatch")
        for key in statuses:
            evaluate({k:v for k,v in statuses.items() if k!=key},False)
            for state in ("cancelled","skipped","failure"):
                evaluate({**statuses,key:job(state,subject=self.subject)},False)
            evaluate({**statuses,key:job("success",subject=self.subject[:-1]+"2")},False)
        integration=self.group["integration-required"]
        self.assertIn("semver-pr",integration["needs"])
        self.assertEqual(integration["outputs"]["subject"],"${{ steps.joined.outputs.subject }}")
        step=next(s for s in integration["steps"] if s.get("id")=="final")
        sel=json.dumps(job("success",dap_subject=self.subject,dap_selected="false"))
        for state in ("success","failure","cancelled","skipped",""):
            out=self.repo/"outputs";out.write_text("")
            env={**self.env,"SUBJECT":self.subject,"SEMVER":state,"SELECTOR":sel,"DAP":json.dumps(job("skipped"))}
            process=subprocess.run(["bash","-c",step["run"]],env=env,capture_output=True)
            self.assertEqual(process.returncode==0,state=="success")
            self.assertEqual(out.read_text(),f"subject={self.subject}\n" if state=="success" else "")

    def test_only_exact_installer_pr_can_allocate_ripr(self):
        jobs = self.workflow["jobs"]
        repo = {"full_name": "EffortlessMetrics/perl-lsp-swarm", "id": 1244101844}
        pr = {"draft": False, "labels": [{"name": "queue-admission"}],
              "base": {"sha": "c0f1524410e458fc11ecfcec447d89f3155cb3bd", "ref": "main", "repo": repo.copy()},
              "head": {"sha": "a" * 40, "ref": "codex/19326-native-queue-bootstrap-" + "a" * 40, "repo": repo.copy()}}
        cases = [
            ("opened", {}, True), ("synchronize", {}, False), ("reopened", {}, False), ("opened", {"head.sha": "b" * 40}, False), ("ready_for_review", {}, False),
            ("labeled", {}, False), ("opened", {"draft": True}, False),
            ("opened", {"base.sha": "1" * 40}, False), ("opened", {"base.ref": "other"}, False),
            ("opened", {"base.repo.id": 42}, False), ("opened", {"base.repo.full_name": "other/base"}, False),
            ("opened", {"head.repo.id": 42}, False), ("opened", {"head.repo.full_name": "other/fork"}, False),
            ("opened", {"head.ref": "feature"}, False), ("synchronize", {"head.ref": "feature"}, False),
        ]
        self.assertEqual(set(jobs), {"route-ripr", "ripr-github", "ripr-selfhosted", "ripr-fallback", "seed-cache", "ripr"})
        for action, changes, allowed in cases:
            with self.subTest(action=action, changes=changes):
                current = copy.deepcopy(pr)
                for path, value in changes.items():
                    parent = current
                    *keys, key = path.split(".")
                    for item in keys:
                        parent = parent[item]
                    parent[key] = value
                gh = {"event_name": "pull_request", "ref": "refs/pull/17/merge",
                      "event": {"action": action, "pull_request": current}}
                needs = {"route-ripr": job("success", target="github", fallback_allowed="true", reason="bootstrap_pr_github_hosted") if allowed else job("skipped"),
                         "ripr-selfhosted": job("skipped")}
                context = dict(github=gh, inputs={}, needs=needs)
                selected = {key for key, lane in jobs.items() if phase_value(lane["if"], **context)}
                self.assertEqual(selected, {"route-ripr", "ripr-github", "ripr"} if allowed else set())
                self.assertEqual(phase_value(jobs["ripr"]["name"], **context),
                                 "ripr+ New Gap Gate" if allowed else "RIPR (bootstrap inactive)")

    def test_missing_installer_review_cannot_allocate_a_required_reporter(self):
        pristine = {"id": 1244101844, "full_name": "EffortlessMetrics/perl-lsp-swarm"}
        pr = {"draft": False,
              "head": {"sha": "b" * 40, "ref": "codex/19326-native-queue-bootstrap-" + "b" * 40, "repo": pristine},
              "base": {"sha": "c0f1524410e458fc11ecfcec447d89f3155cb3bd", "ref": "main", "repo": pristine}}
        gh = {"event_name": "pull_request", "event": {"action": "opened", "pull_request": pr}}
        rust = yaml.safe_load((WORKFLOWS / "em-ci-routed-rust.yml").read_text())
        for lane, terminal, router, inactive in (
                (self.workflow, "ripr", "route-ripr", "RIPR (bootstrap inactive)"),
                (rust, "rust-small-result", "route-rust-small", "Rust Small (bootstrap inactive)")):
            for result, reason in (("failure", "bootstrap_pr_github_hosted"), ("skipped", ""),
                                   ("success", ""), ("success", "head_superseded")):
                with self.subTest(terminal=terminal, result=result, reason=reason):
                    context = dict(github=gh, needs={router:job(result, reason=reason)}, inputs={})
                    self.assertFalse(phase_value(lane["jobs"][terminal]["if"], **context))
                    self.assertEqual(phase_value(lane["jobs"][terminal]["name"], **context), inactive)

    def test_group_call_edges_and_uploads(self):
        callee=self.workflow[True]
        self.assertEqual(set(callee), {"pull_request", "workflow_call", "workflow_dispatch", "schedule"})
        self.assertEqual(callee["pull_request"], {"branches": ["main"], "types": ["opened"]})
        self.assertNotIn("secrets",callee["workflow_call"])
        for key in ["ripr-proof","ripr-recovery"]:
            call=self.group[key]
            self.assertEqual(call["uses"],"./.github/workflows/ripr.yml")
            self.assertNotIn("secrets",call)
        retry=self.group["ripr-recovery"]
        self.assertEqual(retry["needs"],"ripr-proof")
        self.assertIn("needs.ripr-proof.outputs.recovery_subject == format(",retry["if"])
        self.assertIn("github.run_attempt == 1",retry["if"])
        decision=self.workflow["jobs"]["ripr"]
        recovery=next(s for s in decision["steps"] if s.get("id")=="infra")
        for gate in ["steps.decision.outputs.classified == 'infra-no-proof'","steps.classification.outcome == 'success'"]:
            self.assertIn(gate,recovery["if"])
        self.assertEqual(recovery["env"]["ARTIFACT_ID"],"${{ steps.classification.outputs.artifact-id }}")
        q=next(s for s in self.workflow["jobs"]["ripr-github"]["steps"] if s.get("id")=="group_lane")
        self.assertEqual(q["env"]["ARTIFACT_ID"],"${{ steps.group_upload.outputs.artifact-id }}")


class InstallerOpening(unittest.TestCase):
    """Use the parsed producer steps, real Git blobs and controlled GitHub reads."""
    def test_installer_routers_and_terminals_recheck_the_same_opening(self):
        from scripts.ci import verify_installer_opening as installer
        group = {
            "ci": {"draft-pr-check": "H", "conflict-markers": "H", "check-all-targets": "P"},
            "ripr": {"route-ripr": "H", "ripr": "P"},
            "em-ci-routed-rust": {"route-rust-small": "H", "rust-small-result": "P"},
        }
        sources = {}
        for name, jobs in group.items():
            workflow = yaml.safe_load((WORKFLOWS / (name + ".yml")).read_text())
            self.assertEqual(workflow[True]["pull_request"], {"branches": ["main"], "types": ["opened"]})
            for i, (key, ref) in enumerate(jobs.items()):
                steps = workflow["jobs"][key]["steps"]
                selected = [s for s in steps if s.get("name") == "Verify the reviewed installation opening"]
                self.assertEqual(len(selected), 1)
                step = selected[0]
                self.assertEqual(step["if"], "github.event_name == 'pull_request'")
                self.assertEqual(step["env"]["GH_TOKEN"], "${{ github.token }}")
                self.assertEqual(step["env"]["EXPECTED_CHECKOUT"],
                                 "${{ github.event.pull_request.head.sha }}" if ref == "H" else "${{ github.sha }}")
                if i == 0:
                    self.assertIs(step, steps[1])
                    self.assertEqual(steps[0]["with"]["ref"], "${{ github.event.pull_request.head.sha }}")
                    self.assertFalse(steps[0]["with"]["persist-credentials"])
                else:
                    self.assertIs(step, steps[-1])
                sources[name, key] = (step["run"], ref)

        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            def git(*args, data=None):
                return subprocess.check_output(["git", "-C", str(repo), *args], input=data, text=True,
                                               stderr=subprocess.PIPE).strip()
            git("init", "--quiet")
            git("config", "user.name", "Test")
            git("config", "user.email", "test@example.invalid")
            path = "scripts/ci/verify_installer_opening.py"
            blob = git("hash-object", "-w", "--stdin", data=(ROOT / path).read_text())
            git("update-index", "--add", "--cacheinfo", "100644", blob, path)
            tree = git("write-tree")
            head = git("commit-tree", tree, "-m", "frozen head")
            preview = git("commit-tree", tree, "-p", head, "-m", "preview fixture")
            repo_info = {"full_name": installer.REPO, "id": installer.REPO_ID}
            branch = installer.BRANCH_PREFIX + head
            url = installer.ISSUE + "#issuecomment-123"
            record = {"state": "open", "draft": False, "number": 17, "node_id": "PR-17",
                      "created_at": "2026-12-05T00:00:02Z", "body": f"<!-- installer-review: {url} -->",
                      "base": {"repo": repo_info, "sha": installer.BASE, "ref": "main"},
                      "head": {"repo": repo_info, "sha": head, "ref": branch}, "merge_commit_sha": preview}
            event = {"action": "opened", "number": 17, "pull_request": record, "repository": repo_info}
            review = {"id": 123, "html_url": url, "issue_url": "https://api.github.com/repos/" + installer.REPO + "/issues/19326",
                      "user": {"id": installer.REVIEWER_ID, "node_id": installer.REVIEWER_NODE, "type": "User"},
                      "author_association": "MEMBER", "created_at": "2026-12-05T00:00:01Z",
                      "updated_at": "2026-12-05T00:00:01Z",
                      "body": f"Approve native queue installer v1\nrepository {installer.REPO_ID}\nbase {installer.BASE}\nhead {head}"}
            history = "pulls?" + installer.urlencode({"state": "all", "base": "main",
                                                     "head": f"EffortlessMetrics:{branch}", "per_page": 2})
            api = {"issues/comments/123": review, "pulls/17": record,
                   history: [{"node_id": "PR-17"}], "issues/17/timeline?per_page=100": [], "branches/main": {"protected": True, "name": "main",
                                                                     "commit": {"sha": installer.BASE}},
                   "git/commits/" + preview: {"sha": preview, "parents": [{"sha": installer.BASE}, {"sha": head}]}}
            gh = repo / "gh"
            gh.write_text("#!/usr/bin/env python3\nimport json,os,sys\n"
                          "assert sys.argv[1]=='api' and sys.argv[2].startswith('repos/EffortlessMetrics/perl-lsp-swarm/')\n"
                          "print(json.dumps(json.load(open(os.environ['PROVIDER']))[sys.argv[2].split('/',3)[3]]))\n")
            gh.chmod(0o755)
            event_file, provider = repo / "event", repo / "provider"
            event_file.write_text(json.dumps(event))
            provider.write_text(json.dumps(api))
            env = dict(os.environ, PATH=str(repo) + os.pathsep + os.environ["PATH"], GITHUB_EVENT_NAME="pull_request",
                       GITHUB_REPOSITORY=installer.REPO, GITHUB_REPOSITORY_ID=str(installer.REPO_ID),
                       GITHUB_SHA=preview, GITHUB_RUN_ATTEMPT="1", GITHUB_REF="refs/pull/17/merge", GITHUB_EVENT_PATH=str(event_file),
                       PROVIDER=str(provider))
            def run(source, expected):
                return subprocess.run(["bash", "-c", source], env=dict(env, EXPECTED_CHECKOUT=expected),
                                      cwd=repo, capture_output=True, text=True)
            for key, (source, ref) in sources.items():
                with self.subTest(entry=key):
                    expected = head if ref == "H" else preview
                    git("update-ref", "HEAD", expected)
                    actual = run(source, expected)
                    self.assertEqual(actual.returncode, 0, actual.stderr)
                    self.assertIn(f"{installer.BASE} {head} {preview}", actual.stdout)

            source, _ = sources["ripr", "ripr"]
            controls = [
                ("review actor", "issues/comments/123", "user", dict(review["user"], id=2)),
                ("review node", "issues/comments/123", "user", dict(review["user"], node_id="other")),
                ("review issue", "issues/comments/123", "issue_url", "https://example.invalid"),
                ("review edit", "issues/comments/123", "updated_at", "2026-12-05T00:00:03Z"),
                ("unapproved H", "issues/comments/123", "body", review["body"].replace(head, "d" * 40)),
                ("replacement H", "pulls/17", "head", dict(record["head"], sha="d" * 40)),
                ("stale preview", "pulls/17", "merge_commit_sha", "d" * 40),
                ("closed", "pulls/17", "state", "closed"),
                ("stale B", "branches/main", "commit", {"sha": "d" * 40}),
                ("unprotected B", "branches/main", "protected", False),
                ("bad parents", "git/commits/" + preview, "parents", [{"sha": head}, {"sha": installer.BASE}]),
            ]
            for name, route, field, value in controls:
                with self.subTest(control=name):
                    response = copy.deepcopy(api)
                    response[route][field] = value
                    provider.write_text(json.dumps(response))
                    self.assertNotEqual(run(source, preview).returncode, 0)
            provider.write_text(json.dumps({**api, history: [{"node_id": "old"}, {"node_id": "PR-17"}]}))
            self.assertNotEqual(run(source, preview).returncode, 0)
            provider.write_text(json.dumps(api))
            for change in ("closed", "reopened", "convert_to_draft", "head_ref_force_pushed"):
                with self.subTest(change=change):
                    provider.write_text(json.dumps({**api, "issues/17/timeline?per_page=100": [{"event": change}]}))
                    self.assertNotEqual(run(source, preview).returncode, 0)
            provider.write_text(json.dumps(api))
            env["GITHUB_RUN_ATTEMPT"] = "2"
            self.assertNotEqual(run(source, preview).returncode, 0)
            env["GITHUB_RUN_ATTEMPT"] = "1"
            for action in ("synchronize", "reopened", "ready_for_review"):
                event_file.write_text(json.dumps(dict(event, action=action)))
                self.assertNotEqual(run(source, preview).returncode, 0)
            event_file.write_text(json.dumps(event))
            self.assertNotEqual(run(source, head).returncode, 0)


if __name__ == "__main__":
    unittest.main()
