"""Execute the generated-PR shell consumers with a recording GitHub adapter.

No network, credentials, product builds or hosted dispatch are used. YAML is read
with the installed PyYAML loader; production catalog authority remains unchanged.
"""
from pathlib import Path
import json
import os
import subprocess
import tempfile
import unittest
import yaml
ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = {
    "post-merge-status.yml": "automation/post-merge-status",
    "aggregate-ci-lane-history.yml": "automation/ci-lane-history",
}
STUB = r"""#!/usr/bin/env python3
import json, os, pathlib, sys
with pathlib.Path(os.environ["GH_SPY_LOG"]).open("a") as out:
    out.write(json.dumps(sys.argv[1:]) + "\n")
if "SWEEP" in os.environ:
    args = sys.argv[1:]
    if args[:2] == ["pr", "list"]:
        print(json.dumps([json.loads(os.environ["REPLY"])]))
    elif args[:2] == ["pr", "view"]:
        print(os.environ.get("REREAD", os.environ["REPLY"]))
    elif args[:2] == ["pr", "close"]:
        pass
    elif args[0] == "api" and "/branches/" in args[1]:
        print(os.environ["TIP"])
    elif args[0] == "api" and "/compare/" in args[1]:
        print(os.environ.get("COMPARISON", '{"status":"ahead","ahead_by":1}'))
    else:
        sys.exit(99)
    sys.exit(0)
if sys.argv[1:3] != ["pr", "view"] or os.environ.get("FAIL_LOOKUP"):
    sys.exit(99)
print(os.environ["REPLY"])
"""


def verification(file):
    raw = (ROOT / ".github/workflows" / file).read_text(encoding="utf-8")
    workflow = yaml.load(raw, Loader=yaml.BaseLoader)
    return next(step for step in workflow["jobs"]["open-pr"]["steps"]
                if step.get("name") == "Verify generated proposal")


