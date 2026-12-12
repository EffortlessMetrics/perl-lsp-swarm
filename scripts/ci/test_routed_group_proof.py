"""Exercise the installed native router, checkout, receipt and terminal scripts."""
import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import yaml

if __package__:
    from .test_ripr_cache_authority_15055 import evaluate_guard
else:
    from test_ripr_cache_authority_15055 import evaluate_guard


ROOT = Path(__file__).resolve().parents[2]
REPO = "EffortlessMetrics/perl-lsp-swarm"
REF = "refs/heads/gh-readonly-queue/main/pr-7-fixture"
CASES = {
    "rust-small": ("em-ci-routed-rust", "route-rust-small", "rust-small-github", "rust-small-result", "Perl LSP Rust Small Result"),
    "ripr": ("ripr", "route-ripr", "ripr-github", "ripr", "ripr+ New Gap Gate"),
}


def step(job, step_id):
    return next(s for s in job["steps"] if s.get("id") == step_id)


class RoutedGroupProof(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.work = Path(tmp.name)
        def git(*args):
            return subprocess.check_output(["git", *args], cwd=self.work, text=True).strip()
        git("init", "-q")
        for key in ("base", "head"):
            git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                "commit", "--allow-empty", "-qm", key)
            setattr(self, key, git("rev-parse", "HEAD"))
        scripts = self.work / "scripts/ci"
        scripts.mkdir(parents=True)
        shutil.copyfile(ROOT / "scripts/ci/routed_group_proof.py", scripts / "routed_group_proof.py")
        self.output = self.work / "output"
        self.event_file = self.work / "event.json"
        self.event = {"action": "checks_requested", "repository": {"full_name": REPO, "id": 1244101844},
                      "merge_group": {"base_sha": self.base, "head_sha": self.head,
                                      "base_ref": "refs/heads/main", "head_ref": REF}}
        self.event_file.write_text(json.dumps(self.event))
        self.env = dict(PATH=os.environ["PATH"], GITHUB_EVENT_NAME="merge_group",
                        GITHUB_EVENT_PATH=str(self.event_file), GITHUB_SHA=self.head,
                        GITHUB_WORKFLOW_SHA=self.head, GITHUB_REF=REF, GITHUB_REPOSITORY=REPO,
                        GITHUB_REPOSITORY_ID="1244101844", GITHUB_RUN_ID="71", GITHUB_RUN_ATTEMPT="3",
                        GITHUB_OUTPUT=str(self.output), GITHUB_STEP_SUMMARY=str(self.work / "summary"),
                        GITHUB_ENV=str(self.work / "env"))
        self.subject = ":".join((self.base, self.head, "71", "3"))

    def load(self, lane):
        name, self.route, self.hosted, self.result, self.canonical = CASES[lane]
        self.flow = yaml.safe_load((ROOT / f".github/workflows/{name}.yml").read_text())
        self.jobs = self.flow["jobs"]
        self.env["GITHUB_WORKFLOW_REF"] = f"{REPO}/.github/workflows/{name}.yml@{REF}"
        self.check = next(s["run"] for s in self.jobs[self.hosted]["steps"]
                          if "routed_group_proof.py check" in s.get("run", ""))
        self.record = step(self.jobs[self.hosted], "native_receipt")["run"]
        self.verify = step(self.jobs[self.result], "native_result")["run"]

    def shell(self, command, *, good=True, **env):
        self.output.write_text("")
        result = subprocess.run(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                                 "gh() { echo 'unexpected API access' >&2; return 97; }\n" + command],
                                env=self.env | env, cwd=self.work, text=True, capture_output=True, timeout=8)
        self.assertNotIn("unexpected API access", result.stderr)
        if good:
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertEqual(self.output.read_text(), "")
        return dict(row.split("=", 1) for row in self.output.read_text().splitlines())

    def produce(self, lane):
        env = dict(PRODUCT_RESULT="success")
        if lane == "rust-small":
            p = self.work / "target/receipts/rust-small-proof.json"
            data = {"schema_version": "rust_small_proof.v1", "result": "success",
                    "subject": {"git_sha": self.head, "worktree_dirty": False}}
        else:
            p = self.work / "target/receipts/quality/quality-gate-ripr.json"
            data = {"schema_version": 1, "kind": "quality_gate", "mode": "enforce-new-ripr", "decision": "pass",
                    "head": self.head, "ripr_pr": {"base_sha": self.base, "receipt_head_sha": self.head}}
            env.update(UPLOAD_RESULT="success", ARTIFACT_ID="82", FRESH="true")
        p.parent.mkdir(exist_ok=True, parents=True)
        p.write_text(json.dumps(data))
        return p, env

    def test_confirmed_bootstrap_runs_actual_router_and_result(self):
        for lane in CASES:
            self.load(lane)
            outputs = self.shell(step(self.jobs[self.route], "install_route")["run"],
                                 ADMISSION_BASE=self.base, PR_HEAD=self.head, LEGACY_EXECUTION="",
                                 INSTALLED_SUBJECT=f"{self.base}:{self.head}:{self.head}:71:3")
            self.assertEqual(outputs["reason"], "verified_bootstrap")
            context = dict(GITHUB_EVENT_NAME="pull_request", ROUTE_RESULT="success",
                           ROUTER_TARGET=outputs["target"], ROUTER_REASON=outputs["reason"],
                           ROUTER_ERROR="false", ROUTER_FALLBACK_ALLOWED="true",
                           GITHUB_RESULT="success", FALLBACK_RESULT="skipped", CX53_RESULT="skipped",
                           CX43_RESULT="skipped", SELFHOSTED_RESULT="skipped", IS_DRAFT_PR="false",
                           RIPR_GATE_DEADLINE_EPOCH="4102444800")
            self.shell(step(self.jobs[self.result], "native_decision")["run"], **context)
            proof = next(s["run"] for s in self.jobs[self.result]["steps"]
                         if s.get("name") == "Require successful hosted work for a paid PR or landed push")
            self.shell(proof, WORKER_RESULT="success")
            for result in ("skipped", "failure", "cancelled", ""):
                self.shell(proof, good=False, WORKER_RESULT=result)

    def test_cold_and_installed_routes_cannot_consume_the_other_mode(self):
        frozen = "92928657bd97896f741f4cd92971a79dfa70c7f8"
        for lane in CASES:
            self.load(lane)
            command = step(self.jobs[self.route], "install_route")["run"]
            for base in (frozen, self.base):
                subject = f"{base}:{self.head}:{self.head}:71:1"
                for installed, legacy in [(subject, ""), ("", subject), (subject, subject),
                                          ("", ""), ("", subject[:-1]+"2")]:
                    expected = (installed, legacy) == (("", subject) if base == frozen else (subject, ""))
                    with self.subTest(lane=lane, base=base, installed=installed, legacy=legacy):
                        outputs = self.shell(command, good=expected, ADMISSION_BASE=base, PR_HEAD=self.head,
                                             GITHUB_RUN_ATTEMPT="1", INSTALLED_SUBJECT=installed, LEGACY_EXECUTION=legacy)
                        if expected:
                            self.assertEqual(outputs["reason"], "legacy_execution" if base == frozen else "verified_bootstrap")

    def test_landed_push_route_and_earned_verdict(self):
        for lane in CASES:
            self.load(lane)
            self.assertEqual(set(self.flow[True]['push']['branches']), {'main', 'master'})
            route = step(self.jobs[self.route], 'landed_push')
            self.assertEqual(route['if'], "github.event_name == 'push'")
            for field in ('target', 'reason', 'fallback_allowed'):
                self.assertIn(f'steps.landed_push.outputs.{field}', self.jobs[self.route]['outputs'][field])
            proof = next(s for s in self.jobs[self.result]['steps'] if 'successful hosted work' in s.get('name', ''))
            self.assertIn(self.hosted, self.jobs[self.result]['needs'])
            self.assertEqual(proof['env']['WORKER_RESULT'], '${{ needs.' + self.hosted + '.result }}')
            # The job admits paid PRs before this step. Evaluate the complete
            # step condition including a case where earlier work failed.
            self.assertIn("always()", proof['if'])
            for name, action, expected in [
                ('push', '', True), ('pull_request', 'labeled', True),
                ('merge_group', 'checks_requested', False), ('workflow_dispatch', '', False)
            ]:
                condition = proof['if'].replace('always()', 'True')
                condition = condition.replace("github.event.action == 'labeled'", str(action == 'labeled'))
                ref = 'refs/pull/7/merge' if name == 'pull_request' else 'refs/heads/main'
                self.assertEqual(evaluate_guard(condition, event=name, ref=ref, seed=False), expected, (lane, name))
            for ref in ('refs/heads/main', 'refs/heads/master'):
                event = dict(ref=ref, before=self.base, after=self.head, created=False, deleted=False)
                self.event_file.write_text(json.dumps(event))
                result = self.shell(route['run'], GITHUB_EVENT_NAME='push', GITHUB_REF=ref)
                self.assertEqual(result, dict(target='github', reason='landed_push_github_hosted',
                                              fallback_allowed='true', error='false'))
                self.shell(proof['run'], WORKER_RESULT='success')
                for status in ('failure', 'skipped', 'cancelled', ''):
                    self.shell(proof['run'], good=False, WORKER_RESULT=status)
                # A newly created ref has no previous commit for the differential RIPR gate.
                self.event_file.write_text(json.dumps(event | {'before': '0'*40, 'created': True}))
                self.shell(route['run'], good=False, GITHUB_EVENT_NAME='push', GITHUB_REF=ref)
                for key, value in [('ref', 'refs/heads/other'), ('after', self.base), ('before', '0'*40), ('deleted', True)]:
                    self.event_file.write_text(json.dumps(event | {key:value}))
                    self.shell(route['run'], good=False, GITHUB_EVENT_NAME='push', GITHUB_REF=ref)
                    self.assertEqual(self.output.read_text(), '')

    def test_event_and_hosted_selection(self):
        for lane in CASES:
            self.load(lane)
            events = self.flow[True]
            self.assertEqual(set(events), {"pull_request", "merge_group", "workflow_dispatch", "push"} | ({"schedule"} if lane == "ripr" else set()))
            self.assertEqual(events["merge_group"], {"types": ["checks_requested"], "branches": ["main"]})
            self.assertEqual(events["pull_request"], {"types":["labeled"],"branches":["main"]})
            if lane == "ripr":
                self.assertEqual(events["schedule"], [{"cron": "23 11 * * *"}])
            self.assertTrue(self.jobs[self.hosted]["runs-on"].startswith("ubuntu-"))
            self.assertEqual(step(self.jobs[self.route], "native_group")["if"], "github.event_name == 'merge_group'")
            self.assertIn("github.event_name == 'workflow_dispatch'", step(self.jobs[self.route], "route")["if"])
            self.assertIn(")) && '" + self.canonical + "' ||", self.jobs[self.result]["name"])
            self.assertIn("always()", self.jobs[self.result]["if"])
            self.assertIn("github.event_name != 'pull_request'", self.jobs[self.result]["if"])
            for other in set(self.jobs[self.result]["needs"]) - {self.route, self.hosted}:
                self.assertIn("github.event_name != 'merge_group'", self.jobs[other]["if"])
                self.assertIn("github.event_name != 'push'", self.jobs[other]["if"])
            for job in (self.jobs[self.hosted], self.jobs[self.result]):
                checkout = next(s for s in job["steps"] if "checkout@" in s.get("uses", ""))
                self.assertIs(checkout["with"]["persist-credentials"], False)
            rec = step(self.jobs[self.hosted], "native_receipt")
            self.assertEqual(rec["if"], "success() && github.event_name == 'merge_group'")
            self.assertEqual(step(self.jobs[self.result], "native_result")["if"], "always() && github.event_name == 'merge_group'")
            self.assertEqual(self.jobs[self.hosted]["outputs"]["group_receipt"], "${{ steps.native_receipt.outputs.receipt }}")
            self.assertEqual(self.jobs[self.result]["outputs"]["subject"], "${{ steps.native_result.outputs.subject }}")
            if lane == "ripr":
                self.assertEqual(step(self.jobs[self.hosted], "native_artifact")["with"]["if-no-files-found"], "error")
                self.assertIn("--ripr-base", step(self.jobs[self.hosted], "native_product")["run"])
            else:
                producer = next(s for s in self.jobs[self.hosted]["steps"] if s.get("name") == "Run Rust small lane")
                self.assertNotIn("if", producer)
                self.assertNotIn("continue-on-error", producer)
                self.assertIn("cargo fmt --all -- --check", producer["run"])
                self.assertIn("cargo run -p xtask --profile agent --locked -- rust-small-proof", producer["run"])

    def test_real_native_entry_and_terminal(self):
        for lane in CASES:
            self.load(lane)
            self.shell(self.check)
            if lane == "ripr":
                guard = next(s for s in self.jobs[self.hosted]["steps"] if s.get("name") == "Require immutable RIPR subject")
                shutil.copyfile(ROOT / "scripts/ci/require-ripr-subject.sh", self.work / "scripts/ci/require-ripr-subject.sh")
                self.shell(guard["run"], RIPR_BASE_SHA=self.base, RIPR_EVENT_HEAD_SHA=self.head, RIPR_EVALUATED_SHA=self.head)
            outputs = self.shell(step(self.jobs[self.route], "native_group")["run"])
            self.assertEqual(outputs["target"], "github")
            _, env = self.produce(lane)
            receipt = self.shell(self.record, **env)["receipt"]
            needs = {k: {"result": "skipped", "outputs": {}} for k in self.jobs[self.result]["needs"]}
            needs[self.route] = {"result": "success", "outputs": outputs}
            needs[self.hosted] = {"result": "success", "outputs": {"group_receipt": receipt}}
            decision_env = dict(ROUTE_RESULT="success", ROUTER_TARGET="github", ROUTER_REASON=outputs["reason"],
                                GITHUB_RESULT="success", FALLBACK_RESULT="skipped", CX53_RESULT="skipped",
                                CX43_RESULT="skipped", SELFHOSTED_RESULT="skipped", IS_DRAFT_PR="false",
                                RIPR_GATE_DEADLINE_EPOCH="4102444800")
            self.shell(step(self.jobs[self.result], "native_decision")["run"], **decision_env)
            def check(rows, success=False, **extra):
                return self.shell(self.verify, good=success, NATIVE_NEEDS=json.dumps(rows),
                                  **({"TERMINAL_RESULT": "success"} | extra))
            self.assertEqual(check(needs, success=True), {"subject": self.subject})
            for change in ({"GITHUB_RUN_ATTEMPT": "4"}, {"GITHUB_RUN_ID": "72"}, {"TERMINAL_RESULT": "skipped"}):
                check(needs, **change)
            for status in ("failure", "skipped", "cancelled"):
                wrong = copy.deepcopy(needs)
                wrong[self.hosted]["result"] = status
                check(wrong)
            for drop in needs:
                check({k: v for k, v in needs.items() if k != drop})
            check(needs | {self.hosted: {"result": "success", "outputs": {}}})
            wrong = copy.deepcopy(needs)
            wrong[self.route]["outputs"]["target"] = "selfhosted"
            check(wrong)
            wrong = copy.deepcopy(needs)
            next(v for k, v in wrong.items() if k not in {self.hosted, self.route})["result"] = "success"
            check(wrong)

    def test_reject_moved_checkout_bad_identity_and_bad_product(self):
        for lane in CASES:
            self.load(lane)
            for key, value in (("GITHUB_EVENT_NAME", "pull_request"), ("GITHUB_SHA", self.base),
                               ("GITHUB_WORKFLOW_SHA", self.base), ("GITHUB_WORKFLOW_REF", "other@" + REF),
                               ("GITHUB_REF", "refs/heads/main"), ("GITHUB_REPOSITORY_ID", "1")):
                self.shell(self.check, good=False, **{key: value})
            subprocess.run(["git", "checkout", "-q", self.base], cwd=self.work, check=True)
            self.shell(self.check, good=False)
            subprocess.run(["git", "checkout", "-q", self.head], cwd=self.work, check=True)
            wrong = copy.deepcopy(self.event)
            wrong["merge_group"]["base_sha"] = "a" * 40
            self.event_file.write_text(json.dumps(wrong))
            self.shell(self.check, good=False)
            self.event_file.write_text(json.dumps(self.event))
            path, env = self.produce(lane)
            self.shell(self.record, good=False, **(env | {"PRODUCT_RESULT": "failure"}))
            if lane == "ripr":
                for change in ({"UPLOAD_RESULT": "skipped"}, {"FRESH": "false"}, {"ARTIFACT_ID": ""}):
                    self.shell(self.record, good=False, **(env | change))
                data = json.loads(path.read_text())
                data["ripr_pr"]["base_sha"] = self.head
            else:
                data = json.loads(path.read_text())
                data["subject"]["git_sha"] = self.base
            path.write_text(json.dumps(data))
            self.shell(self.record, good=False, **env)
            path.unlink()
            self.shell(self.record, good=False, **env)


if __name__ == "__main__":
    unittest.main()
