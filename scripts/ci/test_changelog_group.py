"""Run the group advisory's checked-in shell against real Git objects and controlled provider data."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = yaml.safe_load((ROOT / ".github/workflows/changelog-advisory.yml").read_bytes())
STEPS = {s["id"]: s for s in WORKFLOW["jobs"]["changelog-disposition"]["steps"] if "id" in s}


class ChangelogGroup(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                        GIT_AUTHOR_NAME="Fixture", GIT_COMMITTER_NAME="Fixture",
                        GIT_AUTHOR_EMAIL="fixture@example.invalid", GIT_COMMITTER_EMAIL="fixture@example.invalid")
        def git(*args):
            return subprocess.check_output(["git", *args], cwd=self.root, env=self.env, text=True).strip()
        git("init", "-q")
        git("commit", "-q", "--allow-empty", "-m", "base")
        base = git("rev-parse", "HEAD")
        (self.root / "policy.md").write_text("reviewed\n")
        git("add", "policy.md")
        git("commit", "-qm", "member")
        head = git("rev-parse", "HEAD")
        group = git("commit-tree", "HEAD^{tree}", "-p", base, "-m", "native squash fixture")
        git("checkout", "-q", "--detach", group)
        self.env.update(PATH=str(self.root) + ":" + os.environ["PATH"], GITHUB_EVENT_NAME="merge_group",
                        RUNNER_TEMP=str(self.root), GITHUB_WORKSPACE=str(self.root), BASE=base, HEAD=group,
                        GITHUB_SHA=group, MEMBER_NUMBER="73", MEMBER_HEAD=head, PR_NUMBER="73", EVENT_HEAD=head,
                        GITHUB_REPOSITORY="EffortlessMetrics/perl-lsp-swarm",
                        GITHUB_REF=f"refs/heads/gh-readonly-queue/main/pr-73-{base}",
                        GITHUB_RUN_ID="582", GITHUB_RUN_ATTEMPT="1", MEMBER_SUBJECT=f"{base}:{group}:582:1")
        self.pr = dict(number=73, state="open", draft=False, body="Changelog-Exemption: docs only",
                       labels=[dict(name="type:docs")], head=dict(sha=head, repo=dict(id=1244101844)),
                       base=dict(sha=base, ref="main", repo=dict(id=1244101844)))
        (self.root / "gh").write_text(
            '#!/bin/sh\n[ "$*" = "api repos/EffortlessMetrics/perl-lsp-swarm/pulls/73" ] || exit 8\n'
            'cat "$RUNNER_TEMP/live-pr.json"\n')
        (self.root / "gh").chmod(0o755)
        binary = self.root / "pr-policy-target/debug/xtask"
        binary.parent.mkdir(parents=True)
        binary.write_text("""#!/usr/bin/env python3
import json, os, pathlib, sys
p=pathlib.Path(os.environ['RUNNER_TEMP']); args=sys.argv[1:]
if 'methodology-gate' in args:
    doc=json.loads(pathlib.Path(args[args.index('--fixture')+1]).read_bytes())
    assert doc['pull_request']['number']==73 and doc['pull_request']['labels']==[{'name':'type:docs'}]
elif 'changelog' in args:
    assert os.environ['CHANGELOG_PR_BODY']=='Changelog-Exemption: docs only'
    assert pathlib.Path(args[args.index('--changed-files')+1]).read_text().splitlines()==['policy.md']
    assert args[args.index('--base')+1]==os.environ['BASE']
else:
    sys.exit(23)
""")
        binary.chmod(0o755)

    def execute(self, step, *, passes=True, **env):
        (self.root / "live-pr.json").write_text(json.dumps(self.pr))
        proc = subprocess.run(["bash", "-euc", STEPS[step]["run"]], cwd=self.root,
                              env=self.env | env, text=True, capture_output=True)
        self.assertEqual(proc.returncode == 0, passes, (step, proc.stderr))

    def test_live_member_and_actual_policy_command_inputs(self):
        for step in ("group_identity", "member", "changelog_disposition", "methodology", "current_member"):
            self.execute(step)

    def test_wrong_member_group_attempt_and_stale_head(self):
        for changes in ({"MEMBER_SUBJECT":""}, {"GITHUB_RUN_ATTEMPT":"2"}, {"MEMBER_NUMBER":"88"},
                        {"GITHUB_SHA":"a"*40}, {"MEMBER_HEAD":"0"*40}):
            self.execute("group_identity", passes=False, **changes)
        self.execute("member")
        self.pr["head"]["sha"] = "d"*40
        self.execute("member", passes=False)
        self.pr["head"]["sha"] = self.env["MEMBER_HEAD"]
        self.execute("member")
        self.pr["labels"] = []
        self.execute("current_member", passes=False)
        self.pr["number"] = 74
        self.execute("member", passes=False)

    def test_read_only_group_caller_and_visible_advisory(self):
        jobs = yaml.safe_load((ROOT / ".github/workflows/ci-group.yml").read_bytes())["jobs"]
        caller = jobs["changelog-group"]
        self.assertEqual(caller["needs"], "review-member")
        self.assertEqual(caller["uses"], "./.github/workflows/changelog-advisory.yml")
        self.assertEqual(caller["permissions"], {"contents":"read", "pull-requests":"read"})
        self.assertEqual(set(caller["with"]), set(WORKFLOW[True]["workflow_call"]["inputs"]))
        self.assertNotIn("changelog-group", jobs["integration-required"]["needs"])
        for idx in ("changelog_disposition", "methodology"):
            self.assertIn("github.event_name == 'pull_request'", STEPS[idx]["env"]["GH_TOKEN"])
        upload = WORKFLOW["jobs"]["changelog-disposition"]["steps"][-1]
        self.assertIn("steps.current_member.outcome == 'success'", upload["if"])


if __name__ == "__main__":
    unittest.main()
