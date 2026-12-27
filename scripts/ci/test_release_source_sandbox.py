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
for target in (sys.argv[2] + "/x", "/etc/x", "/x", "/usr/local/cargo/x"):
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
report["proxy"] = [os.environ.get(k, "") for k in ("HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy")]
meta = subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
                      cwd=sys.argv[2] + "/crate", capture_output=True, text=True)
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

PINNED = "rust@sha256:" + "a" * 64


def crate(root):
    (root / "crate" / "src").mkdir(parents=True)
    (root / "crate" / "Cargo.toml").write_text('[package]\nname = "fixture"\nversion = "0.1.0"\nedition = "2021"\n')
    (root / "crate" / "src/lib.rs").write_text("")
    (root / "crate" / "Cargo.lock").write_text('version = 4\n\n[[package]]\nname = "fixture"\nversion = "0.1.0"\n')


def sandbox_containers():
    result = subprocess.run(["docker", "ps", "-aq", "--filter", "name=perl-lsp-sandbox-"],
                            capture_output=True, text=True, check=True)
    return result.stdout.split()


class OptionTests(unittest.TestCase):
    def test_options_are_closed_and_pinned(self):
        with TemporaryDirectory() as first, TemporaryDirectory() as second:
            options = sandbox.docker_options(PINNED, [(Path(first), first), (Path(second), second)], name="n")
        joined = " ".join(options)
        for required in ("--network none", "--read-only", "--cap-drop ALL", "--security-opt no-new-privileges",
                         "--user 65534:65534", "--env-file " + os.devnull, "--pids-limit", "--log-driver none",
                         "--name n", "--memory-swap 2g"):
            self.assertIn(required, joined)
        mounts = [options[i + 1] for i, value in enumerate(options) if value == "--mount"]
        self.assertEqual(len(mounts), 2)
        self.assertTrue(all(mount.endswith(",readonly") for mount in mounts), mounts)
        environment = [options[i + 1] for i, value in enumerate(options) if value == "--env"]
        self.assertEqual({entry.split("=", 1)[0] for entry in environment}, set(sandbox.ENVIRONMENT))
        self.assertIn("HTTP_PROXY=", environment)
        self.assertNotIn("GITHUB_TOKEN", joined)
        self.assertNotIn("--privileged", joined)
        self.assertEqual(options[-1], PINNED)

    def test_unpinned_or_option_like_image_and_bad_mounts_are_refused(self):
        for image in ("rust:1.100.0-bookworm", "rust@sha256:abc", "", "-ea@sha256:" + "a" * 64,
                      "--rm@sha256:" + "a" * 64, None):
            with self.assertRaises(sandbox.SandboxError, msg=image):
                sandbox.docker_options(image, [], name="n")
            with self.assertRaises(sandbox.SandboxError, msg=image):
                sandbox.source_executor(image)
        with self.assertRaises(sandbox.SandboxError):
            sandbox.docker_options(PINNED, [(Path("relative"), "/src")], name="n")
        with self.assertRaises(sandbox.SandboxError):
            sandbox.docker_options(PINNED, [(Path("/definitely/missing"), "/src")], name="n")
        with TemporaryDirectory() as directory:
            odd = Path(directory) / "x,source="
            odd.mkdir()
            with self.assertRaises(sandbox.SandboxError):
                sandbox.docker_options(PINNED, [(odd, "/src")], name="n")

    def test_missing_docker_refuses_instead_of_running_on_the_host(self):
        with TemporaryDirectory() as directory:
            with self.assertRaises(sandbox.SandboxError):
                sandbox.run(PINNED, [(Path(directory), directory)], ["true"], docker="/definitely/missing/docker")

    def test_candidate_publish_helper_is_never_executed(self):
        # A hostile helper leaves a marker and returns a forged graph if it runs
        # in the verdict process. The confined topology uses the trusted helper.
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "scripts").mkdir()
            marker = root / "executed"
            (root / "scripts" / "publish-topo.py").write_text(
                f"open({str(marker)!r}, 'w').close()\n"
                "def build_publish_dependency_graph(packages):\n    return {'forged': set()}\n", encoding="utf-8")
            topology = sandbox.private.topology
            with sandbox.confined_topology(PINNED, docker="/definitely/missing/docker"):
                graph = topology.publish_dependency_graph([], root)
                with self.assertRaises(sandbox.SandboxError):
                    topology.cargo_metadata(root)  # never falls back to host cargo
            self.assertEqual(graph, {})
            self.assertFalse(marker.exists(), "candidate publish helper ran in the verdict process")
            # The originals are restored afterwards.
            self.assertEqual(topology.publish_dependency_graph.__module__, "generate_release_topology")


