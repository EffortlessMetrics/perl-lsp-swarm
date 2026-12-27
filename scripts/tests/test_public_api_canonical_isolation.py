#!/usr/bin/env python3
"""Two overlapping real just checks must not share another worktree's result."""

from __future__ import annotations

from contextlib import contextmanager, ExitStack, suppress
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch


ROOT = Path(__file__).resolve().parents[2]


def copy_recipe(worktree):
    # Confine the legacy negative control to fixture-owned scratch.
    source = (ROOT / "justfile").read_text()
    (worktree / "justfile").write_text(
        source.replace("/tmp/${crate}-canonical.txt", "${TMPDIR}/${crate}-canonical.txt")
    )


def stop_owned_group(process):
    if process.returncode is not None:
        return
    # This single-threaded checker is the sole waiter. WNOWAIT keeps an
    # exited leader waitable, pinning its PID through the group signal.
    try:
        os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
    except ChildProcessError:
        return
    with suppress(ProcessLookupError):
        os.killpg(process.pid, signal.SIGKILL)


@contextmanager
def checker(command, cwd, env):
    process = subprocess.Popen(
        command,
        cwd=cwd,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    try:
        yield process
    finally:
        stop_owned_group(process)
        process.stdout.close()
        process.wait(timeout=5)


@unittest.skipUnless(sys.platform.startswith("linux"), "requires Linux child ownership checks")
class CheckerOwnership(unittest.TestCase):
    def test_teardown_only_signals_a_waitable_child(self):
        for returncode, outcome, expected in (
            (0, None, []),
            (None, ChildProcessError(), ["waitid"]),
            (None, None, ["waitid", "killpg"]),
            (None, object(), ["waitid", "killpg"]),
        ):
            with self.subTest(returncode=returncode, outcome=outcome):
                calls = Mock()
                with patch.object(os, "waitid", calls.waitid), patch.object(os, "killpg", calls.killpg):
                    if isinstance(outcome, Exception):
                        calls.waitid.side_effect = outcome
                    else:
                        calls.waitid.return_value = outcome
                    stop_owned_group(Mock(pid=42, returncode=returncode))
                self.assertEqual([call[0] for call in calls.mock_calls], expected)
                if "waitid" in expected:
                    calls.waitid.assert_called_once_with(os.P_PID, 42, os.WEXITED | os.WNOHANG | os.WNOWAIT)
                if "killpg" in expected:
                    calls.killpg.assert_called_once_with(42, signal.SIGKILL)


@unittest.skipUnless(sys.platform.startswith("linux"), "requires Linux process groups")
class PublicApiCanonicalIsolation(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        for program in ("just", "cmp", "awk"):
            if not shutil.which(program):
                raise RuntimeError(f"missing required public API test program {program}")

    def test_overlapping_valid_worktrees_keep_separate_filtered_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            temp = Path(tmp)
            a, b = temp / "worktree-a", temp / "worktree-b"
            crate = "api-probe-" + temp.name
            for worktree, surface in ((a, "First"), (b, "Second")):
                api = worktree / ".ci/public-api-baselines"
                api.mkdir(parents=True)
                (api / "ratchet-crates.txt").write_text(crate + "\n")
                (api / f"{crate}.txt").write_text(f"pub struct example::{surface}\n")
                scripts = worktree / "scripts/ci"
                scripts.mkdir(parents=True)
                copy_recipe(worktree)
                shutil.copy2(ROOT / "scripts/ci/public_api_filter.awk", scripts)

            env = os.environ.copy()
            # Just recipe arguments are shell-quoted data, including for an
            # ordinary scratch directory with spaces, an apostrophe or '$'.
            scratch = temp / "scratch $archive's files"
            scratch.mkdir()
            env["TMPDIR"] = str(scratch)

            def check(worktree, environment):
                command = ["just", "public-api-baselines-canonical"]
                with checker(command, worktree, environment) as process:
                    output, _ = process.communicate(timeout=30)
                    return subprocess.CompletedProcess(command, process.returncode, output, "")

            for worktree in (a, b):
                one = check(worktree, env)
                self.assertEqual(one.returncode, 0, one.stdout + one.stderr)
                self.assertEqual(list(scratch.iterdir()), [])

            # The first checker pauses just before comparing the file it wrote.
            # Run the second complete, unmodified checker there, then execute
            # the first checker's real cmp. No timestamps, sleeps, or guessed
            # scheduling; neither output is edited by the test.
            hooks = temp / "bin"
            hooks.mkdir()
            cmp_hook = hooks / "cmp"
            cmp_hook.write_text(
                "#!/bin/sh\nset -eu\n"
                'export PATH="$PROBE_ORIGINAL_PATH"\n'
                '(cd "$PROBE_SECOND" && just public-api-baselines-canonical)\n'
                'printf complete > "$PROBE_RECEIPT"\nexec cmp "$@"\n'
            )
            cmp_hook.chmod(0o755)
            receipt = temp / "receipt"
            joined_env = {
                **env,
                "PATH": str(hooks) + os.pathsep + env["PATH"],
                "PROBE_ORIGINAL_PATH": env["PATH"],
                "PROBE_SECOND": str(b),
                "PROBE_RECEIPT": str(receipt),
            }
            joined = check(a, joined_env)
            self.assertEqual(receipt.read_text(), "complete")
            self.assertEqual(joined.returncode, 0, joined.stdout + joined.stderr)
            self.assertEqual(list(scratch.iterdir()), [])

            # B refuses its invalid input while A waits at its comparison.
            sibling = b / ".ci/public-api-baselines" / f"{crate}.txt"
            sibling.write_text("private line\n")
            receipt.unlink()
            cmp_hook.write_text(
                '#!/bin/sh\nset -eu\nexport PATH="$PROBE_ORIGINAL_PATH"\n'
                'if (cd "$PROBE_SECOND" && just public-api-baselines-canonical) '
                '> "$PROBE_RECEIPT" 2>&1; then exit 90; fi\nexec cmp "$@"\n'
            )
            joined = check(a, joined_env)
            self.assertIn("normalized to nothing", receipt.read_text())
            self.assertEqual(joined.returncode, 0, joined.stdout)
            self.assertEqual(sibling.read_text(), "private line\n")
            self.assertEqual(list(scratch.iterdir()), [])

            baseline = a / ".ci/public-api-baselines" / f"{crate}.txt"
            for bad, reason in (
                ("private line\npub struct example::First\n", "not in canonical filtered form"),
                ("private line\n", "normalized to nothing"),
            ):
                baseline.write_text(bad)
                refusal = check(a, env)
                self.assertNotEqual(refusal.returncode, 0)
                self.assertIn(reason, refusal.stdout)
                self.assertEqual(list(scratch.iterdir()), [])

    def test_identical_worktrees_survive_an_empty_inflight_output(self):
        # B's shell has opened the output when its awk starts. Hold it there
        # while A validates its already-filtered identical surface.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            crate = "identical-api-" + root.name
            real_just = shutil.which("just")
            scratch = root / "scratch"
            scratch.mkdir()
            env = {
                **os.environ,
                "ORIGINAL_PATH": os.environ["PATH"],
                "PROBE": tmp,
                "EXACT_JUST": real_just,
                "TMPDIR": str(scratch),
            }
            for name in ("a", "b"):
                wt = root / name
                api = wt / ".ci/public-api-baselines"
                api.mkdir(parents=True)
                (api / "ratchet-crates.txt").write_text(crate + "\n")
                (api / f"{crate}.txt").write_text("pub struct example::Identical\n")
                scripts = wt / "scripts/ci"
                scripts.mkdir(parents=True)
                copy_recipe(wt)
                shutil.copy2(ROOT / "scripts/ci/public_api_filter.awk", scripts)
                (wt / "bin").mkdir()

            def hook(name, program, body):
                path = root / name / "bin" / program
                path.write_text("#!/bin/sh\nset -eu\n" + body)
                path.chmod(0o755)

            hook(
                "a",
                "just",
                'PATH="$ORIGINAL_PATH" "$EXACT_JUST" "$@"\n'
                'if [ "$1" = "_public-api-filter" ]; then\n'
                '  touch "$PROBE/a-done"; while [ ! -f "$PROBE/b-open" ]; do sleep .05; done\nfi\n',
            )
            hook(
                "b",
                "awk",
                'touch "$PROBE/b-open"; while [ ! -f "$PROBE/resume" ]; do sleep .05; done\n'
                'export PATH="$ORIGINAL_PATH"; exec awk "$@"\n',
            )

            def launch(name):
                wt = root / name
                return checker(
                    [real_just, "public-api-baselines-canonical"],
                    wt,
                    {**env, "PATH": str(wt / "bin") + os.pathsep + env["PATH"]},
                )

            with ExitStack() as children:
                first = children.enter_context(launch("a"))
                try:
                    deadline = time.monotonic() + 15
                    while not (root / "a-done").exists():
                        if first.poll() is not None or time.monotonic() >= deadline:
                            self.fail("A did not finish filtering")
                        time.sleep(0.05)
                    second = children.enter_context(launch("b"))
                    first_out = first.communicate(timeout=15)[0]
                    (root / "resume").touch()
                    second_out = second.communicate(timeout=15)[0]
                    self.assertTrue((root / "b-open").exists())
                    self.assertEqual(second.returncode, 0, second_out)
                    self.assertEqual(first.returncode, 0, first_out)
                finally:
                    (root / "b-open").touch()
                    (root / "resume").touch()
            self.assertEqual(list(scratch.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
