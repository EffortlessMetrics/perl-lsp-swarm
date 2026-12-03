"""Keep the seven real-entrypoint doctor regressions reachable in hosted CI.

This is a bounded contract for the existing self-test job, not a general YAML
validator or proof of all doctor checks. No third-party Python packages needed.
"""

import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/ci-gate-self-tests.yml"
GROUP = ROOT / ".github/workflows/ci-group.yml"
SCOPES = ROOT / ".ci/ci-gate-self-tests/group.paths"
JOB = "agent-preflight-self-test"
PATHS = (
    "justfile",
    "scripts/tests/test_just_doctor.py",
    "scripts/ci/test_just_doctor_workflow.py",
    ".github/workflows/ci-gate-self-tests.yml",
)
COMMAND = (
    "python3 -B -m unittest scripts.tests.test_just_doctor "
    "scripts.ci.test_just_doctor_workflow -v"
)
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
          {COMMAND}"""


def block(text, header, boundary):
    match = re.search(rf"^{re.escape(header)}\n(.*?)(?={boundary}|\Z)", text, re.M | re.S)
    if not match:
        raise AssertionError(f"missing workflow block: {header.strip()}")
    return match.group(0).rstrip()


def check_route(text, *, patterns=None, caller=None):
    # Deliberately validate this workflow's small, literal YAML shape. Comments
    # cannot satisfy a trigger, installation, or executable-command obligation.
    text = "\n".join(line.split(" #", 1)[0].rstrip() for line in text.splitlines()
                     if not line.lstrip().startswith("#")) + "\n"
    caller = GROUP.read_text() if caller is None else caller
    patterns = SCOPES.read_text() if patterns is None else patterns
    events = block(text, "on:", r"^[^ #]")
    if set(re.findall(r"^  ([\w-]+):", events, re.M)) != {"workflow_call", "workflow_dispatch"}:
        raise AssertionError("doctor job requires native group call or explicit manual execution")
    group_on = block(caller, "on:", r"^[^ #]")
    if [line.strip() for line in group_on.splitlines()
            if line.strip() and not line.lstrip().startswith("#")] != [
        "on:", "merge_group:", "types: [checks_requested]",
    ]:
        raise AssertionError("doctor group caller requires checks_requested")
    call = block(caller, "  ci-gate-self-tests:", r"^  \S")
    for line in ("    needs: public-api-pr", "    if: needs.public-api-pr.outputs.self_tests == 'true'",
                 "    uses: ./.github/workflows/ci-gate-self-tests.yml"):
        if line not in call.splitlines():
            raise AssertionError("missing selected native doctor caller")
    paths = {line.strip() for line in patterns.splitlines()
             if line.strip() and not line.lstrip().startswith("#")}
    if any(path.startswith("!") for path in paths):
        raise AssertionError("negative group paths can exclude doctor changes")
    for path in PATHS:
        if path not in paths:
            raise AssertionError(f"missing selected group path: {path}")
    # A false alias would disable every leaf while leaving the local job guard intact.
    expected_guard = (
        "(github.event_name == 'workflow_dispatch' && "
        "github.workflow_ref == format('{0}/.github/workflows/ci-gate-self-tests.yml@{1}', github.repository, github.ref)) || "
        "(github.event_name == 'merge_group' && "
        "github.workflow_ref == format('{0}/.github/workflows/ci-group.yml@{1}', github.repository, github.ref) && "
        "github.event.action == 'checks_requested' && "
        "github.event.merge_group.head_sha == github.sha && github.event.merge_group.head_ref == github.ref && "
        "inputs.group_subject == format('{0}:{1}:{2}:{3}', github.event.merge_group.base_sha, github.sha, github.run_id, github.run_attempt))"
    )
    guard = block(text, "    if: &self_test_event >-", r"^    \S")
    if " ".join(line.strip() for line in guard.splitlines()[1:]) != expected_guard:
        raise AssertionError("doctor native/manual event guard changed")
    job = block(text, f"  {JOB}:", r"^  \S")
    if re.findall(r"^    if:.*", job, re.M) != ["    if: *self_test_event"] or re.search(
        r"^    (needs|continue-on-error):", job, re.M
    ):
        raise AssertionError("doctor job must run on the selected group and fail honestly")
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

    def test_missing_triggers_are_rejected(self):
        text = WORKFLOW.read_text()
        patterns = SCOPES.read_text()
        for path in PATHS:
            with self.subTest(path=path), self.assertRaisesRegex(AssertionError, "path"):
                check_route(text, patterns="\n".join(line for line in patterns.splitlines() if line != path))
            with self.subTest(excluded=path), self.assertRaisesRegex(AssertionError, "negative"):
                check_route(text, patterns=patterns + f"\n!{path}\n")
        caller = GROUP.read_text()
        for before, after in (("types: [checks_requested]", "types: [destroyed]"),
                              ("if: needs.public-api-pr.outputs.self_tests == 'true'", "if: false"),
                              ("uses: ./.github/workflows/ci-gate-self-tests.yml", "uses: ./absent.yml")):
            with self.subTest(after=after), self.assertRaises(AssertionError):
                check_route(text, caller=caller.replace(before, after, 1))

    def test_skipped_or_masked_execution_is_rejected(self):
        text = WORKFLOW.read_text()
        for before, after in (
            ("  workflow_call:\n", "  pull_request:\n"),
            ("    if: &self_test_event >-", "    if: &self_test_event false"),
            (f"  {JOB}:\n", f"  {JOB}:\n    if: false\n"),
            (f"  {JOB}:\n", f"  {JOB}:\n    continue-on-error: true\n"),
            (INSTALL.splitlines()[0], INSTALL.splitlines()[0] + "\n        if: false"),
            ("tool: just@1.46.0", "tool: unrelated-tool"),
            (RUN.splitlines()[0], RUN.splitlines()[0] + "\n        continue-on-error: true"),
            (COMMAND, "echo " + COMMAND),
            (COMMAND, "# " + COMMAND),
            (COMMAND, COMMAND + " || true"),
            (COMMAND, "python3 -m unittest discover -s scripts/tests -p absent.py"),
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
            for failing in (None, "just", "git", "bash", "python3"):
                with self.subTest(failing=failing):
                    log.unlink(missing_ok=True)
                    for tool in ("just", "git", "bash", "python3"):
                        body = '#!/bin/sh\n'
                        if tool == "python3":
                            body += 'printf "%s\\n" "$@" > "$DOCTOR_ROUTE_LOG"\n'
                        body += f'exit {23 if tool == failing else 0}\n'
                        executable = root / tool
                        executable.write_text(body)
                        executable.chmod(0o755)
                    result = subprocess.run(
                        [bash, "-c", script], cwd=ROOT,
                        env={**os.environ, "PATH": temp, "DOCTOR_ROUTE_LOG": str(log)},
                        capture_output=True, text=True, timeout=10,
                    )
                    self.assertEqual(result.returncode, 23 if failing else 0, result.stderr)
                    if failing in (None, "python3"):
                        self.assertEqual(log.read_text().splitlines(), COMMAND.split()[1:])
                    else:
                        self.assertFalse(log.exists(), "broken instruments must stop before tests")


if __name__ == "__main__":
    unittest.main()
