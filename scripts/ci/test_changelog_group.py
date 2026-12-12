"""Execute the actual Changelog shell entry with synthetic native Git and REST data."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]
REPOSITORY = "EffortlessMetrics/perl-lsp-swarm"
WORKFLOW = yaml.safe_load((ROOT / ".github/workflows/changelog-advisory.yml").read_bytes())
JOB = WORKFLOW["jobs"]["changelog-disposition"]
STEPS = {s.get("id", s["name"]): s for s in JOB["steps"]}


class ChangelogGroupTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.work = self.root / "repo"
        self.work.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        def git(*args):
            return subprocess.check_output(["git", *args], cwd=self.work, text=True).strip()
        git("init", "-q", "-b", "main")
        git("config", "user.email", "fixture@example.invalid")
        git("config", "user.name", "fixture")
        git("commit", "--allow-empty", "-qm", "base")
        self.b = git("rev-parse", "HEAD")
        git("switch", "-qc", "source")
        (self.work / "policy.md").write_text("member change\n")
        git("add", ".")
        git("commit", "-qm", "member")
        self.h = git("rev-parse", "HEAD")
        git("switch", "-q", "main")
        git("merge", "-q", "--squash", self.h)
        git("commit", "-qm", "queue squash")
        self.g = git("rev-parse", "HEAD")
        self.ref = f"refs/heads/gh-readonly-queue/main/pr-73-{self.b}"
        self.assertNotEqual(self.h, self.g)
        self.assertEqual(git("rev-parse", self.g + "^{tree}"), git("rev-parse", self.h + "^{tree}"))
        self.assertEqual(git("show", "-s", "--format=%P", self.g), self.b)
        module = self.work / "scripts/ci/capture_group_advisory_member.sh"
        module.parent.mkdir(parents=True)
        shutil.copyfile(ROOT / "scripts/ci/capture_group_advisory_member.sh", module)
        def shim(name, contents):
            f = self.bin / name
            f.write_text(contents)
            f.chmod(0o755)
        shim("gh", '''#!/usr/bin/env bash
set -eu
[[ "$1" == api && "${GH_TOKEN:-}" == fixture-read ]]
case "$2" in
  "repos/$GITHUB_REPOSITORY/pulls/73") cat "$RUNNER_TEMP/pr.json";;
  "repos/$GITHUB_REPOSITORY/git/ref/heads/main") cat "$RUNNER_TEMP/live-base";;
  "repos/$GITHUB_REPOSITORY/git/ref/${GITHUB_REF#refs/}") cat "$RUNNER_TEMP/live-group";;
  *) exit 97;;
esac
''')
        shim("cargo", '''#!/usr/bin/env python3
import json, os, pathlib, sys
assert 'GH_TOKEN' not in os.environ
args=sys.argv[1:]
if args == ['xtask','changelog','check','--self-test']:
    sys.exit(0)
d=pathlib.Path(os.environ['RUNNER_TEMP'])
assert args == ['xtask','changelog','check','--base',os.environ['BASE'],'--changed-files',str(d/'advisory-changed-files'),'--pr-body-file',str(d/'changelog-body')]
assert (d/'advisory-changed-files').read_text().splitlines()==['policy.md']
assert (d/'changelog-body').read_text()==json.loads((d/'pr.json').read_bytes())['body']
sys.exit(int(os.environ.get('PRODUCT_EXIT','0')))
''')
        self.pr = dict(number=73, state="open", draft=False, title="docs: scope (#12)",
                       body='Changelog-Exemption: docs only\n$(exit 27)\n::warning::sample',
                       labels=[{"name": "🌾"}, {"name": "type:docs"}],
                       head={"sha": self.h, "repo": {"id": 1244101844}},
                       base={"sha": self.b, "repo": {"id": 1244101844}, "ref": "main"})
        digest = json.dumps([self.pr["title"], self.pr["body"], ["type:docs", "🌾"]],
                            ensure_ascii=False, separators=(",", ":")).encode()
        (self.root / "event.json").write_text(json.dumps({"action": "checks_requested", "repository": {"id": 1244101844},
             "merge_group": {"head_sha": self.g, "base_sha": self.b, "base_ref": "refs/heads/main", "head_ref": self.ref}}))
        (self.root / "live-base").write_text(self.b)
        (self.root / "live-group").write_text(self.g)
        self.env = dict(PATH=str(self.bin) + os.pathsep + os.environ["PATH"], RUNNER_TEMP=str(self.root),
             GITHUB_EVENT_PATH=str(self.root / "event.json"), GITHUB_EVENT_NAME="merge_group", GITHUB_SHA=self.g,
             GITHUB_WORKFLOW_SHA=self.g, GITHUB_REF=self.ref, GITHUB_REPOSITORY=REPOSITORY,
             GITHUB_REPOSITORY_ID="1244101844", GITHUB_RUN_ID="51", GITHUB_RUN_ATTEMPT="3",
             GITHUB_WORKFLOW_REF=f"{REPOSITORY}/.github/workflows/merge-group-title-check.yml@{self.ref}",
             MEMBER_HEAD=self.h, MEMBER_NUMBER="73", MEMBER_SUBJECT=f"{self.b}:{self.g}:51:3",
             MEMBER_METADATA_SHA256=hashlib.sha256(digest).hexdigest(), BASE=self.b)

    def execute(self, step, *, good=True, **overrides):
        (self.root / "pr.json").write_text(json.dumps(self.pr))
        env = self.env | overrides
        if 'GH_TOKEN' in STEPS[step].get('env', {}):
            env['GH_TOKEN'] = 'fixture-read'
        result = subprocess.run(["bash", "-eo", "pipefail", "-c", STEPS[step]["run"]],
                                env=env, cwd=self.work, capture_output=True, text=True)
        self.assertEqual(result.returncode == 0, good, (step, result.stderr))

    def test_actual_group_entry_config_and_disposition_argv(self):
        self.execute("member")
        self.execute("Config self-test (parse + render samples)")
        self.execute("disposition")
        self.execute("current_member")
        self.execute("disposition", good=False, PRODUCT_EXIT="2")
        self.assertEqual(WORKFLOW[True].keys(), {"workflow_call", "workflow_dispatch"})
        caller = yaml.safe_load((ROOT / ".github/workflows/merge-group-title-check.yml").read_bytes())["jobs"]
        call = caller["changelog-group"]
        self.assertEqual(call["needs"], "validate-title")
        self.assertEqual(call["uses"], "./.github/workflows/changelog-advisory.yml")
        self.assertEqual(set(call["with"]), set(WORKFLOW[True]["workflow_call"]["inputs"]))
        for field, expression in call["with"].items():
            self.assertEqual(expression, "${{ needs.validate-title.outputs." + field + " }}")
            self.assertIn(field, caller["validate-title"]["outputs"])
        self.assertEqual(call["permissions"], {"contents": "read", "pull-requests": "read"})
        self.assertEqual(caller["validate-title"].get("needs"), None)
        self.assertFalse(STEPS["Checkout"]["with"]["persist-credentials"])
        for name in ["member", "current_member", "disposition"]:
            self.assertEqual(STEPS[name]["if"], "github.event_name == 'merge_group'")

    def test_refuse_stale_run_or_member_or_metadata(self):
        self.execute("member")
        for key, value in (("MEMBER_NUMBER", "74"), ("GITHUB_RUN_ATTEMPT", "4"),
                           ("GITHUB_WORKFLOW_REF", "another/workflow"), ("MEMBER_SUBJECT", ""),
                           ("GITHUB_SHA", self.h), ("MEMBER_HEAD", self.g), ("MEMBER_HEAD", self.b),
                           ("MEMBER_METADATA_SHA256", "a"*64)):
            self.execute("member", good=False, **{key: value})
        for key, value in (("title", "moved (#9)"), ("body", "edited body"), ("labels", []),
                           ("draft", True), ("state", "closed"), ("head", {"sha": self.g, "repo": {"id": 1244101844}})):
            old, self.pr[key] = self.pr[key], value
            self.execute("current_member", good=False)
            self.pr[key] = old
        self.execute("current_member")
        for which, old in (("base", self.b), ("group", self.g)):
            (self.root / ("live-" + which)).write_text(self.h)
            self.execute("current_member", good=False)
            (self.root / ("live-" + which)).write_text(old)
        subprocess.run(["git", "checkout", "-q", self.h], cwd=self.work, check=True)
        self.execute("current_member", good=False)


if __name__ == "__main__":
    unittest.main()
