#!/usr/bin/env python3
"""Select, execute or verify the Rust part of a native merge-group result."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import time

import yaml

if __package__:
    from . import queue_product_plan as selector, queue_product_run as runner
    from .dap_authority_common import AuthorityError, scan_rust_source
else:
    from dap_authority_common import AuthorityError, scan_rust_source
    import queue_product_plan as selector
    import queue_product_run as runner

SCHEMA = "queue-product.v1"
PLANNER = "scripts/ci/queue_product_plan.py"
MERGE_SURFACE = "scripts/ci/required-merge-surface.sh"
ERRORS = (
    OSError,
    ValueError,
    KeyError,
    IndexError,
    TypeError,
    subprocess.SubprocessError,
    yaml.YAMLError,
    runner.Rejected,
)


def git(*args):
    return subprocess.check_output(
        ["git", "-c", "core.fsmonitor=false", *args],
        env={k: v for k, v in os.environ.items() if not k.startswith("GIT_")},
        timeout=60,
    )


def subject(base, head):
    for sha in (base, head):
        if not re.fullmatch("[0-9a-f]{40}", sha) or sha == "0" * 40:
            raise ValueError("expected exact base and head commits")
    if (
        git("rev-parse", "HEAD").decode().strip() != head
        or Path(git("rev-parse", "--show-toplevel").decode().strip()).resolve() != Path.cwd()
        or git("status", "--porcelain", "--untracked-files=normal")
    ):
        raise ValueError("not at the clean group root")
    git("merge-base", "--is-ancestor", base, head)
    identity = dict(
        base=base,
        head=head,
        tree=git("rev-parse", head + "^{tree}").decode().strip(),
        run_id="local",
        run_attempt="1",
    )
    if os.environ.get("GITHUB_ACTIONS"):
        group = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())["merge_group"]
        if (
            os.environ["GITHUB_EVENT_NAME"] != "merge_group"
            or os.environ["GITHUB_SHA"] != head
            or group["base_sha"] != base
            or group["head_sha"] != head
        ):
            raise ValueError("stale native group")
        for name in ("run_id", "run_attempt"):
            value = os.environ["GITHUB_" + name.upper()]
            if not re.fullmatch("[1-9][0-9]*", value):
                raise ValueError(f"invalid {name}")
            identity[name] = value
    return identity


def covered_by_surface(path, head):
    if not path:
        return set()
    receipt = json.loads(path.read_bytes())
    source = Path(MERGE_SURFACE).read_bytes()
    commands = re.findall(r"^# required merge surface command \d+: (.*)$", source.decode(), re.M)
    expected = dict(
        kind="required_merge_surface_admission",
        result="pass",
        head=head,
        head_at_receipt=head,
        tracked_tree_clean=True,
        exit_code=0,
        script_sha256=hashlib.sha256(source).hexdigest(),
        command_names=commands,
        commands_attempted=len(commands),
        commands_required=len(commands),
    )
    if not commands or any(receipt[k] != v for k, v in expected.items()):
        raise ValueError("required merge surface receipt missing, stale or incomplete")
    return declared_surface()


def declared_surface():
    """Forecast only. The run and verification still require the G-bound receipt."""
    source = Path(MERGE_SURFACE).read_bytes()
    # Only unfiltered, default-feature commands. A named --bin filter or
    # a single test-case filter does not discharge a whole harness.
    commands = re.findall(
        r"^cargo test -p ([\w-]+)((?: --test [\w-]+)+) --locked -- --nocapture$", source.decode(), re.M
    )
    return {
        (package, target) for package, tests in commands for target in re.findall(r" --test ([\w-]+)", tests)
    }


# The immutable required surface filters by module only for these two owners.
# A filter never discharges other xtask tests or production code.
MODULE_COMMANDS = {
    "ci_cache_inventory": (
        8,
        "cargo test -p xtask --bin xtask tasks::ci_cache_inventory --locked -- --nocapture",
    ),
    "changelog": (27, "cargo test -p xtask --bin xtask --locked -- --nocapture changelog changie"),
}


def terminal_test_edit(before, after):
    """Only the interior of the same final #[cfg(test)] module can differ."""
    marker = "\n#[cfg(test)]\nmod tests {\n"
    signatures = []
    for blob in (before, after):
        text = blob.decode("utf-8")
        try:
            _, masked = scan_rust_source(text)
        except AuthorityError:
            return False
        prefix, sep, body = masked.partition(marker)
        if not sep or marker in body or not body.endswith("\n}\n"):
            return False
        # The project scanner blanks literals (including raw YAML fixtures),
        # nested comments and char literals, preserving the original offsets.
        depth = 0
        for brace in re.findall("[{}]", body[:-2]):
            depth += 1 if brace == "{" else -1
            if depth < 0:
                return False
        if depth:
            return False
        # Do not reuse a successful filtered invocation for removed/disabled
        # tests. These modules have only ordinary #[test] and #[cfg(unix)].
        tests = len(re.findall(r"#\[test\]\s*fn\s+\w+", body))
        remainder = body.replace("#[test]", "").replace("#[cfg(unix)]", "")
        if not tests or tests != body.count("#[test]") or re.search(r"#\s*!?\s*\[", remainder):
            return False
        signatures.append((text[: len(prefix) + len(marker)], body.count("#[cfg(unix)]"), tests))
    old, new = signatures
    return before != after and old[:2] == new[:2] and old[2] <= new[2]