class GeneratedMetadataDispatchTests(unittest.TestCase):
    def run_step(self, file, *, success=False, lookup=True, changes=None, **overrides):
        step = verification(file)
        branch = WORKFLOWS[file]
        reply = {"number": 123, "state": "OPEN", "isCrossRepository": False,
                 "baseRefName": "main", "baseRefOid": "a" * 40,
                 "headRefName": branch, "headRefOid": "b" * 40, **(changes or {})}
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            (directory / "gh").write_text(STUB, encoding="utf-8")
            (directory / "gh").chmod(0o755)
            log = directory / "calls.jsonl"
            summary = directory / "summary"
            env = dict(PATH=str(directory) + os.pathsep + os.environ["PATH"],
                       GH_SPY_LOG=str(log), BRANCH=branch, PR_NUMBER="123",
                       CREATED_HEAD_SHA="b" * 40, GITHUB_SHA="a" * 40,
                       DEFAULT_BRANCH="main", GITHUB_REPOSITORY="fixture/repo",
                       GITHUB_STEP_SUMMARY=str(summary), REPLY=json.dumps(reply))
            run = subprocess.run(["bash", "-c", step["run"]], env={**env, **overrides},
                                 capture_output=True, text=True, timeout=10)
            calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
            expected = ["pr", "view", "123", "--repo", "fixture/repo", "--json",
                        "number,state,baseRefName,baseRefOid,headRefOid,headRefName,isCrossRepository"]
            self.assertEqual(calls, [expected] if lookup else [])
            self.assertEqual(run.returncode == 0, success, run)
            self.assertEqual(summary.exists(), success)
            if success:
                self.assertIn("b" * 40, summary.read_text())

    def test_publication_has_no_dispatch_authority_and_binds_all_identifiers(self):
        for file, branch in WORKFLOWS.items():
            raw = (ROOT / ".github/workflows" / file).read_text(encoding="utf-8")
            workflow = yaml.load(raw, Loader=yaml.BaseLoader)
            with self.subTest(file=file):
                self.assertEqual(set(workflow["on"]), {"workflow_dispatch"})
                self.assertNotRegex(raw, r"actions:\s*write|workflow\s+run\b|createWorkflowDispatch|/dispatches")
                self.assertEqual(verification(file)["env"], {
                    "GH_TOKEN": "${{ github.token }}",
                    "PR_NUMBER": "${{ steps.create-pr.outputs.pull-request-number }}",
                    "CREATED_HEAD_SHA": "${{ steps.create-pr.outputs.pull-request-head-sha }}",
                    "DEFAULT_BRANCH": "${{ github.event.repository.default_branch }}",
                    "BRANCH": branch,
                })
                self.run_step(file, success=True)

    def test_stale_malformed_or_unavailable_publication_cannot_pass(self):
        for file in WORKFLOWS:
            for key, value in [("number", 456), ("state", "CLOSED"), ("baseRefName", "dev"),
                               ("headRefName", "other"), ("isCrossRepository", True),
                               ("baseRefOid", "c" * 40), ("headRefOid", "c" * 40)]:
                with self.subTest(file=file, changed=key):
                    self.run_step(file, changes={key: value})
            for env in ({"FAIL_LOOKUP": "1"}, {"REPLY": "{}"}, {"REPLY": "not-json"},
                        {"PR_NUMBER": "", "lookup": False}, {"PR_NUMBER": "0", "lookup": False}, {"CREATED_HEAD_SHA": "", "lookup": False}):
                with self.subTest(file=file, env=env):
                    self.run_step(file, **env)

    def test_every_attempt_to_publish_must_verify_even_with_missing_outputs(self):
        for file, condition in [
            ("post-merge-status.yml", "steps.freshness.outputs.publish == 'true'"),
            ("aggregate-ci-lane-history.yml", "steps.payload.outputs.changed == 'true'"),
        ]:
            with self.subTest(file=file):
                steps = self.jobs(file)["open-pr"]["steps"]
                creator = next(step for step in steps if step.get("id") == "create-pr")
                self.assertEqual(creator.get("if"), condition)
                self.assertEqual(verification(file).get("if"), condition)
                self.assertLess(steps.index(creator), steps.index(verification(file)))

    @staticmethod
    def jobs(file):
        raw = (ROOT / ".github/workflows" / file).read_text(encoding="utf-8")
        return yaml.load(raw, Loader=yaml.BaseLoader)["jobs"]

    def test_publisher_refuses_missing_or_unrecognized_decisions(self):
        for file, name, key in [
            ("post-merge-status.yml", "Require a freshness decision", "PUBLISH"),
            ("aggregate-ci-lane-history.yml", "Require a change decision", "CHANGED"),
        ]:
            steps = self.jobs(file)["open-pr"]["steps"]
            step = next(step for step in steps if step.get("name") == name)
            self.assertLess(steps.index(step), next(i for i, v in enumerate(steps) if v.get("id") == "create-pr"))
            self.assertNotIn("if", step)
            self.assertIn(key, step["env"])
            for value in ("true", "false", "", "unknown"):
                with self.subTest(file=file, value=value):
                    run = subprocess.run(["bash", "-c", step["run"]], capture_output=True, timeout=10,
                                         env={key: value})
                    self.assertEqual(run.returncode == 0, value in {"true", "false"}, run)

    def test_changed_history_requires_current_default_branch_before_writing(self):
        steps = self.jobs("aggregate-ci-lane-history.yml")["open-pr"]["steps"]
        checkout = next(step for step in steps if step.get("uses", "").startswith("actions/checkout@"))
        self.assertEqual(checkout["with"]["ref"], "${{ github.sha }}")
        writer = next(i for i, step in enumerate(steps) if step.get("id") == "create-pr")
        guard = steps[writer - 1]
        self.assertEqual(guard["if"], steps[writer]["if"])
        self.assertEqual(guard["env"]["DEFAULT_BRANCH"], "${{ github.event.repository.default_branch }}")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "gh").write_text(STUB)
            (root / "gh").chmod(0o755)
            for tip in ("a" * 40, "d" * 40, "", "not-an-object"):
                log = root / "log"
                log.write_text("")
                env = dict(PATH=directory + os.pathsep + os.environ["PATH"], SWEEP="1",
                           GH_SPY_LOG=str(log), GITHUB_REPOSITORY="fixture/repo",
                           DEFAULT_BRANCH="main", TIP=tip, GITHUB_SHA="a" * 40)
                run = subprocess.run(["bash", "-c", guard["run"]], cwd=root, capture_output=True,
                                     text=True, timeout=10, env=env)
                self.assertEqual(run.returncode == 0, tip == "a" * 40, run)
                self.assertEqual(json.loads(log.read_text()),
                                 ["api", "repos/fixture/repo/branches/main", "--jq", ".commit.sha"])

    def test_history_stages_only_a_real_change(self):
        steps = self.jobs("aggregate-ci-lane-history.yml")["open-pr"]["steps"]
        step = next(step for step in steps if step.get("id") == "payload")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            out = root / "output"
            src = root / "generated/ci-lane-history.json"
            dest = root / ".ci/metrics/ci-lane-history.json"
            src.parent.mkdir()
            dest.parent.mkdir(parents=True)
            src.write_text(json.dumps({"schema_version": 1, "lanes": {},
                                       "validation": {"source_run_ids": []}}))
            dest.write_text("old")
            for expected in ("true", "false", None):
                out.write_text("")
                if expected is None:
                    src.unlink()
                run = subprocess.run(["bash", "-c", step["run"]], cwd=root, text=True,
                                     capture_output=True, timeout=10,
                                     env=dict(PATH=os.environ["PATH"], PAYLOAD_DIR=directory,
                                              GITHUB_OUTPUT=str(out)))
                self.assertEqual(run.returncode == 0, expected is not None, run)
                self.assertEqual(out.read_text().splitlines(),
                                 [f"changed={expected}"] if expected else [])
                if expected:
                    self.assertEqual(src.read_bytes(), dest.read_bytes())

    def test_status_has_one_conservative_sweep_and_explicit_change_decisions(self):
        jobs = self.jobs("post-merge-status.yml")
        self.assertEqual(set(jobs), {"generate", "open-pr", "supersede-stale"})
        self.assertEqual(jobs["open-pr"]["if"], "needs.generate.outputs.changed == 'true'")
        self.assertEqual(jobs["supersede-stale"]["if"], "needs.generate.outputs.changed == 'false'")
        self.assertEqual(jobs["generate"]["outputs"]["changed"], "${{ steps.payload.outputs.changed }}")
        step = next(s for s in jobs["generate"]["steps"] if s.get("name") == "Report current generated state")
        for value in ("false", "", "unknown"):
            run = subprocess.run(["bash", "-c", step["run"]], capture_output=True, timeout=10,
                                 env={"CHANGED": value})
            self.assertEqual(run.returncode == 0, value == "false", run)

    def test_close_only_the_unchanged_stale_non_draft_at_the_regenerated_tip(self):
        step = self.jobs("post-merge-status.yml")["supersede-stale"]["steps"][0]
        base = "a" * 40
        proposal = dict(number=123, state="OPEN", isCrossRepository=False, isDraft=False,
                        headRefName="automation/post-merge-status", headRefOid="b" * 40,
                        baseRefName="main", baseRefOid=base,
                        body="<!-- post-merge-status: source_sha=" + "c" * 40 + " -->")
        for changes, overrides, close in [
            ({}, {}, True),
            ({"isDraft": True}, {}, False),
            ({"isCrossRepository": True}, {}, False),
            ({"baseRefName": "other"}, {}, False),
            ({"headRefName": "other"}, {}, False),
            ({"body": "unrelated " + chr(96) + "c" * 40 + chr(96)}, {}, False),
            ({"body": proposal["body"].replace("c" * 40, base)}, {}, False),
            ({}, {"COMPARISON": '{"status":"diverged","ahead_by":1}'}, False),
            ({}, {"TIP": "d" * 40}, False),
            ({}, {"REREAD": json.dumps(dict(proposal, isDraft=True))}, False),
            ({}, {"REREAD": json.dumps(dict(proposal, headRefOid="d" * 40))}, False),
        ]:
            with self.subTest(changes=changes, overrides=overrides), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                (root / "gh").write_text(STUB)
                (root / "gh").chmod(0o755)
                log = root / "calls"
                env = dict(PATH=directory + os.pathsep + os.environ["PATH"], SWEEP="1",
                           GH_SPY_LOG=str(log), REPOSITORY="fixture/repo", DEFAULT_BRANCH="main",
                           TIP=base, GITHUB_SHA=base, REPLY=json.dumps({**proposal, **changes}))
                run = subprocess.run(["bash", "-c", step["run"]], cwd=root, capture_output=True,
                                     text=True, timeout=10, env={**env, **overrides})
                self.assertEqual(run.returncode, 0, run)
                calls = [json.loads(line) for line in log.read_text().splitlines()]
                closes = [c[:5] for c in calls if c[:2] == ["pr", "close"]]
                self.assertEqual(closes, [["pr", "close", "123", "--repo", "fixture/repo"]] if close else [])


if __name__ == "__main__":
    unittest.main()
