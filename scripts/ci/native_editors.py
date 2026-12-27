"""Affected Linux editor checks for the native group, reusing its prepared products."""

from concurrent.futures import ThreadPoolExecutor, as_completed
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import tomllib

import yaml


EXTENSION = Path("vscode-extension")
SETUP = Path(".github/actions/setup-vscode-toolchain/action.yml")
VIM_MANIFEST = Path(".ci/editor-clients/vim-vim-lsp-subject.v1.json")
VIM_REMOTE = "https://github.com/prabirshrestha/vim-lsp.git"


def selected(paths):
    if __package__:
        from .queue_product_inputs import requires_extension, requires_vim
    else:
        from queue_product_inputs import requires_extension, requires_vim

    checks = ["vim-host"] if requires_vim(paths) else []
    if requires_extension(paths):
        checks.append("extension-tests")
    return checks


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def require(ok, message):
    if not ok:
        raise ValueError(message)


def prepared(packet, product, root, names):
    identity = {k: packet["subject"][k] for k in ("base", "head", "tree")}
    identity.update({k: packet[k] for k in ("run_id", "run_attempt")})
    require(
        product["schema"] == "queue-product.v1"
        and product["subject"] == identity
        and product["status"] == "passed",
        "editor product subject or attempt mismatch",
    )
    binaries = {}
    for name in names:
        key = "build:" + name
        (row,) = [r for r in product["plan"]["obligations"] if r["id"] == key]
        (proof,) = [r for r in product["results"] if r["id"] == key]
        path = root / "products" / name
        require(
            row["kind"] == "product"
            and row["package"] == name
            and row["profile"] == proof["profile"] == "dev"
            and row["features"] == proof["features"]
            and proof["status"] == "passed"
            and path.resolve() == path
            and path.is_file()
            and os.access(path, os.X_OK)
            and sha256(path) == proof["sha256"],
            f"missing or changed prepared {name}",
        )
        binaries[name] = path
    return binaries


# Keep the manual host workflow's canonical observations and typed controls.
# The xtask checks the specific failure reason before returning success.
JOURNEYS = {
    "host-lifecycle": (),
    "bootstrap-diagnostics": ("defect_absent", "wrong_root_decoy"),
    "freshness-generations": ("wrong_root_decoy", "live_reload_claimed", "ambient_path_only"),
    "recovery-generations": ("wrong_root_decoy", "auto_recovery_claimed", "replay_skipped_claimed"),
    "host-reopen-lifecycle": ("server_restart_relabel",),
    "save-format": ("manual_comparator_only", "duplicate_owner", "wrong_root_decoy"),
}
CELLS = {
    "host-lifecycle": "host_started client_loaded registration_selected fixture_opened server_initialized "
    "buffer_enabled initialize_observed root_selected diagnostics_observed shutdown_started "
    "shutdown_completed process_boundary",
    "bootstrap-diagnostics": "core.bootstrap core.root core.diagnostics currentness.post_edit lifecycle.baseline_cleanup",
    "freshness-generations": "freshness.route freshness.external_source freshness.project_config "
    "freshness.client_settings freshness.stale_generation_rejected freshness.provider_ownership",
    "recovery-generations": "recovery.explicit_restart recovery.initialized_new_generation "
    "recovery.document_replay recovery.current_result recovery.old_generation_rejected "
    "recovery.retry_or_manual_disposition recovery.shutdown_cleanup recovery.unexpected_exit",
    "host-reopen-lifecycle": "lifecycle.buffer_reopen lifecycle.host_reopen lifecycle.cancellation "
    "lifecycle.late_result_rejected lifecycle.repeated_sessions lifecycle.normal_cleanup "
    "lifecycle.failure_cleanup lifecycle.workspace_or_session_reopen",
    "save-format": "save.route save.invocation_cardinality save.format_applied save.format_no_change "
    "save.disabled_or_refused save.failure save.stale_result_rejected",
}


