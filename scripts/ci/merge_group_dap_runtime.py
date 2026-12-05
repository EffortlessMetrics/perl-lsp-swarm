"""Execute default-eligible perl-dap integration targets on an exact selected native group."""
import hashlib
import json
import os
import re
from pathlib import Path
import subprocess
import sys
import tempfile


def record_harness(argv):
    """Cargo invokes this runner instead of the native harness directly."""
    executable = Path(argv[0]).resolve(strict=True)
    result = subprocess.run([str(executable), *argv[1:]])
    if result.returncode:
        return result.returncode if result.returncode > 0 else 128 - result.returncode
    digest = hashlib.sha256(os.fsencode(executable)).hexdigest()
    with (Path(os.environ["DAP_WITNESS_DIR"]) / digest).open("x") as stream:
        json.dump(str(executable), stream)
    return 0


def default_targets(package):
    active = set()
    queue = ["default"]
    while queue:
        name = queue.pop()
        if name not in active:
            active.add(name)
            queue.extend(package["features"].get(name, []))
    targets = [row["name"] for row in package["targets"] if row["kind"] == ["test"]
               and set(row.get("required-features", [])) <= active]
    if not targets or len(targets) != len(set(targets)):
        raise ValueError("missing or duplicate Cargo integration targets")
    return sorted(targets)


def require_runtime(targets, artifacts, witness_dir):
    if set(artifacts) != set(targets) or len(set(artifacts.values())) != len(targets):
        raise ValueError("Cargo did not produce exactly the selected test executables")
    observed = [json.loads(p.read_text()) for p in Path(witness_dir).iterdir()]
    if sorted(observed) != sorted(artifacts.values()):
        raise ValueError("missing, duplicate or foreign successful native harness invocation")


def execute(root):
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]))
    package, = [p for p in metadata["packages"] if p["name"] == "perl-dap"
                and p["id"] in metadata["workspace_members"]
                and Path(p["manifest_path"]).resolve() == root / "crates/perl-dap/Cargo.toml"]
    targets = default_targets(package)
    # Preserve the routed suite's real server-binary prerequisite and Cargo's
    # own launch environment, cwd and libtest behavior for every integration test.
    subprocess.run(["cargo", "build", "--locked", "-p", "perllsp"], check=True)
    server = Path(metadata["target_directory"]) / "debug/perllsp"
    if not server.is_file() or not os.access(server, os.X_OK):
        raise ValueError("missing built perllsp executable")
    integrations = [row for row in package["targets"] if row["kind"] == ["test"]]
    feature_targets = [row for row in integrations if row["name"] not in targets]
    if any(set(row.get("required-features", [])) != {"test-helpers"} for row in feature_targets):
        raise ValueError("unclassified perl-dap integration target feature configuration")
    run_targets(package["id"], server, targets, [])
    if feature_targets:
        run_targets(package["id"], server, sorted(row["name"] for row in feature_targets), ["test-helpers"])


def run_targets(package_id, server, targets, features):
    command = ["cargo", "test", "--locked", "-p", "perl-dap", "--no-fail-fast",
               "--message-format=json-render-diagnostics"]
    if features:
        command.extend(["--features", ",".join(features)])
    for name in targets:
        command.extend(["--test", name])
    # Cargo splits the configured runner string on whitespace. An independent
    # temporary executable avoids quoting the checkout or Python installation.
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="group-dap-") as folder:
        tmp = Path(folder)
        witness_dir = tmp / "success"
        witness_dir.mkdir()
        launcher = tmp / "runner"
        launcher.write_text('#!/bin/sh\nexec "$DAP_PYTHON" -IB "$DAP_RECORDER" --record "$@"\n')
        launcher.chmod(0o700)
        env = dict(os.environ, PERL_LSP_BIN=str(server), PERL_LSP_DAP_REQUIRE_PERL="1",
                   DAP_WITNESS_DIR=str(witness_dir),
                   DAP_PYTHON=sys.executable, DAP_RECORDER=str(Path(__file__).resolve()),
                   CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=str(launcher))
        artifacts = {}
        with subprocess.Popen(command, stdout=subprocess.PIPE, text=True, env=env) as cargo:
            for line in cargo.stdout:
                try:
                    row = json.loads(line)
                except ValueError:
                    print(line, end="", flush=True)
                    continue
                if not isinstance(row, dict) or row.get("reason") != "compiler-artifact":
                    continue
                if row.get("package_id") != package_id or row["target"]["kind"] != ["test"]:
                    continue
                name = row["target"]["name"]
                if name in artifacts or not row["executable"] or not row["profile"]["test"]:
                    raise ValueError("duplicate or malformed Cargo test executable")
                artifacts[name] = str(Path(row["executable"]).resolve(strict=True))
            status = cargo.wait()
        if status:
            raise subprocess.CalledProcessError(status, command)
        require_runtime(targets, artifacts, witness_dir)
    print(json.dumps({"package": "perl-dap", "features": features, "executed": targets}, sort_keys=True))


