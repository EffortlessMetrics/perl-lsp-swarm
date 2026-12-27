"""Tests for the isolated source-execution adapter (#8576).

The container tests need Docker and a digest-pinned image with python3, git
and cargo, named by PERL_LSP_SOURCE_SANDBOX_IMAGE. Without them those tests
skip and the isolation stays unproven on that host.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
import time
import unittest

import release_source_sandbox as sandbox

IMAGE = os.environ.get("PERL_LSP_SOURCE_SANDBOX_IMAGE", "")
CANARY = "perl-lsp-canary-7f3a9c"


def docker_ready():
    if not IMAGE or shutil.which("docker") is None:
        return False
    return subprocess.run(["docker", "image", "inspect", IMAGE], capture_output=True).returncode == 0


def git_repo(path, text):
    path.mkdir(parents=True)
    (path / "README").write_text(text, encoding="utf-8")
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t",
               GIT_COMMITTER_EMAIL="t@t", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
    for argv in (["init", "-q"], ["add", "README"], ["commit", "-q", "-m", "fixture"]):
        subprocess.run(["git", "-C", str(path), *argv], check=True, env=env)
    return subprocess.run(["git", "-C", str(path), "rev-parse", "HEAD"], check=True,
                          capture_output=True, text=True, env=env).stdout.strip()


PROBE = r'''
import json, os, socket, subprocess, sys
report = {}
seen = [os.environ.get(k, "") for k in os.environ]
for pid in os.listdir("/proc"):
    if pid.isdigit():
        try:
            seen.append(open(f"/proc/{pid}/environ", "rb").read().decode(errors="replace"))
        except OSError:
            pass
report["canary_visible"] = any(sys.argv[1] in text for text in seen)
try:
    socket.create_connection(("1.1.1.1", 443), timeout=3).close()
    report["egress"] = True
except OSError:
    report["egress"] = False
try:
    socket.getaddrinfo("github.com", 443)
    report["dns"] = True
except OSError:
    report["dns"] = False
writable = []
for target in ("/src/prepared/x", "/validator/x", "/in/data/x", "/etc/x", "/x", "/usr/local/cargo/x"):
    try:
        open(target, "w").write("x")
        writable.append(target)
    except OSError:
        pass
report["writable_outside_scratch"] = writable
open("/scratch/ok", "w").write("x")
report["scratch_writable"] = True
report["cargo_home"] = os.environ.get("CARGO_HOME")
report["cargo_home_entries"] = os.listdir(os.environ["CARGO_HOME"]) if os.path.isdir(os.environ.get("CARGO_HOME", "")) else []
meta = subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
                      cwd="/src/prepared/crate", capture_output=True, text=True)
report["cargo_metadata_ok"] = meta.returncode == 0 and json.loads(meta.stdout)["packages"][0]["name"] == "fixture"
report["uid"] = os.getuid()
spawned = 0
children = []
for _ in range(400):
    try:
        children.append(subprocess.Popen(["sleep", "30"]))
        spawned += 1
    except OSError:
        break
report["children_spawned"] = spawned
for child in children:
    child.kill()
    child.wait()
subprocess.Popen(["sh", "-c", "exec sleep 9" + "1" + "7"], start_new_session=True)
print(json.dumps(report))
'''


class OptionTests(unittest.TestCase):
    def test_options_are_closed_and_pinned(self):
        with TemporaryDirectory() as directory:
            options = sandbox.docker_options("rust@sha256:" + "a" * 64, [(Path(directory), "/src/prepared")])
        joined = " ".join(options)
        for required in ("--network none", "--read-only", "--cap-drop ALL", "--security-opt no-new-privileges",
                         "--user 65534:65534", "--env-file " + os.devnull, "--pids-limit"):
            self.assertIn(required, joined)
        self.assertIn("readonly", joined)
        self.assertNotIn("GITHUB_TOKEN", joined)
        self.assertNotIn("--env=", joined)
        self.assertNotIn("--privileged", joined)

    def test_unpinned_image_and_bad_mounts_are_refused(self):
        for image in ("rust:1.100.0-bookworm", "rust@sha256:abc", ""):
            with self.assertRaises(sandbox.SandboxError):
                sandbox.docker_options(image, [])
        with self.assertRaises(sandbox.SandboxError):
            sandbox.docker_options("rust@sha256:" + "a" * 64, [(Path("relative"), "/src/prepared")])
        with self.assertRaises(sandbox.SandboxError):
            sandbox.docker_options("rust@sha256:" + "a" * 64, [(Path("/definitely/missing"), "/src/prepared")])

    def test_missing_docker_refuses_instead_of_running_on_the_host(self):
        executor = sandbox.source_executor("rust@sha256:" + "a" * 64, docker="/definitely/missing/docker")
        with TemporaryDirectory() as directory:
            root = Path(directory)
            with self.assertRaises(sandbox.SandboxError):
                executor(root, {}, {}, b"{}", root, root)


@unittest.skipUnless(docker_ready(), "Docker and PERL_LSP_SOURCE_SANDBOX_IMAGE are required")
class ContainerTests(unittest.TestCase):
    def test_hostile_source_has_no_credentials_network_or_outside_writes(self):
        os.environ["PERL_LSP_CANARY_TOKEN"] = CANARY
        self.addCleanup(os.environ.pop, "PERL_LSP_CANARY_TOKEN", None)
        with TemporaryDirectory() as directory:
            prepared = Path(directory) / "prepared"
            crate = prepared / "crate"
            (crate / "src").mkdir(parents=True)
            (crate / "Cargo.toml").write_text('[package]\nname = "fixture"\nversion = "0.1.0"\nedition = "2021"\n')
            (crate / "src/lib.rs").write_text("")
            (crate / "Cargo.lock").write_text('version = 4\n\n[[package]]\nname = "fixture"\nversion = "0.1.0"\n')
            (prepared / "probe.py").write_text(PROBE)
            data = Path(directory) / "data"
            data.mkdir()
            mounts = [(prepared, sandbox.PREPARED), (data, sandbox.DATA), (sandbox.VALIDATOR, sandbox.CODE)]
            started = time.monotonic()
            result = sandbox.run(IMAGE, mounts, ["python3", "-I", sandbox.PREPARED + "/probe.py", CANARY], timeout=180)
            elapsed = time.monotonic() - started
        self.assertEqual(result.returncode, 0, result.stderr)
        report = json.loads(result.stdout.strip().splitlines()[-1])
        self.assertFalse(report["canary_visible"], "host credential reached the source code")
        self.assertFalse(report["egress"], "network egress was possible")
        self.assertFalse(report["dns"], "name resolution was possible")
        self.assertEqual(report["writable_outside_scratch"], [])
        self.assertTrue(report["scratch_writable"])
        self.assertEqual(report["cargo_home"], sandbox.SCRATCH + "/cargo")
        self.assertEqual(report["cargo_home_entries"], [], "Cargo home was not fresh")
        self.assertTrue(report["cargo_metadata_ok"], "cargo metadata did not run confined")
        self.assertNotEqual(report["uid"], 0)
        self.assertLess(report["children_spawned"], 400, "process limit did not apply")
        # The detached child must not outlive the container.
        self.assertLess(elapsed, 120)
        leftover = subprocess.run(["pgrep", "-f", "sleep 917"], capture_output=True)
        self.assertNotEqual(leftover.returncode, 0, "a detached child survived the sandbox")

    def test_real_closure_runs_inside_and_refuses_wrong_source(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            frozen_sha = git_repo(root / "frozen", "frozen")
            prepared_sha = git_repo(root / "prepared", "prepared")
            captured = root / "captured"
            captured.mkdir()
            context = {"frozen_sha": frozen_sha, "prepared_sha": "c" * 40}
            executor = sandbox.source_executor(IMAGE)
            with self.assertRaisesRegex(sandbox.SandboxError, "declared source checkout mismatch"):
                executor(captured, {}, context, b"{}", root / "frozen", root / "prepared")
            # With the right commits the closure gets past the git checks
            # inside the container and stops at the missing candidate topology.
            receipts = []
            context["prepared_sha"] = prepared_sha
            executor = sandbox.source_executor(IMAGE, receipts=receipts)
            with self.assertRaisesRegex(sandbox.SandboxError, "candidate topology missing"):
                executor(captured, {}, context, b"{}", root / "frozen", root / "prepared")
            self.assertEqual(receipts[0]["network"], "none")
            self.assertEqual(receipts[0]["qualification"], "not_proven")


if __name__ == "__main__":
    unittest.main()