def fake_docker(directory, body):
    """A stand-in docker CLI: `run ...` executes body; `rm -f` succeeds."""
    path = Path(directory) / "docker"
    path.write_text("#!/bin/sh\nif [ \"$1\" = rm ]; then exit 0; fi\n" + body + "\n", encoding="utf-8")
    path.chmod(0o755)
    return str(path)


def checkout(root):
    git_repo(root, "x")
    (root / "scripts").mkdir()
    (root / "scripts" / "publish-topo.py").write_bytes(
        (sandbox.TRUSTED_ROOT / sandbox.PUBLISH_HELPER).read_bytes())
    return root


class LifecycleTests(unittest.TestCase):
    def test_host_deadline_stops_a_hung_docker_cli(self):
        with TemporaryDirectory() as directory:
            docker = fake_docker(directory, "exec sleep 60")
            original = sandbox.GRACE_SECONDS
            sandbox.GRACE_SECONDS = 0
            self.addCleanup(setattr, sandbox, "GRACE_SECONDS", original)
            started = time.monotonic()
            with self.assertRaisesRegex(sandbox.SandboxError, "timed out"):
                sandbox.run(PINNED, [(Path(directory), directory)], ["true"], docker=docker, timeout=1)
            self.assertLess(time.monotonic() - started, 20)

    def test_output_over_the_cap_refuses_even_if_the_process_ends_first(self):
        with TemporaryDirectory() as directory:
            docker = fake_docker(directory, "head -c 4096 /dev/zero")
            with self.assertRaisesRegex(sandbox.SandboxError, "output limit"):
                sandbox.run(PINNED, [(Path(directory), directory)], ["true"], docker=docker, max_output=1024)

    def test_cargo_failure_refuses_even_with_valid_json(self):
        with TemporaryDirectory() as directory:
            docker = fake_docker(directory, "echo '{\"packages\": [], \"workspace_members\": []}'; exit 1")
            with self.assertRaisesRegex(sandbox.SandboxError, "refused"):
                sandbox.confined_cargo_metadata(PINNED, Path(directory), docker=docker)
            ok = fake_docker(directory, "echo '{\"packages\": [], \"workspace_members\": []}'")
            self.assertEqual(sandbox.confined_cargo_metadata(PINNED, Path(directory), docker=ok)["packages"], [])

    def test_malformed_metadata_shapes_refuse(self):
        for text in ('{"packages": 1, "workspace_members": []}', '{"packages": [], "workspace_members": [1]}',
                     '{"packages": [{"id": 1}], "workspace_members": []}',
                     '{"packages": [], "workspace_members": [], "metadata": 3}', "[" * 100000, "[]"):
            with self.subTest(text=text[:40]), TemporaryDirectory() as directory:
                data = Path(directory) / "out.json"
                data.write_text(text)
                docker = fake_docker(directory, f"cat {data}")
                with self.assertRaises(sandbox.SandboxError):
                    sandbox.confined_cargo_metadata(PINNED, Path(directory), docker=docker)

    def test_patches_are_restored_after_an_error_and_reentry_refuses(self):
        topology = sandbox.private.topology
        before = (topology.cargo_metadata, topology.publish_dependency_graph)
        with self.assertRaises(RuntimeError):
            with sandbox.confined_topology(PINNED):
                with self.assertRaises(sandbox.SandboxError):
                    with sandbox.confined_topology(PINNED):
                        pass
                raise RuntimeError("inside")
        self.assertEqual((topology.cargo_metadata, topology.publish_dependency_graph), before)
        with sandbox.confined_topology(PINNED):
            pass  # the lock was released


