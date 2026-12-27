"""Isolated source execution for the private producer (#8576).

The producer's canonical source closure (`validate_v4_sources`) checks the
declared frozen and prepared source trees. Two parts of it execute code that
those trees control:

- `cargo metadata`, which reads the trees' Cargo manifests and Cargo
  configuration;
- the prepared tree's `scripts/publish-topo.py`, which the topology module
  would otherwise `exec` in its own interpreter.

Matching digests prove identity, not isolation. This adapter keeps the whole
closure, and every comparison and verdict, in the host process. The host
process never executes candidate code:

- `cargo metadata` runs in a container. Its stdout is size-capped, parsed as
  untrusted JSON, and fed to the same host-side checks.
- The publish graph is computed with the trusted helper from this checkout
  (`scripts/publish-topo.py` beside this file), never the candidate's. The
  candidate's copy is still digest-checked as a topology source.

The container has no network, a read-only root, read-only mounts of the two
source roots at their host paths, one size-limited tmpfs scratch (which also
holds a fresh CARGO_HOME), an empty environment apart from the variables set
here, no capabilities, no privilege gain, an unprivileged user, process,
memory and time limits, no logging driver, and a unique name. It is removed on
every exit path, including a timeout.

The receipt is nonqualifying. It authenticates nothing: the image digest, the
runner and the workflow that called it still need their own provenance.
"""
from __future__ import annotations

from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_private_candidate as private  # noqa: E402

SCHEMA = "release_source_sandbox.v2"
# A registry path must start with a lowercase letter or digit, so an image
# string can never be read by docker as an option.
PINNED_IMAGE = re.compile(r"[a-z0-9][a-z0-9./_-]*(?::[A-Za-z0-9._-]+)?@sha256:[0-9a-f]{64}")
SCRATCH = "/scratch"
ENVIRONMENT = {
    "HOME": SCRATCH,
    "CARGO_HOME": SCRATCH + "/cargo",
    "CARGO_NET_OFFLINE": "true",
    "CARGO_TARGET_DIR": SCRATCH + "/target",
    "TMPDIR": SCRATCH,
    # Docker's CLI can inject proxy settings from its config; blank them.
    "HTTP_PROXY": "", "HTTPS_PROXY": "", "NO_PROXY": "", "FTP_PROXY": "", "ALL_PROXY": "",
    "http_proxy": "", "https_proxy": "", "no_proxy": "", "ftp_proxy": "", "all_proxy": "",
}
LIMITS = ("--pids-limit", "128", "--memory", "2g", "--memory-swap", "2g", "--cpus", "2")
TIMEOUT_SECONDS = 300
MAX_OUTPUT_BYTES = 32 * 1024 * 1024
TRUSTED_ROOT = Path(__file__).resolve().parents[2]


class SandboxError(private.admission.AdmissionError):
    """The isolated source execution refused or could not run."""


def docker_options(image, mounts, *, name, scratch_mb=256):
    if not isinstance(image, str) or not PINNED_IMAGE.fullmatch(image):
        raise SandboxError("sandbox image must be pinned by sha256 digest")
    options = ["run", "--rm", "--name", name, "--log-driver", "none", "--network", "none", "--read-only",
               "--tmpfs", f"{SCRATCH}:rw,exec,size={scratch_mb}m,mode=1777",
               "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
               "--user", "65534:65534", "--workdir", SCRATCH, "--env-file", os.devnull, *LIMITS]
    for source, target in mounts:
        source = Path(source)
        if not source.is_absolute() or not source.is_dir():
            raise SandboxError(f"sandbox mount source must be an existing absolute directory: {source}")
        for value in (str(source), str(target)):
            if "," in value or "=" in value or "\n" in value:
                raise SandboxError("sandbox mount paths may not contain ',', '=' or newlines")
        options += ["--mount", f"type=bind,source={source},target={target},readonly"]
    for key, value in sorted(ENVIRONMENT.items()):
        options += ["--env", f"{key}={value}"]
    return options + [image]


