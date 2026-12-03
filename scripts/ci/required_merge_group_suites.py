"""Run the required xtask library and core runner suites on the exact native merge group."""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import time


def run_lib():
    cmd = ["cargo", "test", "--locked", "-p", "xtask", "--lib", "--", "--format", "pretty", "--color", "never"]
    anchor = False
    complete = False
    # Cargo/libtest stderr stays on the runner; only native stdout supplies the verdict.
    with subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True, errors="replace") as child:
        for line in child.stdout:
            print(line, end="", flush=True)
            anchor |= line.rstrip() == "test vim_host_toolchain::tests::archive_traversal_entry_is_refused ... ok"
            complete |= bool(re.fullmatch(r"test result: ok\. [1-9]\d* passed; 0 failed; \d+ ignored; 0 measured; 0 filtered out; finished in .+", line.rstrip()))
        status = child.wait()
    if status:
        raise subprocess.CalledProcessError(status, cmd)
    if not anchor or not complete:
        raise ValueError("missing named xtask library test or complete unfiltered libtest verdict")


RUNNER_TARGETS = {
    "tests::parses_file_invocation_with_core_switches": ("bin", 231),
    "cli_parse_inline_source_emits_tap_and_context": ("cli", 22),
}
START = re.compile(r"running ([0-9]+) tests?")
PASSED = re.compile(r"test (\S+)(?: - should panic)? \.\.\. ok")
SUMMARY = re.compile(
    r"test result: ok\. (\d+) passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; "
    r"finished in \d+(?:\.\d+)?s"
)


def runner_counts(lines):
    expected = None
    passed = set()
    results = {}
    for line in lines:
        if match := START.fullmatch(line):
            if expected is not None:
                raise ValueError("incomplete libtest harness")
            expected = int(match[1])
            passed.clear()
        elif match := PASSED.fullmatch(line):
            if expected is None or match[1] in passed:
                raise ValueError("unexpected or duplicate test outcome")
            passed.add(match[1])
        elif line.startswith("test result:"):
            match = SUMMARY.fullmatch(line)
            if not match or expected != int(match[1]) or expected != len(passed):
                raise ValueError("incomplete or unsuccessful libtest outcomes")
            targets = [spec for anchor, spec in RUNNER_TARGETS.items() if anchor in passed]
            if len(targets) != 1:
                raise ValueError("unrecognized or ambiguous core runner harness")
            target, floor = targets[0]
            if target in results or expected < floor:
                raise ValueError("duplicate or undersized core runner harness")
            results[target] = expected
            expected = None
    if expected is not None or set(results) != {"bin", "cli"}:
        raise ValueError("missing complete bin and CLI verdicts")
    return results


def run_runner():
    command = ["cargo", "test", "-p", "perl-core-test-runner", "--locked", "--tests", "--no-fail-fast",
               "--", "--format", "pretty", "--color", "never"]
    child = subprocess.run(command, stdout=subprocess.PIPE, text=True, errors="replace")
    print(child.stdout, end="", flush=True)
    child.check_returncode()
    return runner_counts(child.stdout.splitlines())


def subject():
    env = os.environ
    if env["GITHUB_EVENT_NAME"] != "merge_group":
        raise ValueError("not a native merge group")
    group = json.loads(Path(env["GITHUB_EVENT_PATH"]).read_bytes())["merge_group"]
    base, head = group["base_sha"], group["head_sha"]
    if not all(isinstance(s, str) and re.fullmatch(r"[0-9a-f]{40}", s) and s != "0" * 40 for s in (base, head)):
        raise ValueError("invalid native group commit identity")
    if base == head:
        raise ValueError("group commit must differ from its base")
    if head != env["GITHUB_SHA"] or head != subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip():
        raise ValueError("checked-out subject differs from native merge group")
    run, attempt = env["GITHUB_RUN_ID"], env["GITHUB_RUN_ATTEMPT"]
    if not all(re.fullmatch(r"[1-9]\d*", s) for s in (run, attempt)):
        raise ValueError("invalid native run/attempt identity")
    subprocess.run(["git", "merge-base", "--is-ancestor", base, head], check=True)
    return base, head, run, attempt


