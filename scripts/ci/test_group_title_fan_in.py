"""Exercise the native group title dependency and the existing aggregate with no network."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml

from scripts.ci.test_evaluate_ci_gate import applicable_needs
from scripts.ci import group_review_subject as review
from scripts.ci.test_native_group_members import Fixture

ROOT = Path(__file__).resolve().parents[2]
GROUP = yaml.safe_load((ROOT / ".github/workflows/ci-group.yml").read_bytes())
ADMISSION = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_bytes())
B, G = "1" * 40, "2" * 40


class TitleFanInTests(unittest.TestCase):
    def test_native_edge_is_group_only_and_preserves_the_title_owner(self):
        self.assertEqual(set(GROUP[True]), {"merge_group"})
        jobs = GROUP["jobs"]
        self.assertEqual(jobs["merge-gate"]["needs"].count("validate-title"), 1)
        self.assertNotIn("validate-title", ADMISSION["jobs"]["merge-gate"]["needs"])
        title = jobs["validate-title"]
        self.assertEqual(title["name"], "validate-title")
        self.assertEqual(title["if"], "always()")
        self.assertEqual(title["needs"], "review-member")
        self.assertEqual(title["steps"][0]["env"], {
            "MEMBER_RESULT": "${{ needs.review-member.result }}",
            **{f"MEMBER_{key.upper()}": "${{ needs.review-member.outputs." + key + " }}"
               for key in ("number", "head", "subject")},
        })
        self.assertNotIn("secrets", title)
        self.assertEqual(set(title["permissions"].values()), {"read"})
        self.assertEqual([s["uses"] for s in title["steps"] if "uses" in s],
                         ["actions/github-script@3a2844b7e9c422d3c10d287c895573f7108da1b3"])

    def title(self, text):
        script = GROUP["jobs"]["validate-title"]["steps"][0]["with"]["script"]
        api = Fixture(base=B, group=G, number=37, run_id=123, attempt=2)
        api.rows[review.PREFIX + "/branches/main"] = {"protected": True, "commit": {"sha": B}}
        api.pr.update(title=text, body="", updated_at="2026-12-01T12:00:00Z")
        record = review.bind(api, api.event, api.env)
        # The only API method exposed to the producer is an inert read of PR 37.
        harness = """
          const [body, payload, pr] = JSON.parse(require('node:fs').readFileSync(0));
          const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;
          let reads = 0;
          const get = async ({pull_number}) => {
            require('node:assert/strict').equal(pull_number, 37);
            ++reads;
            return {data: pr};
          };
          const core = {info(){}, setFailed(){process.exitCode=1}};
          new AsyncFunction('github','context','core',body)(
            {rest:{pulls:{get}}}, {eventName:'merge_group', payload, sha:process.env.GITHUB_SHA,
              ref:process.env.GITHUB_REF, repo:{owner:'fixture',repo:'fixture'}}, core
          ).then(()=>require('node:assert/strict').equal(reads,1)).catch(e=>{ console.error(e);process.exitCode=2; });
        """
        env = {**os.environ, **api.env, "MEMBER_RESULT": "success",
               **{"MEMBER_" + k.upper(): record[k] for k in ("number", "head", "subject")}}
        result = subprocess.run(["node", "-e", harness], input=json.dumps([script, api.event, api.pr]), env=env,
                                capture_output=True, text=True, check=False)
        self.assertIn(result.returncode, (0, 1), result.stderr)
        return "success" if result.returncode == 0 else "failure"

    def test_real_title_result_reaches_the_gate(self):
        summary = next(s["run"] for s in GROUP["jobs"]["merge-gate"]["steps"] if s.get("name") == "Gate summary")
        stamp = f"{B}:{G}:123:2"
        emitter = GROUP["jobs"]["validate-title"]["steps"][-1]
        gate = next(s for s in GROUP["jobs"]["merge-gate"]["steps"] if s.get("name") == "Gate summary")
        expected = "${{ format('{0}:{1}:{2}:{3}', github.event.merge_group.base_sha, github.sha, github.run_id, github.run_attempt) }}"
        self.assertEqual(expected, gate["env"]["TITLE_SUBJECT"])
        self.assertEqual(expected, emitter["env"]["TITLE_SUBJECT"])
        with tempfile.NamedTemporaryFile() as output:
            subprocess.run(["bash", "-ec", emitter["run"]], check=True,
                           env={"TITLE_SUBJECT": stamp, "GITHUB_OUTPUT": output.name})
            self.assertEqual(output.read().decode(), f"subject={stamp}\n")
        event_file = Path(self.enterContext(tempfile.TemporaryDirectory())) / "event.json"
        event_file.write_text(json.dumps({
            "action": "checks_requested",
            "merge_group": {"base_sha": B, "head_sha": G, "base_ref": "refs/heads/main"},
        }))
        selector = {"result": "success", "outputs": {
            "tested_sha": G, "perimeter_subject": stamp, "cpan_bounded": "false", "package_all": "false", "self_tests": "false", "cargo_security": "false",
        }}
        for outcome, green in [(self.title("Group subject (#37)"), True),
                               (self.title("No issue reference"), False),
                               ("skipped", False), ("cancelled", False), (None, False),
                               ("stale_attempt", False), ("wrong_base", False),
                               ("wrong_group", False), ("wrong_run", False), ("no_stamp", False)]:
            with self.subTest(outcome=outcome):
                needs = applicable_needs(group=True)
                needs["rust-small-result"] = {"result": "success", "outputs": {"subject": stamp}}
                if outcome is None:
                    del needs["validate-title"]
                else:
                    disputed = {"stale_attempt": f"{B}:{G}:123:1", "wrong_base": f"{G}:{G}:123:2",
                                "wrong_group": f"{B}:{B}:123:2", "wrong_run": f"{B}:{G}:456:2", "no_stamp": ""}
                    needs["validate-title"] = {"result": "success" if outcome in disputed else outcome,
                                               "outputs": {"subject": disputed.get(outcome, stamp)}}
                needs["cpan-corpus-bounded"] = {"result": "skipped"}
                needs["ci-gate-self-tests"] = {"result": "skipped"}
                needs["cargo-audit"] = {"result": "skipped"}
                needs["cargo-deny"] = {"result": "skipped"}
                needs["publish-dry-run"] = {"result": "skipped"}
                env = {"GITHUB_EVENT_PATH": str(event_file), "GITHUB_SHA": G,
                       "GITHUB_EVENT_NAME": "merge_group", "GITHUB_RUN_ID": "123", "GITHUB_RUN_ATTEMPT": "2",
                       "SECURITY_SELECTOR": json.dumps(selector),
                       "SELF_TEST_SELECTOR": json.dumps(selector), "PACKAGE_SELECTOR": json.dumps(selector), "CPAN_SELECTOR": json.dumps(selector), "PATH": os.environ["PATH"], "GITHUB_STEP_SUMMARY": os.devnull,
                       "TITLE_SUBJECT": stamp, "EVENT_NAME": "merge_group", "NEEDS_JSON": json.dumps(needs)}
                run = subprocess.run(["bash", "-ec", summary], cwd=ROOT, env=env,
                                     capture_output=True, text=True)
                self.assertEqual(run.returncode == 0, green, run.stdout + run.stderr)
                if not green:
                    self.assertIn("validate-title=", run.stdout + run.stderr)