def _docker_environment(config):
    # Only what the CLI needs to find the daemon; an empty config directory
    # keeps the user's docker config (proxies, credentials) out of the run.
    environment = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DOCKER_CONFIG": config}
    if "DOCKER_HOST" in os.environ:
        environment["DOCKER_HOST"] = os.environ["DOCKER_HOST"]
    return environment


def run(image, mounts, argv, *, docker="docker", timeout=TIMEOUT_SECONDS, max_output=MAX_OUTPUT_BYTES):
    """Run argv confined. Returns (exit_code, stdout bytes); stderr is discarded."""
    name = "perl-lsp-sandbox-" + uuid.uuid4().hex
    command = [docker, *docker_options(image, mounts, name=name),
               "timeout", "-s", "KILL", str(int(timeout)), *argv]
    with tempfile.TemporaryDirectory(prefix="perl-8576-docker-") as config, \
            tempfile.TemporaryFile() as stdout:
        environment = _docker_environment(config)
        try:
            process = subprocess.Popen(command, stdout=stdout, stderr=subprocess.DEVNULL,
                                       stdin=subprocess.DEVNULL, env=environment)
        except OSError as error:
            raise SandboxError(f"sandbox did not start: {error}") from error
        deadline = time.monotonic() + timeout + 30
        reason = None
        try:
            while process.poll() is None:
                if time.monotonic() > deadline:
                    reason = "timed out"
                    break
                if os.fstat(stdout.fileno()).st_size > max_output:
                    reason = "exceeded its output limit"
                    break
                time.sleep(0.05)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            subprocess.run([docker, "rm", "-f", name], stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, env=environment, check=False)
        if reason is not None:
            raise SandboxError(f"sandbox {reason}")
        if os.fstat(stdout.fileno()).st_size > max_output:
            raise SandboxError("sandbox exceeded its output limit")
        stdout.seek(0)
        return process.returncode, stdout.read()


def confined_cargo_metadata(image, root, *, docker="docker"):
    """`cargo metadata` for one source root, run confined; output is untrusted data."""
    root = Path(root).resolve()
    code, output = run(image, [(root, str(root))],
                       ["sh", "-c", 'cd "$1" && exec cargo metadata --no-deps --format-version 1 --locked --offline',
                        "sh", str(root)], docker=docker)
    if code != 0:
        raise SandboxError(f"confined cargo metadata refused (exit {code})")
    try:
        value = json.loads(output.decode("utf-8"))
    except (UnicodeError, json.JSONDecodeError) as error:
        raise SandboxError("confined cargo metadata returned invalid JSON") from error
    if not isinstance(value, dict):
        raise SandboxError("confined cargo metadata did not return an object")
    return value


@contextmanager
def confined_topology(image, *, docker="docker"):
    """Route the topology module's source execution through the sandbox."""
    topology = private.topology
    original_metadata = topology.cargo_metadata
    original_graph = topology.publish_dependency_graph
    topology.cargo_metadata = lambda root: confined_cargo_metadata(image, root, docker=docker)
    # Always the trusted helper; the candidate's copy is never executed.
    topology.publish_dependency_graph = lambda packages, root=None: original_graph(packages, TRUSTED_ROOT)
    try:
        yield
    finally:
        topology.cargo_metadata = original_metadata
        topology.publish_dependency_graph = original_graph


def source_executor(image, *, docker="docker", receipts=None):
    """Return a callable for `observe(..., admitted_source_executor=...)`."""
    if not isinstance(image, str) or not PINNED_IMAGE.fullmatch(image):
        raise SandboxError("sandbox image must be pinned by sha256 digest")

    def execute(captured, manifest, context, frozen_bytes, frozen_root, prepared_root):
        import release_private_producer as producer
        receipt = {"schema_version": SCHEMA, "image": image, "network": "none",
                   "filesystem": "read_only_except_scratch", "environment": sorted(ENVIRONMENT),
                   "verdict_process": "host_without_candidate_code", "qualification": "not_proven"}
        with confined_topology(image, docker=docker):
            producer.validate_v4_sources(Path(captured), manifest, context, frozen_bytes,
                                         Path(frozen_root), Path(prepared_root))
        receipt["source_validation"] = "passed_unqualified"
        if receipts is not None:
            receipts.append(receipt)
        return receipt
    return execute
