"""Run the actual PR verifier loader with a protected base and a conflicting preview."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import yaml

from scripts.ci import test_verify_bootstrap_pr as fixtures
from scripts.ci.verify_bootstrap_pr import ROUTES

ROOT = Path(__file__).resolve().parents[2]
PATH = "scripts/ci/verify_bootstrap_pr.py"


class AdmissionPolicySource(unittest.TestCase):
    def test_all_verified_jobs_load_the_same_protected_policy(self):
        commands = set()
        total = 0
        for workflow in sorted(ROUTES):
            source = yaml.safe_load((ROOT / ".github/workflows" / workflow).read_bytes())
            self.assertEqual(source["env"]["ADMISSION_BASE"], "${{ github.event.pull_request.base.sha }}")
            self.assertNotIn("ADMISSION_POLICY", source["env"])
            guards = [step["run"] for job in source["jobs"].values() for step in job.get("steps", [])
                      if step.get("id") in {"bootstrap", "prework"}]
            self.assertEqual(len(guards), 5 if workflow == "ci.yml" else 3)
            total += len(guards)
            commands.update(guards)
        self.assertEqual(total, 11)
        self.assertEqual(len(commands), 1)
        self.exercise_loader(commands.pop())

    def exercise_loader(self, command):
        with tempfile.TemporaryDirectory() as directory:
            temp = Path(directory)
            gh = temp / "gh"
            # Reject writes and unrecognized GETs; P contains a deliberately unusable verifier.
            gh.write_text(f"#!{sys.executable}\n" + """import json, pathlib, sys
here = pathlib.Path(__file__).parent
assert __import__('os').environ['GH_HOST'] == 'github.com'
args = sys.argv[1:]
assert args[0] == 'api'
prefix = 'repos/EffortlessMetrics/perl-lsp-swarm/'
provider = json.loads((here/'provider.json').read_text())
if args[1:3] == ['-H', 'Accept: application/vnd.github.raw+json']:
    assert len(args) == 4 and args[3].startswith(prefix + 'contents/scripts/ci/verify_bootstrap_pr.py?ref=')
    ref = args[3].split('=')[-1]
    (here/'fetched').write_text(ref)
    sys.stdout.write((here/ref).read_text())
elif args[1:] == [prefix + 'branches/main', '--jq', 'select(.protected == true and .name == "main") | .commit.sha']:
    branch = provider['branches/main']
    print(branch['commit']['sha'] if branch['protected'] and branch['name'] == 'main' else '')
else:
    assert len(args) == 2 and args[1].startswith(prefix)
    print(json.dumps(provider[args[1][len(prefix):]]))
""")
            gh.chmod(0o755)
            policy = (ROOT / PATH).read_bytes()
            parent = fixtures.Bootstrap()
            for renamed in (False, True):
                for head_ref in ("feature/consumer", "ci/19705-restore-ordinary-qualification"):
                    with self.subTest(head=head_ref, changed=renamed):
                        env, event, provider = parent.fixture(True, head_ref=head_ref)
                        b = event["pull_request"]["base"]["sha"]
                        p = env["GITHUB_SHA"]
                        (temp / b).write_bytes(policy)
                        (temp / p).write_text("raise SystemExit('untrusted preview verifier executed')\n")
                        if renamed:
                            provider[f"pulls/{event['number']}"]["head"]["ref"] += "-new"
                        (temp / "provider.json").write_text(json.dumps(provider))
                        (temp / "event").write_text(json.dumps(event))
                        (temp / "outputs").write_text("")
                        # A candidate process can export an ordinary environment variable.
                        # Neither that ref nor the deliberately invalid P verifier is authoritative.
                        env.update(ADMISSION_BASE=b, ADMISSION_POLICY=p, GH_HOST="untrusted.invalid", GITHUB_EVENT_PATH=str(temp/"event"),
                                   GITHUB_OUTPUT=str(temp/"outputs"))
                        run = subprocess.run(["bash","-c",command], cwd=temp, text=True, capture_output=True,
                                             env={**os.environ,**env,"PATH":str(temp)+":"+os.environ["PATH"]})
                        self.assertEqual((temp/"fetched").read_text(), b)
                        self.assertEqual(run.returncode == 0, not renamed, run.stderr)
                        self.assertEqual(bool((temp/"outputs").read_text()), not renamed)
                        self.assertNotIn("untrusted preview verifier executed", run.stderr)