def require_clean_checkout(head):
    if subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip() != head:
        raise ValueError("checkout HEAD moved during native-group proof")
    # This is a full checkout. Sparse or assume-unchanged index entries would
    # let diff silently omit mutable bytes, so refuse them instead.
    entries = subprocess.check_output(["git", "ls-files", "-v", "-z", "--full-name"]).split(b"\0")
    if any(row[:1] == b"S" or row[:1].islower() for row in entries):
        raise ValueError("native-group proof needs a fully materialized, observable index")
    subprocess.run(["git", "diff", "--cached", "--ita-visible-in-index", "--quiet", "--no-ext-diff", "--ignore-submodules=none",
                    head, "--"], check=True)
    # Compare the actual bytes to Git blobs. A normal Git diff cleans content
    # through attributes (including newline normalization) and may reuse stat data.
    for entry in subprocess.check_output(["git", "ls-tree", "-rz", head]).split(b"\0")[:-1]:
        metadata, path = entry.split(b"\t", 1)
        mode, kind, expected = metadata.split()
        info = os.lstat(path)
        digest = hashlib.sha1(f"blob {info.st_size}\0".encode())
        if mode == b"120000" and stat.S_ISLNK(info.st_mode):
            digest.update(os.readlink(path))
        elif kind == b"blob" and stat.S_ISREG(info.st_mode) and mode == (
                b"100755" if info.st_mode & stat.S_IXUSR else b"100644"):
            with open(path, "rb") as source:
                hashlib.file_digest(source, lambda: digest)
        else:
            raise ValueError(f"unexpected checkout entry type or mode: {os.fsdecode(path)}")
        if digest.hexdigest().encode() != expected:
            raise ValueError(f"checkout bytes differ from native group: {os.fsdecode(path)}")
    # Use only the workflow's root Cargo/receipt directory as an exclusion.
    # Ordinary ignore rules can conceal live inputs (e.g. temp Rust files).
    # A real directory-only rule is also cheap: Git prunes the build tree.
    others = subprocess.check_output(["git", "ls-files", "-z", "--others", "--exclude=/target/", "--full-name"])
    if others:
        raise ValueError("unexpected untracked inputs outside root target/ invalidate exact-group proof")


def scope_selects_runner(scope, base, head, paths, package="perl-core-test-runner"):
    """Only a bound, positively unrelated v2 scope may omit the runner."""
    if (not isinstance(scope, dict) or type(scope.get("schema_version")) is not int
            or scope["schema_version"] != 2 or scope.get("base") != base or scope.get("head_sha") != head):
        return True, "scope identity is not proven"
    changed = scope.get("changed_files")
    if (not isinstance(changed, list) or any(not isinstance(path, str) for path in changed)
            or len(set(changed)) != len(changed) or set(changed) != set(paths)):
        return True, "scope paths are not proven"
    projections = []
    for key in ("direct_crates", "reverse_dep_closure", "architecture_wideners"):
        rows = scope.get(key)
        detail = "rule" if key == "architecture_wideners" else "reason"
        if (not isinstance(rows, list) or any(
                not isinstance(row, dict) or not isinstance(row.get("name"), str) or not row["name"]
                or not isinstance(row.get(detail), str) or not row[detail] for row in rows)):
            return True, "scope package projection is not proven"
        projections.append({row["name"] for row in rows})
    lanes = scope.get("selected_lanes")
    if (not isinstance(lanes, list) or any(
            not isinstance(lane, dict) or not isinstance(lane.get("lane"), str) or not lane["lane"]
            or not isinstance(lane.get("reason"), str) or not lane["reason"]
            or not isinstance(lane.get("scope"), list)
            or any(not isinstance(name, str) or not name for name in lane["scope"]) for lane in lanes)):
        return True, "scope lane projection is not proven"
    risk = scope.get("risk_tags")
    if not isinstance(risk, list) or any(not isinstance(tag, str) for tag in risk) or "dep_change" in risk:
        return True, "dependency scope is not proven"
    packages = set().union(*projections, *(set(lane["scope"]) for lane in lanes))
    if package in packages:
        return True, "scope selects the runner"
    # Keep prose optimization outside package/fixture and proof roots. The
    # owner classifies any .txt/.md suffix as prose before package ownership.
    if scope.get("diff_class") == "prose_only" and set(paths) == {"README.md"} and not packages:
        return False, "bound README-only scope"
    direct, reverse, _ = projections
    covered = all(any(path.startswith(f"crates/{name}/") for name in direct) for path in paths)
    complete = any(lane["lane"] == "test_scoped" and direct | reverse <= set(lane["scope"]) for lane in lanes)
    if scope.get("diff_class") == "code" and direct and covered and complete:
        return False, "bound unrelated package scope"
    return True, "scope does not prove the runner unrelated"