def validate_vim(receipt, journey, variant, head, digest):
    require(
        receipt["schema_version"] == "editor_client_compat.v1"
        and receipt["candidate_sha"] == receipt["server"]["build_revision"] == head
        and receipt["server"]["artifact_sha256"] == "sha256:" + digest,
        "foreign Vim observation",
    )
    if variant != "canonical":
        require(receipt["result"] == "fail", f"Vim accepted {journey}/{variant}")
        return
    expected = "partial" if journey == "recovery-generations" else "pass"
    require(receipt["result"] == expected and receipt["process_cleanup"] == "pass", journey)
    prefix = "" if journey == "host-lifecycle" else "vim.vim_lsp."
    for name in CELLS[journey].split():
        (cell,) = [c for c in receipt["journey"] if c["id"] == prefix + name]
        expected = {
            "recovery.unexpected_exit": "partial",
            "lifecycle.workspace_or_session_reopen": "unsupported",
        }.get(name, "pass")
        require(cell["result"] == expected, f"wrong Vim observation for {name}")
        if name == "save.failure":
            require(cell["limitation"].startswith("observed_disposition=fail"), "save disposition lost")


def promoted(generated, pin):
    policy = tomllib.loads(Path("policy/lsp-client-support.toml").read_text(encoding="utf-8"))
    (client,) = [c for c in policy["client"] if c["id"] == "vim"]
    (path,) = [e["path"] for e in client["evidence"] if e["kind"] == "actual_client"]
    receipt = json.loads(Path(path).read_bytes())
    artifact = receipt["artifact"]
    require(
        receipt["schema"] == "lsp-client-execution-receipt.v1"
        and receipt["client_id"] == "vim"
        and pin in receipt["client_version"]
        and generated.stat().st_size == artifact["size_bytes"] > 0
        and sha256(generated) == artifact["sha256"] == sha256(Path(artifact["path"])),
        "promoted Vim snapshot no longer matches live capabilities",
    )


def vim(packet, output, work, env):
    product = json.loads((output / "product-run.json").read_bytes())
    root = Path(env["QUEUE_PRODUCT_ROOT"])
    binaries = prepared(packet, product, root, ("xtask", "perllsp"))
    digest = sha256(binaries["perllsp"])
    host = shutil.which("vim", path=env["PATH"])
    require(host, "missing Vim")
    subprocess.run(
        [
            host,
            "-Nu",
            "NONE",
            "-n",
            "-i",
            "NONE",
            "-es",
            '+if !has("channel") || !has("job") || !has("timers") | cquit 5 | endif',
            "+qa!",
        ],
        check=True,
        env=env,
        timeout=15,
    )
    pin = json.loads(VIM_MANIFEST.read_bytes())["upstream"]["selected_commit"]
    require(re.fullmatch("[a-f0-9]{40}", pin), "invalid vim-lsp pin")
    plugin = work / "vim-lsp"
    for args in (
        ["init", "--quiet", plugin],
        ["-C", plugin, "fetch", "--quiet", "--depth=1", VIM_REMOTE, pin],
        ["-C", plugin, "checkout", "--quiet", "--detach", pin],
    ):
        subprocess.run(["git", *args], env=env, timeout=90, check=True)
    decoy = work / "perllsp"
    decoy.write_text("#!/bin/sh\nexit 42\n")
    decoy.chmod(0o500)
    env = dict(env, PATH=f"{work}:{env['PATH']}")

    def observe(journey, variant):
        name = f"vim-{journey}-{variant}"
        print(name, flush=True)
        start = time.monotonic()
        # The Linux process ledger identifies the candidate by absolute path.
        # Give each private host a distinct path to exactly the worker's inode.
        candidate = work / (name + "-bin") / "perllsp"
        candidate.parent.mkdir()
        candidate.hardlink_to(binaries["perllsp"])
        directory = work / name
        timeout = (
            600
            if variant == "canonical"
            and journey in {"freshness-generations", "recovery-generations", "save-format"}
            else 420
        )
        subprocess.run(
            [
                binaries["xtask"],
                "editor-compat",
                "vim",
                "run",
                "--worktree-root",
                Path.cwd(),
                "--subject",
                "pinned_vim_lsp_upstream",
                "--journey",
                journey,
                "--fixture-variant",
                variant,
                "--vim",
                host,
                "--vim-lsp-dir",
                plugin,
                "--candidate",
                candidate,
                "--out",
                directory,
                "--timeout-ms",
                str(timeout * 1000),
            ],
            env=env,
            timeout=timeout + 30,
            check=True,
        )
        raw = (directory / "receipt.json").read_bytes()
        (output / (name + ".json")).write_bytes(raw)
        receipt = json.loads(raw)
        validate_vim(receipt, journey, variant, packet["subject"]["head"], digest)
        if variant == "canonical":
            base = directory / "host-1" if journey == "host-reopen-lifecycle" else directory
            logs = base / "hermetic/raw"
            require((logs / "vim-lsp-client.log").stat().st_size > 0, "missing Vim log")
            if journey == "host-lifecycle":
                promoted(logs / "initialize.json", pin)
        return name, {"result": receipt["result"], "elapsed_seconds": round(time.monotonic() - start, 3)}

    # Some negative controls require a full 90-second quiet interval. Overlap
    # independent hosts while preserving the driver barriers and deadlines.
    with ThreadPoolExecutor(max_workers=min(3, len(os.sched_getaffinity(0)))) as pool:
        tasks = [
            pool.submit(observe, j, v)
            for j, negatives in JOURNEYS.items()
            for v in ("canonical", *negatives)
        ]
        try:
            observations = dict(task.result() for task in as_completed(tasks))
        finally:
            for task in tasks:
                task.cancel()
    status = subprocess.run(["pgrep", "-f", r"[p]erllsp([[:space:]]|$)"], env=env, timeout=10)
    require(status.returncode == 1, "surviving server or process inspection failed")
    prepared(packet, product, root, ("xtask", "perllsp"))
    summary = {
        "subject": product["subject"],
        "vim_lsp": pin,
        "perllsp_sha256": digest,
        "journeys": observations,
    }
    (output / "vim-host.json").write_text(json.dumps(summary, sort_keys=True, indent=2) + "\n")


