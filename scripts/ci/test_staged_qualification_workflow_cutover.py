"""Installed event graph for #17903.

The existing repository catalog owns event and producer identity. Read parsed
YAML alongside it for paths, budgets and callback operands. This source proof
cannot observe settings, accepted events, action internals or hosted billing.
"""
from collections import defaultdict
import hashlib
from pathlib import Path
import re
import subprocess
import tempfile
import tomllib
import unittest

import yaml

from scripts.ci import test_request_qualification as adapter_fixture
from scripts.ci import validate_gate_enforcement_contract as catalog


ROOT = Path(__file__).resolve().parents[2]
POLICY = ROOT / ".ci/policies/required-checks.toml"
NATIVE = "native-queue"
HOLD = "non-rust-policy"
# file_policy.rs pins this evaluator's exact identity. Enforce disabled_manually
# out of band before publication, then project the exact predicate inside G.
HOLD_DIGEST = "f6032be4cca66efe2351693434515aa6863d148f39860a0edff868b609d074d2"
ADVISORIES = {"authority-transfer-review", "workflow-security-ratchet", "dependency-review"}
SCHEDULES = {
    "ci-nightly": "0 3 * * *", "ci-security": "0 2 * * *", "flake-detection": "0 4 * * *",
    "perl-core-harness": "17 5 * * 1", "perl-version-matrix": "30 4 * * 1",
    "post-merge-corpus-ratchet": "0 8 * * *", "pr-candidate-set": "17 7 * * 1",
    "ripr": "23 11 * * 1", "triage-issues": "0 */12 * * *",
    "vscode-managed-binary-smoke": "0 13 * * 1", "vscode-published-extension-smoke": "0 14 * * 1",
}
CALLBACKS = {"badge-endpoints": "ripr", "perf-nightly-alert": "CI (Nightly)",
             "post-publish-smoke": "Publish to crates.io"}
DORMANT = {"discover-11983-current-main", "droid-review", "merge-gate-target",
           "merge-group-title-check", "pr-plan", "pr-plan-head-name-guard",
           "ripr-infra-retry", "ub-review"}
# The complete *source* inventory, including the one settings hold. The live
# inventory must subtract HOLD, even on the very first candidate event.
EXPECTED = {
    "pull_request": ADVISORIES | {NATIVE}, "pull_request_target": {HOLD},
    "merge_group": {NATIVE, HOLD}, "push": {"main-history-event", "docs-deploy", HOLD},
    "workflow_call": DORMANT, "workflow_run": set(CALLBACKS), "schedule": set(SCHEDULES),
    "issue_comment": {"droid"}, "pull_request_review": {"droid"},
    "pull_request_review_comment": {"droid"},
    "release": {"brew-bump", "chocolatey-bump", "scoop-bump", "winget-bump"},
}
DISPATCH = re.compile(
    r"\bgh(?:\s|\\\n)+workflow(?:\s|\\\n)+run\b|/dispatches\b|"
    r"\b(?:createWorkflowDispatch|createDispatchEvent|rerunWorkflowFailedJobs)\b"
)
COMPILE = re.compile(r"\b(?:cargo|rustc|xtask|rustup|just|make|npm|npx|yarn|pnpm)\s+")


def source(path):
    return (ROOT / ".github/workflows" / f"{path}.yml").read_text(encoding="utf-8")