def runner_selection(base, head, package="perl-core-test-runner"):
    """Consume the existing built selector; unavailable or unknown scope runs."""
    try:
        changed = subprocess.check_output([
            "git", "diff", "--no-renames", "--name-only", "-z", base, head, "--",
        ])
        paths = [path.decode("utf-8") for path in changed.split(b"\0") if path]
    except (OSError, UnicodeError, subprocess.CalledProcessError):
        return True, "changed inputs are unavailable"
    if not paths:
        return True, "empty scope does not waive the runner"
    # Global Cargo, toolchain and proof inputs must run before ci-scope's
    # unlocked cargo metadata can rewrite a lockfile. Unknown roots run too.
    if any(path.startswith(f"crates/{package}/")
           or Path(path).name in {"Cargo.toml", "Cargo.lock", "build.rs", "rust-toolchain", "rust-toolchain.toml"}
           or ".cargo" in Path(path).parts
           or (path != "README.md" and not path.startswith("crates/")) for path in paths):
        return True, "runner, global, or unowned input"
    binary = Path("target/debug/xtask").resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        return True, "existing xtask selector is unavailable"
    try:
        with tempfile.TemporaryDirectory(prefix="required-runner-scope-", dir="target") as directory:
            receipt = str(Path(directory).resolve() / "subject.json")
            root = str(Path.cwd())
            subprocess.run([str(binary), "ci-subject", "--root", root, "--receipt", receipt],
                           check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=60)
            raw = subprocess.check_output([
                str(binary), "ci-scope", "--root", root, "--subject", receipt, "--format", "json",
            ], stderr=subprocess.PIPE, timeout=60)
            decision = scope_selects_runner(json.loads(raw), base, head, paths, package)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        if isinstance(error, subprocess.CalledProcessError) and error.returncode < 0:
            raise ValueError("scope producer was terminated; descendant settlement is not proven") from error
        decision = True, "existing scope producer did not establish an unrelated scope"
    finally:
        # Planner failure may retain execution only on intact G. In particular,
        # normalization by cargo metadata must fail, never silently fall back.
        # Timeouts also abort: killing xtask alone does not settle its Cargo child.
        require_clean_checkout(head)
    return decision


def main(*, preflight=False):
    if preflight:
        # Absence, failed/skipped prerequisites, and a negative eligibility
        # output refuse before any toolchain, compile, or library test spend.
        env = os.environ
        if (env["DRAFT_RESULT"], env["RUN_CI"], env["PREFLIGHT_RESULT"], env["IS_LATEST"]) != (
                "success", "true", "success", "true"):
            raise ValueError("required merge-group prerequisites did not succeed and admit this subject")
    base, head, run, attempt = subject()
    require_clean_checkout(head)
    if preflight:
        return
    # Attempt both proof obligations on an intact checkout even if a suite
    # fails. A change of source between suites stops further execution.
    failures = []
    results = {}
    for name, execute in (("xtask", run_lib), ("runner", run_runner)):
        if name == "runner":
            selected, reason = runner_selection(base, head)
            print(f"runner scope: {'run' if selected else 'skip'} ({reason}); base={base} group={head}", flush=True)
            if not selected:
                results[name] = None
                require_clean_checkout(head)
                continue
        started = time.monotonic()
        try:
            results[name] = execute()
        except (subprocess.CalledProcessError, ValueError) as error:
            print(error, file=sys.stderr, flush=True)
            failures.append(error)
        print(f"{name} Cargo wall time: {time.monotonic() - started:.3f}s", flush=True)
        require_clean_checkout(head)
    if failures:
        raise failures[0]
    counts = results["runner"]
    runner = f"bin={counts['bin']} cli={counts['cli']}" if counts is not None else "not selected (proven unrelated scope)"
    print(f"xtask --lib: executed; perl-core-test-runner {runner}; base={base} group={head} run={run} attempt={attempt}")


if __name__ == "__main__":
    args = sys.argv[1:]
    if args not in ([], ["--preflight"]):
        raise SystemExit("expected no arguments or --preflight")
    try:
        main(preflight=bool(args))
    except subprocess.CalledProcessError as error:
        raise SystemExit(error.returncode if error.returncode > 0 else 128 - error.returncode)