def validate_jest(data, extension):
    # Jest consumes the compiled unit suites. Published and integration tests
    # are separate Mocha host journeys excluded by tsconfig.test.json.
    root = extension / "src/test"
    expected = {
        (extension / "out-test/test" / path.relative_to(root)).with_suffix(".js").resolve()
        for path in root.rglob("*.test.ts")
        if path.relative_to(root).parts[0] not in {"published", "integration"}
    }
    suites = data["testResults"]
    require(
        data["success"] is True
        and {Path(s["name"]) for s in suites} == expected
        and data["numPassedTestSuites"] == data["numTotalTestSuites"] == len(suites) == len(expected) > 0
        and all(s["status"] == "passed" and s["assertionResults"] for s in suites)
        and data["numPassedTests"]
        == data["numTotalTests"]
        == sum(len(s["assertionResults"]) for s in suites)
        > 0
        and all(case["status"] == "passed" for s in suites for case in s["assertionResults"]),
        "empty or incomplete Jest proof",
    )


def node_results(log):
    # Node's test runner precedes Jest in test:ci. Report the two Windows-only
    # checks and the opt-in watcher smoke separately from the executed cases.
    counts = {k: int(n) for k, n in re.findall(r"^ℹ (\w+) (\d+)$", log, re.M)}
    skipped = re.findall(r"^﹣ (.+) \([^)]+\) # SKIP$", log, re.M)
    allowed = {
        "the real Windows CLI exits after reporting a leader-exit cleanup boundary",
        "classifies Test Explorer exits from the synthesized child identity, not ambient parent identity",
        "bounded real-loop smoke: real watchers reach readiness and the owned stop leaves no tree",
    }
    require(
        counts.get("pass", 0) > 0
        and counts["skipped"] == len(skipped) == len(set(skipped))
        and set(skipped) <= allowed
        and counts["tests"] == counts["pass"] + len(skipped)
        and counts["fail"] == counts["cancelled"] == counts["todo"] == 0,
        "missing or incomplete Node helper proof",
    )
    return {"passed": counts["pass"], "total": counts["tests"], "skipped": skipped}