def covered_modules(base, head, paths):
    """Discharge changed test bodies only after verifying the complete surface."""
    if {
        MERGE_SURFACE,
        "scripts/ci/dap_authority_common.py",
        "xtask/src/tasks/mod.rs",
        "xtask/src/main.rs",
        "xtask/Cargo.toml",
    }.intersection(paths):
        return {}
    discharged = {}
    for module, (number, command) in MODULE_COMMANDS.items():
        path = f"xtask/src/tasks/{module}.rs"
        if path not in paths:
            continue
        script = Path(MERGE_SURFACE).read_text(encoding="utf-8")
        prefix = rf"^# required merge surface command {number}: [^\n]+\n"
        expected = "_step_index=$((_step_index + 1))\n" + command
        if not re.search(prefix + re.escape(expected) + "$", script, re.M):
            continue
        if all(git("ls-tree", ref, "--", path).startswith(b"100644 blob ") for ref in (base, head)):
            if terminal_test_edit(git("show", f"{base}:{path}"), git("show", f"{head}:{path}")):
                discharged[path] = number
    return discharged


def portfolio(read):
    policy = selector.Portfolio()
    policy.include(*(read(path) for path in (selector.GATES, selector.MANIFEST, selector.LOCK)))
    return policy


def prior_plan(base, metadata, paths, covered):
    """Use the protected planner on the same G metadata and complete change."""
    with tempfile.TemporaryDirectory() as directory:
        files = [PLANNER, "scripts/ci/run_parser_integration.py"]
        inputs = "scripts/ci/queue_product_inputs.py"
        if git("ls-tree", "--name-only", base, "--", inputs):
            files.append(inputs)
        for path in files:
            (Path(directory) / Path(path).name).write_bytes(git("show", f"{base}:{path}"))
        args = [directory, base]
        code = """
import json, sys, subprocess
from pathlib import Path
sys.path.insert(0, sys.argv[1])
import queue_product_plan as planner
metadata, paths, covered = json.load(sys.stdin)
ws = planner.Workspace(Path.cwd(), metadata)
old = planner.Portfolio()
old.include(*(subprocess.check_output(["git", "show", sys.argv[2]+":"+path])
              for path in (planner.GATES, planner.MANIFEST, planner.LOCK)))
scope = planner.select(ws, paths, True)
print(json.dumps(planner.plan(ws, scope, old, {tuple(pair) for pair in covered})))
"""
        return json.loads(
            subprocess.check_output(
                [sys.executable, "-I", "-B", "-c", code, *args],
                input=json.dumps([metadata, paths, sorted(covered)]).encode(),
                timeout=60,
            )
        )


def conserve(prior, candidate):
    """Require an explicit review decision for incompatible contract changes."""
    current = {r["id"]: r for r in candidate["obligations"]}
    for row in prior["obligations"]:
        other = current.get(row["id"])
        if row == other:
            continue
        if other and row["kind"] == "test" and other["kind"] == "test":
            if all(row[k] == other[k] for k in ("profile", "package", "features", "resolved_features", "products", "companions")) and all(
                s in other["suites"] for s in row["suites"]
            ):
                continue
        raise ValueError(f"candidate does not conserve protected obligation {row['id']}")