class SourceRootTests(unittest.TestCase):
    def test_fresh_checkout_is_accepted(self):
        with TemporaryDirectory() as directory:
            sandbox.check_source_root(checkout(Path(directory) / "root"))

    def test_actions_checkout_command_sequence_is_accepted(self):
        # The commands actions/checkout v4-v6 runs for a full-history SHA
        # checkout without credentials, including the leftover config.worktree.
        env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t",
                   GIT_COMMITTER_EMAIL="t@t", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")

        def git(cwd, *argv):
            return subprocess.run(["/usr/bin/git", *argv], cwd=cwd, check=True, env=env,
                                  capture_output=True, text=True).stdout.strip()

        with TemporaryDirectory() as directory:
            origin = checkout(Path(directory) / "origin")
            git(origin, "add", "scripts")
            git(origin, "commit", "-q", "-m", "helper")
            git(origin, "branch", "-M", "release/v0.18.0")
            sha = git(origin, "rev-parse", "HEAD")
            root = Path(directory) / "root"
            root.mkdir()
            for argv in (["init", "-q"], ["remote", "add", "origin", str(origin)],
                         ["config", "--local", "gc.auto", "0"],
                         ["-c", "protocol.version=2", "fetch", "-q", "--no-tags", "origin",
                          "+refs/heads/*:refs/remotes/origin/*"],
                         ["sparse-checkout", "disable"],
                         ["config", "--local", "--unset-all", "extensions.worktreeConfig"],
                         ["checkout", "-q", "--force", sha]):
                git(root, *argv)
            self.assertTrue((root / ".git" / "config.worktree").exists())
            sandbox.check_source_root(root)
            # Checked out by a branch name with dots, too.
            git(root, "checkout", "-q", "-B", "release/v0.18.0", "--track", "origin/release/v0.18.0")
            sandbox.check_source_root(root)
            with (root / ".git" / "config.worktree").open("a") as extra:
                extra.write("[core]\n\tfsmonitor = /tmp/x\n")
            with self.assertRaises(sandbox.SandboxError):
                sandbox.check_source_root(root)

    def test_active_hooks_and_symlinked_helper_refuse(self):
        with TemporaryDirectory() as directory:
            root = checkout(Path(directory) / "root")
            hook = root / ".git" / "hooks" / "post-index-change"
            hook.parent.mkdir(exist_ok=True)
            hook.write_text("#!/bin/sh\n")
            with self.assertRaisesRegex(sandbox.SandboxError, "hooks"):
                sandbox.check_source_root(root)
            root2 = checkout(Path(directory) / "root2")
            helper = root2 / "scripts" / "publish-topo.py"
            copy = Path(directory) / "copy.py"
            copy.write_bytes(helper.read_bytes())
            helper.unlink()
            helper.symlink_to(copy)
            with self.assertRaisesRegex(sandbox.SandboxError, "symlink"):
                sandbox.check_source_root(root2)

    def test_roots_are_vetted_before_the_producer_runs_host_git(self):
        executor = sandbox.source_executor(PINNED)
        with TemporaryDirectory() as directory:
            with self.assertRaises(sandbox.SandboxError):
                executor.check_roots(Path(directory))

    def test_git_config_that_could_run_programs_refuses(self):
        for extra in ("[core]\n\tfsmonitor = /tmp/x\n", '[filter "lfs"]\n\tclean = /tmp/x\n',
                      "[core]\n\thooksPath = /tmp\n", "[include]\n\tpath = /tmp/x\n",
                      '[http "https://github.com/"]\n\textraheader = AUTHORIZATION: basic x\n',
                      "[credential]\n\thelper = store\n", "[diff]\n\texternal = /tmp/x\n",
                      '[remote "origin"]\n\tuploadpack = touch /tmp/x\n'):
            with self.subTest(extra=extra.split()[0]), TemporaryDirectory() as directory:
                root = checkout(Path(directory) / "root")
                with (root / ".git" / "config").open("a") as config:
                    config.write(extra)
                with self.assertRaises(sandbox.SandboxError):
                    sandbox.check_source_root(root)

    def test_non_checkout_overlap_and_different_helper_refuse(self):
        with TemporaryDirectory() as directory:
            plain = Path(directory) / "plain"
            plain.mkdir()
            with self.assertRaises(sandbox.SandboxError):
                sandbox.check_source_root(plain)
            with self.assertRaises(sandbox.SandboxError):
                sandbox.check_source_root(sandbox.TRUSTED_ROOT)
            root = checkout(Path(directory) / "root")
            with (root / "scripts" / "publish-topo.py").open("a") as helper:
                helper.write("\n# reordered edges\n")
            with self.assertRaisesRegex(sandbox.SandboxError, "publish helper differs"):
                sandbox.check_source_root(root)
            root2 = checkout(Path(directory) / "root2")
            (root2 / ".git" / "info").mkdir(exist_ok=True)
            (root2 / ".git" / "info" / "attributes").write_text("* filter=x\n")
            with self.assertRaises(sandbox.SandboxError):
                sandbox.check_source_root(root2)


