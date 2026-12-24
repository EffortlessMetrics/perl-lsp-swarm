"""Count the real libtest executions of the immutable merge-surface commands.

Cargo invokes this observer as its Linux target runner. Keep the original
commands, arguments and pipefail checks. No second build or second test run.
"""

from __future__ import annotations

from collections import Counter
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import time

from queue_product_run import Executable, SUMMARY, artifacts, evidence, execute, listed, verify_census, verify_test_path

SCRIPT = Path("scripts/ci/required-merge-surface.sh")
RUNNER = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER"
RECORDS = "NATIVE_SURFACE_RECORDS"


def inventory(source):
    """Keep each filter, including distinct uses of one prepared binary."""
    result = []
    for line in source.replace("\\\n", " ").splitlines():
        if not line.startswith("cargo test "):
            continue
        command = shlex.split(line.partition(" | ")[0])
        if command[:3] != ["cargo", "test", "-p"] or command.count("--locked") != 1:
            raise ValueError("unclassified merge surface command")
        package = command[3]
        end = command.index("--")
        before = command[4:end]
        before.remove("--locked")
        targets = []
        while before and before[0] in ("--bin", "--test"):
            targets.append((before.pop(0), before.pop(0)))
        if not targets or any(arg.startswith("-") for arg in before):
            raise ValueError("unclassified merge surface target")
        for kind, name in targets:
            result.append(
                {"package": package, "kind": kind, "name": name, "args": before + command[end + 1 :]}
            )
    if not result:
        raise ValueError("empty merge surface")
    return result


def prepare(commands, env):
    """Schedule the independent links together for each compatible Cargo invocation."""
    batches = {}
    for target in commands:
        batches.setdefault(target["package"], set()).add((target["kind"], target["name"]))
    products = {}
    for package, targets in batches.items():
        args = [
            "cargo",
            "test",
            "--locked",
            "--no-run",
            "--message-format=json-render-diagnostics",
            "-p",
            package,
        ]
        for kind, name in sorted(targets):
            args.extend([kind, name])
        started = time.monotonic()
        output = execute(args, env=env, cwd=Path.cwd(), deadline=started + 1500)
        units = artifacts(output)
        prepared = {}
        for kind, name in targets:
            (item,) = [
                u
                for u in units
                if u["target"]["name"] == name
                and u["target"]["kind"] == [kind[2:]]
                and u["profile"]["test"]
                and u["executable"]
            ]
            path = Path(item["executable"])
            build_root = Path(env["CARGO_BUILD_BUILD_DIR"])
            verify_test_path(Path("build") / path.relative_to(build_root), package, name)
            if item["filenames"] != [item["executable"]] or not item["profile"]["debug_assertions"]:
                raise ValueError("foreign merge surface executable")
            prepared[name] = Executable.bind(path).sha256
        products[package] = {
            "targets": prepared,
            "fresh": sum(u["fresh"] for u in units),
            "rebuilt": sum(not u["fresh"] for u in units),
            "seconds": round(time.monotonic() - started, 3),
        }
    return products


def case_filters(args):
    """Parse only libtest options in the protected command inventory."""
    filters = []
    remaining = iter(args)
    for arg in remaining:
        if arg == "--color" and next(remaining, None) == "never":
            continue
        if arg in {"--exact", "--test-threads=1", "--nocapture"}:
            continue
        if not arg or arg.startswith("-"):
            raise ValueError("unclassified merge surface filter")
        filters.append(arg)
    return filters


def validate(source, packet):
    commands = inventory(source)
    products, rows = packet["prepared"], packet["runs"]
    expected = Counter(
        (c["name"].replace("-", "_"), tuple(c["args"]), products[c["package"]]["targets"][c["name"]])
        for c in commands
    )
    if expected != Counter((row["target"], tuple(row["args"]), row["sha256"]) for row in rows):
        raise ValueError("missing or substituted merge surface execution")
    for row in rows:
        args = row["args"]
        filters = case_filters(args)
        exact = "--exact" in args
        verify_census(row, filters if exact else ())
        names = row["expected_names"]
        if exact and sorted(names) != sorted(filters):
            raise ValueError("unexpected cases outside exact filter")
        if filters and any(not any(f in name for f in filters) for name in names):
            raise ValueError("case outside merge surface filters")
        if not (
            type(row["expected_cases"]) is int
            and type(row["passed_cases"]) is int
            and row["expected_cases"] > 0
            and row["expected_cases"] == row["passed_cases"]
            and row["ignored_cases"] == 0
            and re.fullmatch("[a-f0-9]{64}", row["sha256"])
            and re.fullmatch("[a-f0-9]{64}", row["case_sha256"])
        ):
            raise ValueError("incomplete merge surface execution")


def run(out):
    with tempfile.TemporaryDirectory(dir=os.environ["RUNNER_TEMP"]) as work:
        command = f"{sys.executable} -B {Path(__file__).resolve()}"
        if len(command.split()) != 3 or RUNNER in os.environ:
            raise ValueError("unexpected merge-surface runner environment")
        env = dict(os.environ, **{RUNNER: command, RECORDS: work})
        source = SCRIPT.read_text()
        prepared = prepare(inventory(source), env)
        subprocess.run(["bash", SCRIPT], check=True, env=env)
        rows = [json.loads(path.read_bytes()) for path in Path(work).glob("*.json")]
        rows.sort(key=lambda row: (row["target"], row["case_sha256"]))
        packet = {"prepared": prepared, "runs": rows}
        validate(source, packet)
        out.write_text(json.dumps(packet, indent=2) + "\n")


def observe(path, args):
    env = os.environ.copy()
    root = Path(env.pop(RECORDS))
    env.pop(RUNNER, None)
    if path == Path(env["CARGO_TARGET_DIR"], "debug", "xtask") and args == ["ci-cache-inventory", "--check"]:
        os.execve(path, [str(path), *args], env)
    match = re.fullmatch(r"([\w-]+)-[0-9a-f]{16}", path.name)
    if not match or not path.is_relative_to(Path(env["CARGO_BUILD_BUILD_DIR"])):
        raise ValueError("unrecognized merge surface harness")
    binary = Executable.bind(path)
    deadline = time.monotonic() + 1500
    with path.open("rb") as stream:

        def invoke(*extra):
            binary.verify()
            output = execute(
                [str(path), *args, *extra], env=env, cwd=Path.cwd(), deadline=deadline, fd=stream.fileno()
            )
            binary.verify()
            return output

        expected = listed(invoke("--list", "--format", "terse"))
        if not expected:
            raise ValueError("no selected tests in " + path.name)
        with tempfile.NamedTemporaryFile(dir=root) as log:
            output = invoke("--logfile", log.name)
            records = log.read().decode()
    # The package/target-specific filters were already applied to --list.
    # libtest still counts all cases *outside* those filters in its summary.
    summary = SUMMARY.fullmatch(output.rstrip().rpartition("\n")[2].split(" finished in ")[0])
    if not summary:
        raise ValueError("missing libtest summary for " + path.name)
    proof = evidence(expected, set(), records, output, int(summary[3]))
    proof.update(target=match[1].replace("-", "_"), sha256=binary.sha256, args=args)
    with tempfile.NamedTemporaryFile(mode="w", dir=root, delete=False, suffix=".json") as record:
        json.dump(proof, record)
    sys.stdout.write(output)


if __name__ == "__main__":
    observe(Path(sys.argv[1]), sys.argv[2:])
