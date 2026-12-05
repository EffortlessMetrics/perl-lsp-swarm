"""Keep the bootstrap Compile handoff equivalent to the original six jobs."""
import os
from pathlib import Path
import shlex
import subprocess
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]
HELPER = ROOT / "scripts/ci/installer_auxiliary_contracts.sh"
WORKFLOWS = ["active-authority-contract", "agent-authority-status", "legacy-authority-banners",
             "reload-lifecycle-authority", "composite-action-contracts"]


def normalized(command):
    words = shlex.split(command.replace("\\\n", " "))
    if words[:3] == ["python3", "-m", "unittest"]:
        return tuple(words[:3] + sorted(words[3:]))
    return tuple(words)


class InstallerAuxiliaryContracts(unittest.TestCase):
    def test_all_six_jobs_keep_their_exact_commands(self):
        guards = []
        commands = set()
        for name in WORKFLOWS:
            source = ROOT / f".github/workflows/{name}.yml"
            for job in yaml.safe_load(source.read_text())["jobs"].values():
                guards.append(job["if"])
                self.assertEqual(job["runs-on"], "ubuntu-24.04")
                for step in job["steps"]:
                    if "run" in step:
                        commands.add(normalized(step["run"]))
                    else:
                        self.assertTrue(step["uses"].startswith("actions/checkout@"))
                        self.assertNotIn("ref", step.get("with", {}))  # default native preview
        self.assertEqual(len(guards), 6)
        self.assertEqual(len(set(guards)), 1)
        self.assertIn("github.event.action == 'opened'", guards[0])
        self.assertIn("format('codex/19326-native-queue-bootstrap-{0}', github.event.pull_request.head.sha)", guards[0])
        helper_commands = {normalized(line.removeprefix("run_suite ")) for line in
                           HELPER.read_text().splitlines() if line.startswith("run_suite ")}
        self.assertEqual(helper_commands, commands)

    def test_refuse_inconsistent_subject_and_propagate_a_child_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = {**os.environ, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}
            def git(*args):
                return subprocess.check_output(["git", "-c", "user.name=fixture", "-c",
                                                "user.email=test@example.org", *args],
                                               cwd=root, env=env, text=True).strip()
            git("init", "-q")
            git("commit", "--allow-empty", "-qm", "base")
            base = git("rev-parse", "HEAD")
            git("update-ref", "refs/remotes/origin/main", base)
            git("commit", "--allow-empty", "-qm", "candidate")
            head = git("rev-parse", "HEAD")
            preview = git("commit-tree", "HEAD^{tree}", "-p", base, "-p", head, "-m", "preview")
            git("checkout", "--detach", "-q", preview)
            with tempfile.TemporaryDirectory() as tools:
                fake = Path(tools) / "python3"
                fake.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >> "$CALLS"\nexit "${CHILD_RESULT:-0}"\n')
                fake.chmod(0o755)
                calls = Path(tools) / "calls"
                env.update(PATH=tools + os.pathsep + env["PATH"], CALLS=str(calls))

                def run(b, h, p, **extra):
                    return subprocess.run(["bash", str(HELPER), b, h, p], cwd=root,
                                          env={**env, **extra}, capture_output=True)

                self.assertEqual(run(base, head, preview).returncode, 0)
                self.assertEqual(len(calls.read_text().splitlines()), 6)
                calls.unlink()
                self.assertNotEqual(run(base, head, preview, CHILD_RESULT="1").returncode, 0)
                self.assertEqual(len(calls.read_text().splitlines()), 6)
                calls.unlink()
                for bad in [(base, head, head), (base, base, preview), (head, head, preview)]:
                    self.assertNotEqual(run(*bad).returncode, 0)
                (root / "unexpected").touch()
                self.assertNotEqual(run(base, head, preview).returncode, 0)
                (root / "unexpected").unlink()
                git("update-ref", "refs/remotes/origin/main", head)
                self.assertNotEqual(run(base, head, preview).returncode, 0)
                self.assertFalse(calls.exists())