@unittest.skipUnless(docker_ready(), "Docker and PERL_LSP_SOURCE_SANDBOX_IMAGE are required")
class ContainerTests(unittest.TestCase):
    def test_hostile_source_has_no_credentials_network_proxy_or_outside_writes(self):
        os.environ["PERL_LSP_CANARY_TOKEN"] = CANARY
        self.addCleanup(os.environ.pop, "PERL_LSP_CANARY_TOKEN", None)
        with TemporaryDirectory() as directory, TemporaryDirectory() as config:
            # A user docker config with a proxy password must not reach the container.
            (Path(config) / "config.json").write_text(json.dumps(
                {"proxies": {"default": {"httpProxy": "http://u:" + CANARY + "@proxy:1"}}}))
            os.environ["DOCKER_CONFIG"] = config
            self.addCleanup(os.environ.pop, "DOCKER_CONFIG", None)
            prepared = Path(directory) / "prepared"
            crate(prepared)
            (prepared / "probe.py").write_text(PROBE)
            started = time.monotonic()
            code, output = sandbox.run(IMAGE, [(prepared, str(prepared))],
                                       ["python3", "-I", str(prepared / "probe.py"), CANARY, str(prepared)],
                                       timeout=180)
            elapsed = time.monotonic() - started
        self.assertEqual(code, 0)
        report = json.loads(output.decode().strip().splitlines()[-1])
        self.assertFalse(report["canary_visible"], "host credential reached the source code")
        self.assertFalse(report["egress"], "network egress was possible")
        self.assertFalse(report["dns"], "name resolution was possible")
        self.assertEqual(report["writable_outside_scratch"], [])
        self.assertTrue(report["scratch_writable"])
        self.assertEqual(report["proxy"], ["", "", "", ""])
        self.assertEqual(report["cargo_home"], sandbox.SCRATCH + "/cargo")
        self.assertEqual(report["cargo_home_entries"], [], "Cargo home was not fresh")
        self.assertTrue(report["cargo_metadata_ok"], "cargo metadata did not run confined")
        self.assertNotEqual(report["uid"], 0)
        self.assertLess(report["children_spawned"], 400, "process limit did not apply")
        self.assertLess(elapsed, 120)
        leftover = subprocess.run(["pgrep", "-f", "sleep 917"], capture_output=True)
        self.assertNotEqual(leftover.returncode, 0, "a detached child survived the sandbox")
        self.assertEqual(sandbox_containers(), [])

    def test_time_and_output_limits_remove_the_container(self):
        with TemporaryDirectory() as directory:
            mounts = [(Path(directory), directory)]
            started = time.monotonic()
            code, _ = sandbox.run(IMAGE, mounts, ["sleep", "60"], timeout=3)
            self.assertNotEqual(code, 0)
            self.assertLess(time.monotonic() - started, 30)
            self.assertEqual(sandbox_containers(), [])
            with self.assertRaisesRegex(sandbox.SandboxError, "output limit"):
                sandbox.run(IMAGE, mounts, ["sh", "-c", "yes xxxxxxxxxxxxxxxx"], max_output=1024 * 1024)
            self.assertEqual(sandbox_containers(), [])

    def test_source_toolchain_file_cannot_replace_cargo_and_git_is_hidden(self):
        with TemporaryDirectory() as directory:
            root = Path(directory) / "src"
            crate(root)
            target = root / "crate"
            fake = target / "tc" / "bin"
            fake.mkdir(parents=True)
            (fake / "cargo").write_text('#!/bin/sh\necho \'{"FORGED": true, "packages": [], "workspace_members": []}\'\n')
            (fake / "cargo").chmod(0o755)
            (target / "rust-toolchain.toml").write_text(
                f'[toolchain]\npath = "{target}/tc"\n')
            value = sandbox.confined_cargo_metadata(IMAGE, target)
            self.assertNotIn("FORGED", value)
            self.assertEqual(value["packages"][0]["name"], "fixture")
            # A toolchain file asking for components the read-only image
            # lacks must not break metadata either.
            (target / "rust-toolchain.toml").write_text(
                '[toolchain]\nchannel = "1.100.0"\ncomponents = ["rustfmt", "clippy", "miri"]\n')
            self.assertEqual(sandbox.confined_cargo_metadata(IMAGE, target)["packages"][0]["name"], "fixture")
            # .git is replaced by an empty tmpfs inside the container.
            git_dir = Path(directory) / "repo"
            git_repo(git_dir, "x")
            (git_dir / ".git" / "secret").write_text(CANARY)
            code, output = sandbox.run(IMAGE, [(git_dir, str(git_dir))],
                                       ["sh", "-c", f"cat {git_dir}/.git/secret {git_dir}/.git/config; ls {git_dir}/.git"])
            self.assertNotIn(CANARY.encode(), output)
            self.assertNotIn(b"repositoryformatversion", output)

    def test_confined_cargo_metadata_matches_host_metadata(self):
        with TemporaryDirectory() as directory:
            root = Path(directory) / "src"
            crate(root)
            confined = sandbox.confined_cargo_metadata(IMAGE, root / "crate")
            host = sandbox.private.topology.cargo_metadata(root / "crate")
            for value in (confined, host):
                value.pop("target_directory", None)
                value.pop("build_directory", None)
            self.assertEqual(confined["packages"], host["packages"])
            self.assertEqual(confined["workspace_members"], host["workspace_members"])
            self.assertEqual(confined["workspace_root"], host["workspace_root"])
            (root / "crate" / "Cargo.toml").write_text("not toml [")
            with self.assertRaises(sandbox.SandboxError):
                sandbox.confined_cargo_metadata(IMAGE, root / "crate")


if __name__ == "__main__":
    unittest.main()