def extension(packet, output, work, env):
    product = json.loads((output / "product-run.json").read_bytes())
    root = Path(env["QUEUE_PRODUCT_ROOT"])
    server = prepared(packet, product, root, ("perllsp",))["perllsp"]
    # Use the composite's pins without installing anything globally on the runner.
    steps = yaml.safe_load(SETUP.read_bytes())["runs"]["steps"]
    (node,) = [step["with"]["node-version"] for step in steps if "node-version" in step.get("with", {})]
    npm = json.loads((EXTENSION / "package.json").read_bytes())["packageManager"]
    require(
        re.fullmatch(r"\d+\.\d+\.\d+", node)
        and re.fullmatch(r"npm@\d+\.\d+\.\d+", npm)
        and any(s.get("run") == "npm install --global " + npm for s in steps),
        "extension toolchain pin mismatch",
    )
    subprocess.run(
        [
            "npm",
            "install",
            "--prefix",
            work,
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--no-package-lock",
            "node-linux-x64@" + node,
            npm,
        ],
        env=env,
        cwd=work,
        timeout=180,
        check=True,
    )
    tools = work / "node_modules/.bin"
    env = dict(
        env, PATH=f"{tools}:{env['PATH']}", CI="true", NO_COLOR="1", PERL_LSP_SMOKE_SERVER_PATH=str(server)
    )
    env.pop("FORCE_COLOR", None)
    for tool, version in (("node", "v" + node), ("npm", npm.split("@")[1])):
        actual = subprocess.check_output([tools / tool, "--version"], env=env, text=True, timeout=30)
        require(actual.strip() == version, "unexpected " + tool + " version")
    report = work / "jest.json"
    fixtures = sorted((EXTENSION / "test/grammar/fixtures").glob("*.pl"))
    require(
        fixtures and all(f.with_suffix(".pl.snap").is_file() for f in fixtures), "missing grammar fixtures"
    )
    for command in (
        "doctor",
        "ci",
        "lint",
        "fmt:check",
        "typecheck:all",
        "bundle",
        "test:ci",
        "test:grammar",
    ):
        args = ["ci"] if command == "ci" else ["run", command]
        if command == "test:ci":
            args.extend(["--", "--json", "--outputFile", str(report), "--maxWorkers=2"])
        result = subprocess.run(
            [tools / "npm", *args],
            cwd=EXTENSION,
            env=env,
            timeout=600,
            stdout=subprocess.PIPE if command.startswith("test:") else None,
            text=True,
        )
        if result.stdout:
            print(result.stdout, flush=True)
        result.check_returncode()
        if command == "test:ci":
            data = json.loads(report.read_bytes())
            validate_jest(data, EXTENSION)
            helpers = node_results(result.stdout)
        if command == "test:grammar":
            passed = re.findall(r"^✓ (.+) run successfully\.$", result.stdout, re.M)
            require(
                sorted(passed) == [f.relative_to(EXTENSION).as_posix() for f in fixtures],
                "incomplete grammar proof",
            )
    prepared(packet, product, root, ("perllsp",))
    evidence = {
        "node": node,
        "npm": npm,
        "subject": product["subject"],
        "perllsp_sha256": sha256(server),
        "node_helpers": helpers,
        "passed_cases": data["numPassedTests"],
        "passed_suites": data["numPassedTestSuites"],
        "jest_sha256": sha256(report),
        "grammar_fixtures": [f.name for f in fixtures],
    }
    (output / "extension-tests.json").write_text(json.dumps(evidence, indent=2) + "\n")


def run(check, packet, output):
    require(check in selected(packet["paths"]), "unselected editor check")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GH_", "GIT_", "GITHUB_", "ACTIONS_"))}
    with tempfile.TemporaryDirectory(dir=env["QUEUE_PRODUCT_ROOT"]) as scratch:
        if check == "vim-host":
            vim(packet, output, Path(scratch), env)
        elif check == "extension-tests":
            extension(packet, output, Path(scratch), env)
        else:
            raise ValueError("unknown editor check")