class InstalledPerimeterTests(unittest.TestCase):
    def check_workflow(self, name, doc, record):
        self.assertTrue(record.source_shape_supported, name)
        self.assertEqual(set(doc["on"]), record.events, name)
        for event in record.events - {"workflow_dispatch"}:
            self.assertIn(name, EXPECTED.get(event, set()), (name, event))
        for job in doc["jobs"].values():
            self.assertNotIn("uses", job, f"unaccounted reusable edge from {name}")
            for step in job.get("steps", []):
                body = step.get("run", "") + "\n" + step.get("with", {}).get("script", "")
                if name not in {"release", "release-orchestration"}:
                    self.assertNotRegex(body, DISPATCH, name)
                if name in ADVISORIES:
                    executable = "\n".join(line for line in body.splitlines()
                                           if not line.lstrip().startswith("#"))
                    self.assertNotRegex(executable, COMPILE, name)
                    if "uses" in step:
                        self.assertRegex(step["uses"], r"^actions/(checkout|upload-artifact|dependency-review-action)@[0-9a-f]{40}$")
        if name in DORMANT:
            self.assertEqual(record.events, {"workflow_call"})
        if name in SCHEDULES:
            self.assertEqual(doc["on"]["schedule"], [{"cron": SCHEDULES[name]}], name)
            for job in doc["jobs"].values():
                self.assertGreater(int(job["timeout-minutes"]), 0, name)
        if name in CALLBACKS:
            self.assertEqual(doc["on"]["workflow_run"], {
                "workflows": [CALLBACKS[name]], "types": ["completed"]}, name)
        if name in ADVISORIES:
            self.assertTrue(doc["on"]["pull_request"].get("paths"), name)
            for context in [doc, *doc["jobs"].values()]:
                self.assertNotIn("write", context.get("permissions", {}).values())
            for job in doc["jobs"].values():
                self.assertLessEqual(int(job["timeout-minutes"]), 5 if name != "workflow-security-ratchet" else 10)
        if name == HOLD:
            self.assertEqual(hashlib.sha256(source(name).encode()).hexdigest(), HOLD_DIGEST)
        if name == "droid":
            job, = doc["jobs"].values()
            self.assertEqual(job["if"].count("'@droid'"), 3)
            self.assertEqual(job["if"].count("author_association"), 3)
        if name == NATIVE:
            self.assertEqual(record.events, {"pull_request", "merge_group"})
            self.assertFalse(record.path_filtered_events)
            self.assertEqual(doc["on"]["merge_group"], {"types": ["checks_requested"]})
            pr = doc["on"]["pull_request"]
            self.assertEqual(pr["branches"], ["main"])
            self.assertEqual(set(pr["types"]), {"opened", "edited", "synchronize", "reopened",
                                                 "labeled", "unlabeled", "ready_for_review", "converted_to_draft"})
            self.assertEqual(set(doc["jobs"]), {"result"})
            self.assertEqual(doc["jobs"]["result"]["name"], "Perl LSP CI Result")
            self.assertNotIn("if", doc["jobs"]["result"])
            self.assertIn("github.event.pull_request.number || github.sha", doc["concurrency"]["group"])
            self.assertEqual(doc["concurrency"]["cancel-in-progress"],
                             "${{ github.event_name == 'pull_request' && github.event.action == 'synchronize' }}")

    def test_complete_catalog_including_quoted_and_indirect_events(self):
        reached = defaultdict(set)
        seen = set()
        for path, record in catalog.read_workflow_catalog(ROOT).items():
            name = Path(path).stem
            self.assertNotIn(name, seen)
            seen.add(name)
            doc = yaml.load((ROOT / path).read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
            with self.subTest(path=path):
                self.check_workflow(name, doc, record)
            for event in record.events - {"workflow_dispatch"}:
                reached[event].add(name)
        self.assertEqual(dict(reached), EXPECTED)

    def test_effective_roots_require_installation_and_have_no_implicit_build(self):
        # Subtract exactly one pre-approved, held blob. No source test proves
        # this live hold, which the cutover operator must independently read.
        self.assertEqual(EXPECTED["merge_group"] - {HOLD}, {NATIVE})
        self.assertEqual(EXPECTED["pull_request_target"] - {HOLD}, set())
        docs = yaml.load(source("docs-deploy"), Loader=yaml.BaseLoader)
        self.assertEqual(set(docs["on"]["push"]["paths"]), {
            "CONTRIBUTING.md", "docs/**", "book/**", "scripts/populate-book.sh",
            "scripts/tests/test-populate-book-roadmap-links.sh", ".github/workflows/docs-deploy.yml"})
        history = yaml.load(source("main-history-event"), Loader=yaml.BaseLoader)
        self.assertEqual(history["on"]["push"], {"branches": ["main"]})
        steps = history["jobs"]["classify"]["steps"]
        commands = "\n".join(s.get("run", "") for s in steps)
        self.assertIn("queue_tool_build.py", commands)
        self.assertIn("history-tool/target/debug/main-history-event", commands)
        self.assertNotRegex(commands, COMPILE)
        self.assertFalse(any("setup-rust" in s.get("uses", "") for s in steps))

    def test_advisory_filters_include_all_authority_inputs(self):
        policy = tomllib.loads((ROOT / "policy/review-surfaces.toml").read_text(encoding="utf-8"))
        surface_paths = {p for row in policy["surface"].values() for p in row["paths"]}
        surface_paths.update(policy[k] for k in ("projection_doc", "validator_script", "validator_test"))
        surface_paths.update({"scripts/ci/authority_transfer_review.py",
                              "scripts/ci/test_authority_transfer_review.py",
                              "policy/review-surfaces.toml", ".github/workflows/authority-transfer-review.yml"})
        ratchet_paths = {".github/workflows/**", ".github/actions/**", ".ci/workflow-security-baseline.json",
                         "scripts/ci/workflow_security_ratchet.py", "scripts/ci/test_workflow_security_ratchet.py"}
        for name, paths in [("authority-transfer-review", surface_paths),
                            ("workflow-security-ratchet", ratchet_paths)]:
            doc = yaml.load(source(name), Loader=yaml.BaseLoader)
            self.assertEqual(set(doc["on"]["pull_request"]["paths"]), paths)

    def test_new_root_reusable_dispatch_and_unbounded_cron_are_rejected(self):
        for name, mutated in [
            ("ci", source("ci").replace("\non:\n", '\n"on":\n  pull_request:\n    types: [synchronize]\n')),
            ("ci", source("ci").replace("\non:\n", "\non:\n  push: {}\n")),
            ("ci", source("ci").replace("\non:\n", "\non:\n  merge_group: {}\n")),
            ("ci", source("ci").replace("\non:\n", "\non:\n  pull_request_target: {}\n")),
            ("ci", source("ci").replace("\non:\n", "\non:\n  repository_dispatch: {}\n")),
            ("ci", source("ci").replace("\non:\n", "\non:\n  workflow_run: {}\n")),
            ("ci", "on: {pull_request: {}}\njobs:\n  forged:\n    steps: []"),
            ("ci", "on: [workflow_dispatch]\njobs:\n  call:\n    uses: ./.github/workflows/ub-review.yml"),
            ("ci", "on:\n  workflow_dispatch:\njobs:\n  call:\n    steps:\n      - run: gh workflow run ci.yml"),
            ("ripr", source("ripr").replace("23 11 * * 1", "* * * * *")),
            ("badge-endpoints", source("badge-endpoints").replace("[ripr]", "[Native queue]")),
            ("native-queue", source("native-queue").replace("branches: [main]", "paths: ['docs/**']\n    branches: [main]")),
            ("dependency-review", source("dependency-review").replace("    steps:", "    steps:\n      - run: cargo xtask build")),
        ]:
            self.assertNotEqual(source(name), mutated)
            with self.subTest(name=name, start=mutated[:80]), tempfile.TemporaryDirectory() as directory:
                path = Path(".github/workflows") / f"{name}.yml"
                root = Path(directory)
                (root / path.parent).mkdir(parents=True)
                (root / path).write_text(mutated, encoding="utf-8")
                subprocess.run(["git", "init", "-q"], cwd=root, check=True)
                subprocess.run(["git", "add", "--", path], cwd=root, check=True)
                record = catalog.read_workflow(root, path.as_posix())
                doc = yaml.load(mutated, Loader=yaml.BaseLoader)
                with self.assertRaises(AssertionError):
                    self.check_workflow(name, doc, record)

    def test_native_context_has_one_result_and_no_manual_authority(self):
        policy = tomllib.loads(POLICY.read_text(encoding="utf-8"))
        for key in ("check", "checks"):
            required, = [row for row in policy[key] if row["required"]]
            self.assertEqual(required["workflow"], ".github/workflows/native-queue.yml")
            self.assertEqual(required["name"], "Perl LSP CI Result")
            self.assertEqual(set(required["events"]), {"pull_request", "merge_group"})
        self.assertEqual(required["ruleset_integration_id"], 15368)
        self.assertEqual(required["job"], "result")
        self.assertEqual(required["workflow_result"], "propagate")
        self.assertEqual(required["applicability"], "always-or-scoped-noop")

    def test_actual_adapter_refuses_product_admission_before_dispatch(self):
        api = adapter_fixture.GitHub()
        adapter = adapter_fixture.adapter.Adapter(api, adapter_fixture.SUBJECT)
        result = adapter.request()
        self.assertEqual(result['status'], 'NOT_PROVEN')
        self.assertEqual(result['qualification_result'], 'NOT_PROVEN')
        self.assertNotEqual(result['subject']['control'], result['subject']['head'])
        self.assertEqual(result['subject']['workflow_path'],
                         '.github/workflows/qualification-rehearsal.yml')
        self.assertTrue(api.calls)
        self.assertTrue(all(method == 'GET' for method, *_ in api.calls))
        self.assertIn('#10057', result['reason'])


if __name__ == '__main__':
    unittest.main()