def select(identity, merge_surface, force=False, expect_surface=False):
    base, head = identity["base"], identity["head"]
    # Same NUL-delimited, rename-as-delete/add semantics as change_set.
    diff = git("diff", "--no-ext-diff", "--no-renames", "--name-only", "-z", base, head, "--")
    if not diff or not diff.endswith(b"\0"):
        raise ValueError("missing or empty B..G change")
    paths = sorted(diff[:-1].decode().split("\0"))
    installed = bool(git("ls-tree", "--name-only", base, "--", PLANNER))
    covered = declared_surface() if expect_surface else covered_by_surface(merge_surface, head)
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--offline", "--no-deps", "--format-version", "1", "--locked"],
            env={**os.environ, "RUSTUP_AUTO_INSTALL": "0"},
            timeout=60,
        )
    )
    workspace = selector.Workspace(Path.cwd(), metadata)
    policy = portfolio(lambda path: Path(path).read_bytes())
    controls = any(p in selector.CONTROLS or p.startswith("scripts/ci/queue_product") for p in paths)
    modules = {}
    if (merge_surface or expect_surface) and not force and not (installed and controls):
        modules = covered_modules(base, head, paths)
    scope = selector.select(workspace, set(paths) - modules.keys(), installed, policy_paths=paths)
    if force:
        scope.wide.add("portfolio preview")
    if controls:
        # A catalog edit cannot reduce the old suite/feature set. A removed
        # Cargo target fails closed until its migration has been reviewed.
        policy.include(
            *(git("show", f"{base}:{p}") for p in (selector.GATES, selector.MANIFEST, selector.LOCK))
        )
    plan = selector.plan(workspace, scope, policy, covered)
    if installed and controls:
        conserve(prior_plan(base, metadata, paths, covered), plan)
    plan["changed_paths"] = paths
    plan["covered_test_modules"] = modules
    return plan, workspace


def validate_selection(preview, identity, plan):
    if (
        preview["schema"] != SCHEMA
        or preview["status"] != "planned"
        or preview["subject"] != identity
        or preview["plan"] != plan
    ):
        raise ValueError("product selection drift since the pre-build plan")


def validate(packet, identity, plan):
    if (
        packet["schema"] != SCHEMA
        or packet["subject"] != identity
        or packet["plan"] != plan
        or packet["status"] != ("passed" if plan["obligations"] else "not_applicable")
    ):
        raise ValueError("wrong product receipt identity, plan or status")
    total = 0
    products = {}
    for row, result in zip(plan["obligations"], packet["results"], strict=True):
        if row["id"] != result["id"] or result["status"] != "passed":
            raise ValueError("selected obligation missing, duplicated or not successful")
        if row["kind"] != "doc" and (
            any(type(result[k]) is not int or result[k] < 0 for k in ("fresh", "rebuilt"))
            or result["fresh"] + result["rebuilt"] <= 0
        ):
            raise ValueError("no Cargo build evidence")
        if row["kind"] == "product" and (
            not re.fullmatch("[0-9a-f]{64}", result["sha256"])
            or result["target"] != row["target"]
            or result["executable"] != row["executable"]
            or result["profile"] != row["profile"]
            or result["features"] != row["features"]
        ):
            raise ValueError("unverified normal product")
        if row["kind"] == "product":
            products[row["package"]] = result["sha256"]
        if row["kind"] in ("doc", "test"):
            count = result["expected_cases"]
            if (
                type(count) is not int
                or type(result["passed_cases"]) is not int
                or count <= 0
                or count != result["passed_cases"]
                or not re.fullmatch("[0-9a-f]{64}", result["case_sha256"])
            ):
                raise ValueError("empty or incomplete runtime evidence")
            total += count
            if row["kind"] == "test":
                companions = result["companion_sha256"]
                if (
                    sorted(products) != row["products"]
                    or result["product_sha256"] != products
                    or sorted(companions) != row["companions"]
                    or any(not re.fullmatch("[a-f0-9]{64}", sha) for sha in companions.values())
                ):
                    raise ValueError("missing or substituted runtime product or companion")
                for suite, proof in zip(row["suites"], result["suites"], strict=True):
                    runner.verify_test_path(proof["executable"], row["package"], suite["name"])
                    mandatory = suite.get("required_cases", ())
                    if suite.get("include_ignored"):
                        mandatory = (*mandatory, suite["required_case"])
                    runner.verify_census(proof, mandatory)
                    if (
                        any(proof[key] != value for key, value in suite.items())
                        or (suite.get("include_ignored") and proof["ignored_cases"] != 0)
                        or proof["profile"] != row["profile"]
                        or proof["features"] != row["resolved_features"]
                        or not set(row["features"]) <= set(proof["features"])
                        or not re.fullmatch("[0-9a-f]{64}", proof["sha256"])
                        or not re.fullmatch("[0-9a-f]{64}", proof["case_sha256"])
                        or type(proof["expected_cases"]) is not int
                        or type(proof["passed_cases"]) is not int
                        or proof["expected_cases"] != proof["passed_cases"]
                        or proof["passed_cases"] <= 0
                    ):
                        raise ValueError("wrong or incomplete suite")
                combined = runner.case_digest(s["case_sha256"] for s in result["suites"])
                if (
                    count != sum(s["passed_cases"] for s in result["suites"])
                    or result["case_sha256"] != combined
                ):
                    raise ValueError("inconsistent runtime evidence")
    if any(type(packet[k]) is not int or packet[k] != total for k in ("expected_cases", "passed_cases")):
        raise ValueError("inconsistent runtime total")


