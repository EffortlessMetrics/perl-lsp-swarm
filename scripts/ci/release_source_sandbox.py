"""Isolated source-execution adapter for the private producer (#8576).

The private producer's canonical source closure (`validate_v4_sources`) runs
code from the declared source roots: `scripts/publish-topo.py` and
`cargo metadata`. Matching digests prove identity, not isolation. This adapter
runs that closure in a container with:

- no network (`--network none`);
- a read-only root filesystem and read-only mounts of both source roots, the
  captured candidate and the trusted validator copy;
- one private, size-limited scratch tmpfs, which also holds a fresh CARGO_HOME;
- an empty environment apart from the variables set here, so no workflow
  token, publisher secret or runner variable reaches the source code;
- all capabilities dropped, no privilege gain, an unprivileged user, and
  process, memory and time limits, so child processes end with the container.

It returns a nonqualifying receipt. It authenticates nothing: the image digest,
the runner and the workflow that called it still need their own provenance.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

# Run in the container with `python3 -I`, so add this directory explicitly.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_private_candidate as private  # noqa: E402

SCHEMA = "release_source_sandbox.v1"
PINNED_IMAGE = re.compile(r"[a-z0-9./_-]+(?::[A-Za-z0-9._-]+)?@sha256:[0-9a-f]{64}")
# The trusted scripts/ tree of the workflow checkout, not the candidate.
VALIDATOR = Path(__file__).resolve().parents[1]
# Mount points inside the container.
FROZEN, PREPARED, CANDIDATE, DATA, CODE, SCRATCH = (
    "/src/frozen", "/src/prepared", "/in/candidate", "/in/data", "/validator", "/scratch")
ENVIRONMENT = {
    "HOME": SCRATCH,
    "CARGO_HOME": SCRATCH + "/cargo",
    "CARGO_NET_OFFLINE": "true",
    "CARGO_TARGET_DIR": SCRATCH + "/target",
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_COUNT": "1",
    "GIT_CONFIG_KEY_0": "safe.directory",
    "GIT_CONFIG_VALUE_0": "*",
    "PYTHONDONTWRITEBYTECODE": "1",
    "TMPDIR": SCRATCH,
}
LIMITS = ("--pids-limit", "128", "--memory", "2g", "--cpus", "2")


class SandboxError(private.admission.AdmissionError):
    """The isolated source execution refused or could not run."""


def docker_options(image, mounts, *, scratch_mb=256):
    if not PINNED_IMAGE.fullmatch(image):
        raise SandboxError("sandbox image must be pinned by sha256 digest")
    options = ["run", "--rm", "--network", "none", "--read-only",
               "--tmpfs", f"{SCRATCH}:rw,exec,size={scratch_mb}m,mode=1777",
               "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
               "--user", "65534:65534", "--workdir", SCRATCH, "--env-file", os.devnull, *LIMITS]
    for source, target in mounts:
        source = Path(source)
        if not source.is_absolute() or not source.is_dir():
            raise SandboxError(f"sandbox mount source must be an existing absolute directory: {source}")
        options += ["--mount", f"type=bind,source={source},target={target},readonly"]
    for name, value in sorted(ENVIRONMENT.items()):
        options += ["--env", f"{name}={value}"]
    return options + [image]


def run(image, mounts, argv, *, docker="docker", timeout=600):
    """Run argv in the sandbox; returns the CompletedProcess."""
    command = [docker, *docker_options(image, mounts), *argv]
    try:
        # The host environment is not forwarded: --env-file is empty and only
        # the --env values above are set inside the container.
        return subprocess.run(command, capture_output=True, text=True, timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise SandboxError(f"sandbox did not complete: {error}") from error


def source_executor(image, *, docker="docker", receipts=None):
    """Return a callable for `observe(..., admitted_source_executor=...)`."""
    def execute(captured, manifest, context, frozen_bytes, frozen_root, prepared_root):
        with tempfile.TemporaryDirectory(prefix="perl-8576-sandbox-") as temporary:
            data = Path(temporary)
            data.chmod(0o755)  # the container user is not the host user
            (data / "manifest.json").write_bytes(private.terminal.canonical(manifest))
            (data / "context.json").write_bytes(private.terminal.canonical(context))
            (data / "frozen-topology.json").write_bytes(frozen_bytes)
            mounts = [(Path(frozen_root).resolve(), FROZEN), (Path(prepared_root).resolve(), PREPARED),
                      (Path(captured).resolve(), CANDIDATE), (data, DATA), (VALIDATOR, CODE)]
            result = run(image, mounts, ["python3", "-I", "-B", CODE + "/ci/release_source_sandbox.py"],
                         docker=docker)
        receipt = {"schema_version": SCHEMA, "image": image, "exit_code": result.returncode,
                   "network": "none", "filesystem": "read_only_except_scratch",
                   "environment": sorted(ENVIRONMENT), "qualification": "not_proven"}
        if receipts is not None:
            receipts.append(receipt)
        if result.returncode != 0:
            detail = (result.stderr or result.stdout).strip().splitlines()[-1:] or ["no output"]
            raise SandboxError(f"isolated source validation refused: {detail[0]}")
        return receipt
    return execute


def _inside():
    """Container entry: run the canonical closure on the read-only mounts."""
    import release_private_producer as producer
    data = Path(DATA)
    manifest = json.loads((data / "manifest.json").read_bytes())
    context = json.loads((data / "context.json").read_bytes())
    frozen_bytes = (data / "frozen-topology.json").read_bytes()
    producer.validate_v4_sources(Path(CANDIDATE), manifest, context, frozen_bytes,
                                 Path(FROZEN), Path(PREPARED))
    print("isolated source validation passed")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(_inside())
    except Exception as error:  # report one line; the host turns it into a refusal
        print(f"{type(error).__name__}: {error}", file=sys.stderr)
        sys.exit(1)