FIELD_NOTE = b"docs/writeups/2026-06-slow-stochastic-compiler-field-notes.md"
REPOSITORY = "EffortlessMetrics/perl-lsp-swarm"


def only_protected_field_note(base, head, event):
    """Discount one regular prose edit only for a group directly on live protected main."""
    repo = event.get("repository")
    if (not isinstance(repo, dict) or repo.get("id") != 1244101844 or repo.get("full_name") != REPOSITORY
            or os.environ.get("GITHUB_REPOSITORY") != REPOSITORY
            or os.environ.get("DAP_PROTECTED_MAIN_SHA") != base):
        return False
    try:
        change = subprocess.check_output(["git", "diff-tree", "-r", "--no-commit-id", "--no-renames",
                                          "--ignore-submodules=none", "--raw", "--no-abbrev", "-z",
                                          base, head, "--"])
        # A rename, deletion, new/changed mode, submodule or second path cannot match.
        row = re.fullmatch(rb":100644 100644 ([0-9a-f]{40}) ([0-9a-f]{40}) M\x00"
                           + re.escape(FIELD_NOTE) + rb"\x00", change)
        if row is None:
            return False
        for blob in row.groups():
            if int(subprocess.check_output(["git", "cat-file", "-s", blob])) > 1024 * 1024:
                return False
            contents = subprocess.check_output(["git", "cat-file", "blob", blob]).decode("utf-8")
            if not contents or any(not char.isprintable() and char not in "\n\r\t" for char in contents):
                return False
        tracking = subprocess.check_output(["git", "rev-parse", "--verify", "refs/remotes/origin/main"],
                                           text=True).strip()
        return tracking == base
    except (OSError, ValueError, subprocess.SubprocessError):
        return False


def main(mode):
    # -I excludes the script directory. Import only the helper from the
    # checkout that the native-group preflight subsequently verifies.
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    from required_merge_group_suites import require_clean_checkout, runner_selection, subject
    base, head, run, attempt = subject()
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    group = event["merge_group"]
    ref = os.environ["GITHUB_REF"]
    if (group.get("base_ref") != "refs/heads/main" or group.get("head_ref") != ref
            or not ref.startswith("refs/heads/gh-readonly-queue/main/")):
        raise ValueError("expected the native protected-main queue ref")
    if event.get("action") != "checks_requested":
        raise ValueError("expected native merge_group checks_requested")
    require_clean_checkout(head)
    identity = f"{base}:{head}:{run}:{attempt}"
    if mode == "--select":
        selected, reason = runner_selection(base, head, "perl-dap")
        if selected and only_protected_field_note(base, head, event):
            selected, reason = False, "only the protected-main field note changed"
        print(f"perl-dap selected={selected}: {reason}")
    else:
        if os.environ.get("DAP_SELECTION_SUBJECT") != identity:
            raise ValueError("missing or stale native group DAP selection")
        execute(Path.cwd().resolve())
    require_clean_checkout(head)
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        if mode == "--select":
            print(f"selected={str(selected).lower()}", file=output)
        print(f"subject={identity}", file=output)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--record"] and len(sys.argv) >= 3:
        sys.exit(record_harness(sys.argv[2:]))
    if sys.argv[1:] not in (["--select"], ["--execute"]):
        raise SystemExit("unexpected arguments")
    main(sys.argv[1])