def write(path, packet):
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as out:
        json.dump(packet, out, sort_keys=True, indent=2)
        out.write("\n")
    Path(out.name).replace(path)


def workdir():
    parent = Path(os.environ.get("RUNNER_TEMP", tempfile.gettempdir())).resolve()
    location = os.environ.get("QUEUE_PRODUCT_ROOT")
    root = Path(location) if location else Path(tempfile.mkdtemp(prefix="queue-product-", dir=parent))
    if (
        root.resolve() != root
        or not root.is_relative_to(parent)
        or root == parent
        or root.is_relative_to(Path.cwd())
        or any((root / n).is_symlink() for n in ("target", "build", "products"))
    ):
        raise ValueError("private target/build root required under RUNNER_TEMP")
    root.mkdir(mode=0o700, exist_ok=True)
    return root


def execute(packet, receipt, workspace):
    rows = packet["plan"]["obligations"]
    packet["results"] = [dict(id=r["id"], status="unattempted") for r in rows]
    if not rows:
        packet["status"] = "not_applicable"
        return
    if not sys.platform.startswith("linux"):
        raise ValueError("execution requires Linux")
    worker = runner.Worker(workspace, workdir(), time.monotonic() + 5400)
    packet["worker"] = {
        "rustc": worker.compiler,
        "cargo": worker.cargo,
        "jobs": worker.env["CARGO_BUILD_JOBS"],
    }
    for row, result in zip(rows, packet["results"], strict=True):
        started = time.monotonic()
        result["status"] = "not_proven"
        write(receipt, packet)
        print(f"queue-product {row['id']}", flush=True)
        try:
            worker.perform(row, result)
        except runner.Rejected:
            result["status"] = "failed"
            raise
        finally:
            result["seconds"] = round(time.monotonic() - started, 3)
        result["status"] = "passed"
        packet["expected_cases"] += result.get("expected_cases", 0)
        packet["passed_cases"] += result.get("passed_cases", 0)
    packet["status"] = "passed"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("plan", "run", "verify"))
    parser.add_argument("--base", required=True)
    parser.add_argument("--head", required=True)
    parser.add_argument("--receipt", required=True, type=Path)
    parser.add_argument("--merge-surface", type=Path)
    parser.add_argument(
        "--portfolio", action="store_true", help="plan the supported portfolio for review only"
    )
    parser.add_argument(
        "--expect-surface", action="store_true", help="plan for the declared required merge surface"
    )
    parser.add_argument("--expected-plan", type=Path, help="require the exact pre-build plan")
    args = parser.parse_args(argv)
    if args.expect_surface and (args.action != "plan" or args.merge_surface or args.portfolio):
        parser.error("--expect-surface belongs only to the pre-build plan")
    if args.expected_plan and args.action == "plan":
        parser.error("--expected-plan belongs only to execution and verification")
    if args.portfolio and args.action != "plan":
        parser.error("--portfolio is a plan-only option")
    packet = dict(schema=SCHEMA, status="not_proven", expected_cases=0, passed_cases=0, results=[])
    verify = args.action == "verify"
    try:
        if not verify:
            write(args.receipt, packet)
        identity = packet["subject"] = subject(args.base, args.head)
        plan, workspace = select(identity, args.merge_surface, args.portfolio, args.expect_surface)
        packet["plan"] = plan
        if args.expected_plan:
            preview = json.loads(args.expected_plan.read_bytes())
            validate_selection(preview, identity, plan)
        if verify:
            packet = json.loads(args.receipt.read_bytes())
            validate(packet, identity, plan)
        elif args.action == "plan":
            packet["status"] = "planned"
        else:
            execute(packet, args.receipt, workspace)
            validate(packet, identity, plan)
        if subject(args.base, args.head) != identity:
            raise ValueError("group changed during proof")
        if not verify:
            write(args.receipt, packet)
        print(
            f"queue-product {packet['status']}, {len(plan['obligations'])} obligations, "
            f"{packet['passed_cases']} passed cases"
        )
        return 0
    except ERRORS as error:
        if not verify:
            packet["status"] = "failed" if isinstance(error, runner.Rejected) else "not_proven"
            packet["error"] = str(error)[:1024]
            write(args.receipt, packet)
        print(f"queue-product rejected {error!r}", file=sys.stderr)
        return 1


def interrupted(_signum, _frame):
    raise InterruptedError("queue worker terminated")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupted)
    raise SystemExit(main())
