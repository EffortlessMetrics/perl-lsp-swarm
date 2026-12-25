"""Offline public API fixtures selected on the actual merge group."""

import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


LABEL = "shell:public-api-label"
RATCHET = "shell:public-api-ratchet"
# Ordered PASS names, one per line including the final newline. An intentional
# case change needs an independently reviewed census, never a smaller live count.
CASES = {
    LABEL: (12, "0de6144a7fb7924137ac6750dc0e5ec395fe38c7f9d355fa1adda56a6df9823c"),
    RATCHET: (69, "c58ed16cc3a66a851e4d746e2486ac63713b21360403cb53e7f9528931052dfe"),
}
PRESENCE = {
    ".github/workflows/workflow-policy.yml",
    "scripts/ci/candidate_proof_presence.py",
    "scripts/ci/test_candidate_proof_presence.py",
}
SHARED = PRESENCE | {
    ".github/workflows/native-queue.yml",
    "scripts/ci/native_policy.py",
    "scripts/ci/native_public_api.py",
    "scripts/ci/test_native_public_api.py",
    "scripts/ci/native_receipts.py",
    "scripts/ci/native_queue.py",
}


def stem(check):
    if check not in CASES:
        raise ValueError(f"unknown shell check {check}")
    return check.removeprefix("shell:")


def script(check):
    return Path(f"scripts/tests/test-{stem(check)}.sh")


def selected(paths):
    changed = set(paths)
    if SHARED & changed:
        return [LABEL, RATCHET]
    result = []
    if {
        script(LABEL).as_posix(),
        ".github/ci-config.yml",
        "scripts/gh/ensure-labels.sh",
    } & changed:
        result.append(LABEL)
    if {
        script(RATCHET).as_posix(),
        "justfile",
        "scripts/ci/public_api_filter.awk",
    } & changed or any(path.startswith(".ci/public-api-baselines/") for path in changed):
        result.append(RATCHET)
    return result


def identity(check, packet):
    source = script(check)
    if not source.is_file() or source.resolve() != source.absolute():
        raise ValueError(f"missing or indirect fixture {source}")
    subject = packet.get("subject")
    if (
        not isinstance(subject, dict)
        or subject.get("phase") != "qualification"
        or not re.fullmatch("[0-9a-f]{40}", subject.get("head", ""))
        or packet.get("run_attempt") != "1"
        or check not in selected(packet.get("paths", []))
        or packet.get("obligations", []).count(check) != 1
    ):
        raise ValueError(f"unselected fixture {check}")
    # A digest of whatever is on disk cannot by itself bind the selected group.
    blob = subprocess.check_output(
        ["git", "cat-file", "blob", f"{subject['head']}:{source.as_posix()}"]
    )
    if source.read_bytes() != blob:
        raise ValueError(f"fixture changed after checkout: {source}")
    return {
        "argv": ["bash", source.as_posix()],
        "script_sha256": hashlib.sha256(blob).hexdigest(),
        "packet_sha256": hashlib.sha256(
            json.dumps(packet, sort_keys=True, allow_nan=False).encode()
        ).hexdigest(),
    }


def verify(check, packet, data):
    cases = data.get("cases") if isinstance(data, dict) else None
    count, digest = CASES[check]
    if (
        not isinstance(cases, list)
        or len(cases) != count
        or not all(isinstance(x, str) and x and x.splitlines() == [x] for x in cases)
        or len(set(cases)) != count
        or hashlib.sha256(("\n".join(cases) + "\n").encode()).hexdigest() != digest
        or data != {**identity(check, packet), "status": "pass", "cases": cases}
    ):
        raise ValueError(f"incomplete or stale shell fixture {check}")


# Both fixtures supply their own service or generator. Limit command lookup to
# the utilities they need, and catch fallback even if a recipe suppresses errors.
COMMON = "bash cat chmod dirname grep mkdir mktemp rm sed tr"
GUARD = """#!/bin/sh
if [ "${0##*/}" = rustc ] && [ "$#" -eq 2 ] && [ "$1" = +nightly ] && [ "$2" = --version ]; then
    echo 'rustc (fixture version probe)'
    exit 0
fi
echo "$0" >> "$TMPDIR/forbidden"
exit 97
"""


def execute(check, packet, output):
    record = identity(check, packet)
    with tempfile.TemporaryDirectory(prefix="api-proof-") as tmp:
        root = Path(tmp)
        tools = root / "tools"
        tools.mkdir()
        extra = "python3" if check == LABEL else "awk cmp cp diff head just mv sh sort uniq wc"
        for name in (COMMON + " " + extra).split():
            path = shutil.which(name)
            if not path:
                raise FileNotFoundError(f"missing fixture tool {name}")
            (tools / name).symlink_to(Path(path).absolute())
        for name in ("gh", "cargo", "cargo-public-api", "rustc", "rustup"):
            path = tools / name
            path.write_text(GUARD, encoding="utf-8")
            path.chmod(0o700)
        result = subprocess.run(
            record["argv"],
            check=True,
            capture_output=True,
            timeout=120,
            env={"HOME": tmp, "TMPDIR": tmp, "PATH": str(tools), "LC_ALL": "C.UTF-8"},
        )
        if (root / "forbidden").exists() or result.stderr:
            raise ValueError(f"unexpected command or diagnostic from {check}")
    if not result.stdout.endswith(b"\n"):
        raise ValueError(f"truncated output from {check}")
    lines = result.stdout.decode().splitlines()
    if check == RATCHET:
        if (
            not lines
            or lines[0] != "=== public-api ratchet executable regression fixture ==="
            or lines[-1] != "=== public-api ratchet regression fixture passed ==="
        ):
            raise ValueError(f"incomplete output from {check}")
        lines = lines[1:-1]
    if any(not line.startswith("PASS ") for line in lines):
        raise ValueError(f"unexpected output from {check}")
    record.update(status="pass", cases=[line.removeprefix("PASS ") for line in lines])
    verify(check, packet, record)
    with (output / f"{stem(check)}.json").open("x", encoding="utf-8") as f:
        json.dump(record, f, indent=2, sort_keys=True)
        f.write("\n")
