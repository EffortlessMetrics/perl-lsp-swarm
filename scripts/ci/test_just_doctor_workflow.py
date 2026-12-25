"""Keep real-entrypoint doctor and hook bootstrap regressions reachable in CI.

This is a bounded contract for the existing self-test job, not a general YAML
validator or proof of all doctor checks. The queue selector needs PyYAML.
"""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/ci-gate-self-tests.yml"
JOB = "agent-preflight-self-test"
# The self-test workflow is dispatch-only since the native queue took over
# qualification (#19326). These paths keep selecting the Python suites on a
# merge group, through the same selector the queue runs.
QUEUE_SUITES = {
    "justfile": "test_just_doctor",
    "scripts/tests/test_just_doctor.py": "test_just_doctor",
    "scripts/githooks-bootstrap.sh": "test_githooks_bootstrap",
    "scripts/tests/test_githooks_bootstrap.py": "test_githooks_bootstrap",
}
COMMAND = (
    "python3 -B -m unittest scripts.tests.test_githooks_bootstrap "
    "scripts.tests.test_just_doctor "
    "scripts.ci.test_just_doctor_workflow -v"
)
WRAPPER_COMMAND = "bash scripts/tests/test-install-githooks-wrapper.sh"
INSTALL = """      - name: Install just for doctor regressions
        uses: taiki-e/install-action@d438492cf8a250514fa2d34b30bc3c0dc37c65ff
        with:
          tool: just@1.46.0
          fallback: none"""
RUN = f"""      - name: Run doctor entrypoint and CI route regressions
        shell: bash
        run: |
          set -euo pipefail
          just --version
          git --version
          bash --version
          {WRAPPER_COMMAND}
          {COMMAND}"""


def block(text, header, boundary):
    match = re.search(rf"^{re.escape(header)}\n(.*?)(?={boundary}|\Z)", text, re.M | re.S)
    if not match:
        raise AssertionError(f"missing workflow block: {header.strip()}")
    return match.group(0).rstrip()


def check_route(text):
    # Deliberately validate this workflow's small, literal YAML shape. Comments
    # cannot satisfy a trigger, installation, or executable-command obligation.
    text = "\n".join(line.split(" #", 1)[0].rstrip() for line in text.splitlines()
                     if not line.lstrip().startswith("#")) + "\n"
    event = block(text, "on:", r"^\S")
    if "  workflow_dispatch: {}" not in event.splitlines():
        raise AssertionError("doctor regressions must stay available by dispatch")
    job = block(text, f"  {JOB}:", r"^  \S")
    if re.search(r"^    (if|needs|continue-on-error):", job, re.M):
        raise AssertionError("doctor job must run unconditionally and fail honestly")
    for setting in ("    runs-on: ubuntu-24.04", "    timeout-minutes: 10"):
        if setting not in job.splitlines():
            raise AssertionError(f"missing bounded hosted setting: {setting.strip()}")
    for expected in (INSTALL, RUN):
        header = expected.splitlines()[0]
        if block(job, header, r"^      - ") != expected:
            raise AssertionError(f"changed doctor step: {header.strip()}")
    if not job.index("uses: actions/checkout@") < job.index(INSTALL) < job.index(RUN):
        raise AssertionError("doctor requires checkout then just installation before tests")
    return block(job, RUN.splitlines()[0], r"^      - ").split("        run: |\n", 1)[1]


