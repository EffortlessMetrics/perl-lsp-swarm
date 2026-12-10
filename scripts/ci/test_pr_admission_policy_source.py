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
    def test_all_six_paid_readers_require_one_exact_receipt(self):
        sites = {
            "em-ci-routed-rust.yml": ("route-rust-small", "rust-small-github", "rust-small-result"),
            "ripr.yml": ("route-ripr", "ripr-github", "ripr"),
        }
        base, head, preview = (char * 40 for char in "bac")
        subject = f"subject={base}:{head}:{preview}:987:1\n"
        cases = {
            "valid": (subject, 0),
            "missing": ("", 0),
            "wrong base": (subject.replace(base, "d" * 40), 0),
            "wrong head": (subject.replace(head, "d" * 40), 0),
            "wrong preview": (subject.replace(preview, "d" * 40), 0),
            "wrong run": (subject.replace(":987:", ":986:"), 0),
            "wrong attempt": (subject.replace(":1\n", ":2\n"), 0),
            "extra field": (subject + "other=1\n", 0),
            "duplicate subject": (subject * 2, 0),
            "extra newline": (subject + "\n", 0),
            "missing newline": (subject.rstrip("\n"), 0),
            "invalid bytes": (subject + "\x00", 0),
            "failed after write": (subject, 9),
        }
        with tempfile.TemporaryDirectory() as directory:
            temp = Path(directory)
            gh = temp / "gh"
            gh.write_text("""#!/bin/sh
set -eu
case "$2" in
    repos/EffortlessMetrics/perl-lsp-swarm/branches/main) echo "$ADMISSION_BASE" ;;
    -H)
        test "$4" = "repos/EffortlessMetrics/perl-lsp-swarm/contents/scripts/ci/verify_bootstrap_pr.py?ref=$ADMISSION_BASE"
        cat "$FIXTURE_POLICY" ;;
    *) exit 2 ;;
esac
""")
            gh.chmod(0o755)
            policy = temp / "policy.py"
            policy.write_text("""import os
from pathlib import Path
with Path(os.environ["GITHUB_OUTPUT"]).open("ab") as output:
    output.write(Path(os.environ["FIXTURE_BYTES"]).read_bytes())
raise SystemExit(int(os.environ["FIXTURE_EXIT"]))
""")
            output, payload = temp / "output", temp / "payload"
            for filename, jobs in sites.items():
                workflow = yaml.safe_load((ROOT / ".github/workflows" / filename).read_bytes())
                for job, step_id in zip(jobs, ("bootstrap", "prework", "bootstrap")):
                    loader = next(s for s in workflow["jobs"][job]["steps"] if s.get("id") == step_id)
                    condition = "github.event_name == 'pull_request'"
                    if job == jobs[-1]:
                        condition = "success() && " + condition
                    self.assertEqual(loader["if"], condition)
                    self.assertNotIn("continue-on-error", loader)
                    self.assertNotIn("continue-on-error", workflow["jobs"][job])
                    for case, (data, status) in cases.items():
                        with self.subTest(workflow=filename, job=job, case=case):
                            output.write_bytes(b"")
                            payload.write_bytes(data.encode())
                            env = dict(PATH=f"{temp}:{os.environ['PATH']}", ADMISSION_BASE=base,
                                       PR_HEAD=head, GITHUB_SHA=preview, GITHUB_RUN_ID="987",
                                       GITHUB_RUN_ATTEMPT="1", GITHUB_OUTPUT=str(output),
                                       FIXTURE_POLICY=str(policy), FIXTURE_BYTES=str(payload),
                                       FIXTURE_EXIT=str(status))
                            proc = subprocess.run(["bash", "-c", loader["run"]], env=env,
                                                  cwd=temp, capture_output=True, text=True)
                            self.assertEqual(proc.returncode == 0, case == "valid", proc.stderr)
                            self.assertEqual(output.read_bytes(), subject.encode() if case == "valid" else b"")
                    with self.subTest(workflow=filename, job=job, case="head wiring"):
                        self.assertEqual(loader["env"].get("PR_HEAD"), "${{ github.event.pull_request.head.sha }}")


    def test_all_verified_jobs_load_the_same_protected_policy(self):
        sources = {}
        total = 0
        for workflow in sorted(ROUTES):
            source = yaml.safe_load((ROOT / ".github/workflows" / workflow).read_bytes())
            self.assertEqual(source["env"]["ADMISSION_BASE"], "${{ github.event.pull_request.base.sha }}")
            self.assertNotIn("ADMISSION_POLICY", source["env"])
            guards = [step["run"] for job in source["jobs"].values() for step in job.get("steps", [])
                      if step.get("id") in {"bootstrap", "prework"}]
            self.assertEqual(len(guards), 5 if workflow == "ci.yml" else 3)
            total += len(guards)
            self.assertEqual(len(set(guards)), 1)
            sources[workflow] = guards[0]
        self.assertEqual(total, 11)
        self.assertEqual(sources["em-ci-routed-rust.yml"], sources["ripr.yml"])
        # The protected base/first-install lookup is identical in every paid caller.
        selections = {command.split("fi\n", 1)[0] for command in sources.values()}
        self.assertEqual(len(selections), 1)
        for command in set(sources.values()):
            self.exercise_loader(command)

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
                        env.update(ADMISSION_BASE=b, PR_HEAD=event["pull_request"]["head"]["sha"], ADMISSION_POLICY=p, GH_HOST="untrusted.invalid", GITHUB_EVENT_PATH=str(temp/"event"),
                                   GITHUB_OUTPUT=str(temp/"outputs"))
                        run = subprocess.run(["bash","-c",command], cwd=temp, text=True, capture_output=True,
                                             env={**os.environ,**env,"PATH":str(temp)+":"+os.environ["PATH"]})
                        self.assertEqual((temp/"fetched").read_text(), b)
                        self.assertEqual(run.returncode == 0, not renamed, run.stderr)
                        self.assertEqual(bool((temp/"outputs").read_text()), not renamed)
                        self.assertNotIn("untrusted preview verifier executed", run.stderr)