class JustDoctorWorkflowTests(unittest.TestCase):
    def test_hosted_route(self):
        check_route(WORKFLOW.read_text())

    def test_queue_selects_the_regressions(self):
        # The selector resolves suite files relative to the checkout root.
        program = ("import json,sys;sys.path.insert(0,'scripts/ci');"
                   "from native_policy import changed_tests;"
                   "print(json.dumps(sorted(changed_tests([sys.argv[1]]))))")
        for path, suite in QUEUE_SUITES.items():
            with self.subTest(path=path):
                self.assertTrue((ROOT / path).is_file())
                selected = json.loads(subprocess.check_output(
                    [sys.executable, "-B", "-c", program, path], cwd=ROOT, text=True))
                self.assertIn(suite, selected)

    def test_skipped_or_masked_execution_is_rejected(self):
        text = WORKFLOW.read_text()
        for before, after in (
            ("  workflow_dispatch: {}\n", "  # workflow_dispatch: {}\n"),
            (f"  {JOB}:\n", f"  {JOB}:\n    if: false\n"),
            (f"  {JOB}:\n", f"  {JOB}:\n    continue-on-error: true\n"),
            (INSTALL.splitlines()[0], INSTALL.splitlines()[0] + "\n        if: false"),
            ("tool: just@1.46.0", "tool: unrelated-tool"),
            (RUN.splitlines()[0], RUN.splitlines()[0] + "\n        continue-on-error: true"),
            (COMMAND, "echo " + COMMAND),
            (COMMAND, "# " + COMMAND),
            (COMMAND, COMMAND + " || true"),
            (COMMAND, "python3 -m unittest discover -s scripts/tests -p absent.py"),
            (WRAPPER_COMMAND, "echo " + WRAPPER_COMMAND),
            (WRAPPER_COMMAND, "# " + WRAPPER_COMMAND),
            (WRAPPER_COMMAND, WRAPPER_COMMAND + " || true"),
        ):
            with self.subTest(after=after), self.assertRaises(AssertionError):
                check_route(text.replace(before, after, 1))

    def test_step_propagates_tool_and_test_failures(self):
        script = check_route(WORKFLOW.read_text())
        script = "\n".join(line[10:] for line in script.splitlines())
        bash = shutil.which("bash")
        self.assertIsNotNone(bash, "Bash is required to prove the hosted run body")
        with tempfile.TemporaryDirectory(prefix="doctor-ci-route-") as temp:
            root = Path(temp)
            log = root / "python.args"
            wrapper_log = root / "wrapper.args"
            for failing in (None, "just", "git", "bash", "hook-wrapper", "python3"):
                with self.subTest(failing=failing):
                    log.unlink(missing_ok=True)
                    wrapper_log.unlink(missing_ok=True)
                    for tool in ("just", "git", "bash", "python3"):
                        body = '#!/bin/sh\n'
                        if tool == "python3":
                            body += 'printf "%s\\n" "$@" > "$DOCTOR_ROUTE_LOG"\n'
                        if tool == "bash":
                            body += (
                                'if [ "${1:-}" = "scripts/tests/test-install-githooks-wrapper.sh" ]; then\n'
                                '  printf "%s\\n" "$@" > "$DOCTOR_WRAPPER_ROUTE_LOG"\n'
                                f'  exit {23 if failing == "hook-wrapper" else 0}\n'
                                'fi\n'
                            )
                        body += f'exit {23 if tool == failing else 0}\n'
                        executable = root / tool
                        executable.write_text(body)
                        executable.chmod(0o755)
                    result = subprocess.run(
                        [bash, "-c", script], cwd=ROOT,
                        env={**os.environ, "PATH": temp, "DOCTOR_ROUTE_LOG": str(log),
                             "DOCTOR_WRAPPER_ROUTE_LOG": str(wrapper_log)},
                        capture_output=True, text=True, timeout=10,
                    )
                    self.assertEqual(result.returncode, 23 if failing else 0, result.stderr)
                    if failing in (None, "python3"):
                        self.assertEqual(log.read_text().splitlines(), COMMAND.split()[1:])
                    else:
                        self.assertFalse(log.exists(), "broken instruments must stop before tests")
                    if failing in (None, "hook-wrapper", "python3"):
                        self.assertEqual(wrapper_log.read_text().splitlines(), WRAPPER_COMMAND.split()[1:])
                    else:
                        self.assertFalse(wrapper_log.exists(), "broken instruments must stop before shell tests")


if __name__ == "__main__":
    unittest.main()
