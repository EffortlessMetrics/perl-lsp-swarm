"""One native Actions verdict for PR admission or selected merge-group proof."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import tomllib

import yaml

import native_receipts
from native_policy import reviewed_checks, run_control
from native_trusted import evaluate as trusted_checks

WORKFLOW = ".github/workflows/native-queue.yml"
PHASE = {"pull_request": "admission", "merge_group": "qualification"}
ADMISSION = ["configuration", "conflicts", "formatting"]
STEPS = ["source", "subject", "rust", "admission", "just", "qualification"]
MERGE_RECEIPT = Path("target/receipts/required-merge-surface.json")


def require(condition, message):
    if not condition:
        raise ValueError("NOT_PROVEN: " + message)


def unique(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs), "duplicate evidence field")
    return result


def read(path):
    return json.loads(path.read_bytes(), object_pairs_hook=unique)


def save(path, data):
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(data, indent=2, sort_keys=True, allow_nan=False) + "\n")
    temporary.replace(path)


def digest(data):
    return hashlib.sha256(json.dumps(data, sort_keys=True, allow_nan=False).encode()).hexdigest()


def git(*args):
    return subprocess.check_output(["git", *args])


def plan(subject):
    phase = PHASE[os.environ["GITHUB_EVENT_NAME"]]
    base, head = subject["base"], subject["head"]
    require(subject["phase"] == phase and subject["members"], "phase or membership")
    if phase == "qualification":
        require(subject["queue_eligible"] is True, "ineligible group")
        require(os.environ["GITHUB_RUN_ATTEMPT"] == "1", "fresh queue event required after failure")
    require(head == os.environ["GITHUB_SHA"], "wrong event commit")
    require(all(re.fullmatch("[0-9a-f]{40}", sha) for sha in (base, head)), "invalid SHA")
    require(git("rev-parse", "HEAD").decode().strip() == head, "wrong checkout")
    require(git("rev-parse", "HEAD^{tree}").decode().strip() == subject["tree"], "wrong tree")
    # A rename includes both paths. Do not split embedded newlines or quote Git names.
    names = git("diff", "--no-renames", "--name-only", "-z", base, head, "--")
    require(names.endswith(b"\0"), "empty or truncated change inventory")
    paths = names[:-1].decode("utf-8").split("\0")
    selected = reviewed_checks(paths, base) if phase == "qualification" else []
    checks = ADMISSION + selected
    require(len(set(checks)) == len(checks), "duplicate obligation")
    return {
        "schema": "native-queue.v1",
        "subject": subject,
        "paths": paths,
        "repo": os.environ["GITHUB_REPOSITORY"],
        "run_id": os.environ["GITHUB_RUN_ID"],
        "run_attempt": os.environ["GITHUB_RUN_ATTEMPT"],
        "workflow": WORKFLOW,
        "policy": git("rev-parse", f"{head}:{WORKFLOW}").decode().strip(),
        "obligations": checks,
    }


# These small scripts are the only shell entry points of the required producer.
# A suffix check would allow an early exit, redirection or conditional bypass.
SCRIPTS = {
    "subject": """set -euo pipefail
evidence="$(mktemp -d "$RUNNER_TEMP/qualification.XXXXXXXX")"
echo "EVIDENCE=$evidence" >> "$GITHUB_ENV"
/usr/bin/python3 -IB scripts/ci/queue_subject.py > "$evidence/subject.json"
/usr/bin/python3 -B scripts/ci/native_queue.py plan "$evidence"
""",
    "admission": '/usr/bin/python3 -B scripts/ci/native_queue.py admission "$EVIDENCE"',
    "qualification": """set -euo pipefail
export QUEUE_PRODUCT_ROOT
QUEUE_PRODUCT_ROOT="$(mktemp -d "$RUNNER_TEMP/product.XXXXXXXX")"
export CARGO_TARGET_DIR="$QUEUE_PRODUCT_ROOT/target"
export CARGO_BUILD_BUILD_DIR="$QUEUE_PRODUCT_ROOT/build"
/usr/bin/python3 -B scripts/ci/native_queue.py qualification "$EVIDENCE"
""",
    "final": """set -euo pipefail
test -n "${EVIDENCE:-}"
/usr/bin/python3 -IB scripts/ci/queue_subject.py > "$EVIDENCE/current.json"
/usr/bin/python3 -B scripts/ci/native_queue.py final "$EVIDENCE"
""",
}


def producer(data):
    require("defaults" not in data, "producer shell override")
    events = data.get("on", data.get(True))
    require(set(events) == set(PHASE), "wrong producer events")
    require(events["merge_group"] == {"types": ["checks_requested"]}, "conditional group")
    pr = events["pull_request"]
    require(set(pr) == {"branches", "types"} and pr["branches"] == ["main"], "partial PR route")
    from queue_subject import PR_ACTIONS

    require(set(pr["types"]) == PR_ACTIONS, "missing admission event")
    require(set(data["jobs"]) == {"result"}, "additional workers")
    result = data["jobs"]["result"]
    require(
        result["name"] == "Perl LSP CI Result"
        and result["runs-on"] == "ubuntu-24.04"
        and not {"if", "continue-on-error", "strategy", "needs", "defaults"} & result.keys(),
        "conditional or ambiguous producer",
    )
    actual = [s.get("id") for s in result["steps"]]
    require(actual == [*STEPS, "final", None], "unexpected worker steps or order")
    for step in result["steps"]:
        name = step.get("id")
        condition = {
            "rust": "github.event_name == 'merge_group'",
            "just": "github.event_name == 'merge_group'",
            "qualification": "github.event_name == 'merge_group'",
            "final": "always()",
            None: "always() && env.EVIDENCE != ''",
        }.get(name)
        require("continue-on-error" not in step and step.get("if") == condition, "conditional proof")
        if "uses" in step:
            require(re.fullmatch(r"[\w./-]+@[a-f0-9]{40}", step["uses"]), "unpinned action")
        if name in SCRIPTS:
            require(
                "shell" not in step and "working-directory" not in step and step.get("run") == SCRIPTS[name],
                "missing direct producer",
            )
        else:
            require("uses" in step and "run" not in step, "invalid action step")


def configuration(paths):
    for name in paths:
        if not name.startswith((".github/", ".ci/", "policy/")):
            continue
        path = Path(name)
        if not path.exists() and not path.is_symlink():
            continue  # Deletions still participate in the group policy and product selectors.
        require(
            path.is_file() and not path.is_symlink() and path.resolve().is_relative_to(Path.cwd()),
            "unsafe configuration path",
        )
        if name.endswith(".toml"):
            tomllib.loads(path.read_text())
        elif name.endswith((".yml", ".yaml")):
            list(yaml.safe_load_all(path.read_bytes()))
        elif name.endswith(".json"):
            read(path)
    producers = []
    for workflow in Path(".github/workflows").iterdir():
        if workflow.suffix not in (".yaml", ".yml"):
            continue
        data = yaml.safe_load(workflow.read_bytes())
        if workflow.as_posix() == WORKFLOW:
            producer(data)
        for job_id, job in data["jobs"].items():
            if job.get("name", job_id) == "Perl LSP CI Result":
                producers.append((workflow.as_posix(), job_id))
    require(producers == [(WORKFLOW, "result")], "missing or ambiguous Result producer")


def formatting(subject, output):
    receipt = output / "formatter.json"
    producer = "scripts/ci/rustfmt_check.py"

    # The PR runner image supplies stable Cargo and rustfmt. No proxy may
    # install the repository compiler just to enumerate or format packages.
    admission = subject["phase"] == "admission"
    env = dict(os.environ, RUSTUP_AUTO_INSTALL="0", CARGO_NET_OFFLINE="true")
    if admission:
        installed = subprocess.check_output(["rustup", "toolchain", "list"], text=True, env=env)
        pin = "1.100.0"
        pinned = any(line.startswith(pin + "-") for line in installed.splitlines())
        env["RUSTUP_TOOLCHAIN"] = pin if pinned else "stable"

    def tool(name):
        return subprocess.check_output(["rustup", "which", name], text=True, env=env).strip()

    cargo = tool("cargo")
    env["PATH"] = os.pathsep.join((str(Path(cargo).parent), env["PATH"]))

    args = [
        "--root",
        ".",
        "--receipt",
        receipt,
        "--candidate-sha",
        subject["head"],
        "--candidate-tree-sha",
        subject["tree"],
        "--cargo",
        cargo,
        "--rustfmt",
        tool("rustfmt"),
        *(["--formatter-only"] if admission else ["--rustc", tool("rustc")]),
    ]
    try:
        subprocess.run([sys.executable, producer, *args], check=True, env=env, stdout=subprocess.DEVNULL)
    except subprocess.CalledProcessError:
        if receipt.is_file():
            failure = read(receipt)
            for key in ("instrument_failures", "findings"):
                for item in failure.get(key, [])[:10]:
                    print(f"  | {json.dumps(item)[:1000]}", file=sys.stderr)
        raise
    subprocess.run(
        [sys.executable, "scripts/ci/verify_rustfmt_receipt.py", "--producer", producer, *args], check=True, env=env
    )


def missing_ux_history():
    # These exact proof commits from #16952 and #17042 predate squash.
    # Neither the untrusted ledger nor a mutable PR ref selects a fetch.
    commits = ("35148aedd111bda2d918f91c637fb24353ff541a", "42cd94189150bfe082b692627bb19232a38d31db")
    source = "crates/perl-lsp-ux-tests/tests/ux_scenario_14_inc_conformance.rs"
    return [
        sha for sha in commits
        if subprocess.run(["git", "cat-file", "-e", f"{sha}:{source}"], stderr=subprocess.DEVNULL).returncode
    ]


def provision_ux_history():
    """Restore only missing Git objects. The selected Rust test verifies each recorded blob."""
    require(git("rev-parse", "--is-shallow-repository").strip() == b"false", "shallow UX evidence")
    missing = missing_ux_history()
    if not missing:
        return
    subprocess.run(
        [
            "git", "-c", "credential.helper=", "fetch", "--no-tags", "--no-write-fetch-head",
            "--no-recurse-submodules", "--no-auto-maintenance",
            "https://github.com/EffortlessMetrics/perl-lsp-swarm.git", *missing,
        ],
        env={
            "PATH": os.environ["PATH"],
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        },
        check=True,
        timeout=60,
    )
    require(not missing_ux_history(), "missing UX verification objects")


def provision_tools(preview):
    """Supply external inputs only to the selected Linux fixtures."""
    suites = {
        (row.get("package"), suite["name"])
        for row in preview["plan"]["obligations"]
        for suite in row.get("suites", [])
    }
    if ("perl-lsp-ux-tests", "quarantine_registry_contract") in suites:
        provision_ux_history()
    if ("xtask", "changelog_advisory_render") not in suites:
        return
    owner = ".github/workflows/changelog-advisory.yml"
    pin = yaml.safe_load(Path(owner).read_bytes())["env"]
    version, expected = pin["CHANGIE_VERSION"], pin["CHANGIE_LINUX_AMD64_SHA256"]
    require(
        re.fullmatch(r"\d+\.\d+\.\d+", version) and re.fullmatch("[0-9a-f]{64}", expected),
        "malformed changelog tool identity",
    )
    name = f"changie_{version}_linux_amd64.tar.gz"
    archive = Path(os.environ["QUEUE_PRODUCT_ROOT"]) / name
    url = f"https://github.com/miniscruff/changie/releases/download/v{version}/{name}"
    subprocess.run(
        [
            "curl",
            "--fail",
            "--location",
            "--proto",
            "=https",
            "--retry",
            "2",
            "--max-time",
            "60",
            "--output",
            archive,
            url,
        ],
        check=True,
    )
    require(hashlib.sha256(archive.read_bytes()).hexdigest() == expected, "wrong changelog archive")
    os.environ["CHANGIE_ARCHIVE"] = str(archive)


def product(packet, output, *, planning):
    subject = packet["subject"]
    preview = output / "product-plan.json"
    receipt = output / "product-run.json"
    args = ["--base", subject["base"], "--head", subject["head"]]
    surface = "merge-surface" in packet["obligations"]
    if planning:
        if surface:
            args.append("--expect-surface")
        subprocess.run(
            [sys.executable, "scripts/ci/queue_product.py", "plan", *args, "--receipt", preview], check=True
        )
        return
    if surface:
        args.extend(["--merge-surface", MERGE_RECEIPT])
    provision_tools(read(preview))
    for mode in ("run", "verify"):
        subprocess.run(
            [
                sys.executable,
                "scripts/ci/queue_product.py",
                mode,
                *args,
                "--expected-plan",
                preview,
                "--receipt",
                receipt,
            ],
            check=True,
        )
    validate_product(packet, read(preview), read(receipt))


def validate_product(packet, preview, outcome):
    from queue_product import validate, validate_selection

    identity = {k: packet["subject"][k] for k in ("base", "head", "tree")}
    identity.update({k: packet[k] for k in ("run_id", "run_attempt")})
    validate_selection(preview, identity, outcome["plan"])
    ids = [row["id"] for row in preview["plan"]["obligations"]]
    require(len(ids) == len(set(ids)), "duplicate planned product obligations")
    validate(outcome, identity, preview["plan"])


def validate_editors(packet, product, output):
    """Bind the final verdict to the original server bytes and each selected receipt."""
    from native_editors import JOURNEYS, selected, validate_vim

    for check in selected(packet["paths"]):
        record = read(output / f"{check}.json")
        (server,) = [r for r in product["results"] if r["id"] == "build:perllsp"]
        require(
            check in packet["obligations"]
            and record["subject"] == product["subject"]
            and record["perllsp_sha256"] == server["sha256"],
            "unbound editor result",
        )
        if check == "vim-host":
            required = {
                f"vim-{j}-{v}": (j, v) for j, negatives in JOURNEYS.items() for v in ("canonical", *negatives)
            }
            require(set(record["journeys"]) == required.keys(), "incomplete host journeys")
            for name, (journey, variant) in required.items():
                item = read(output / (name + ".json"))
                validate_vim(item, journey, variant, packet["subject"]["head"], server["sha256"])
                require(item["result"] == record["journeys"][name]["result"], "inconsistent host receipt")
        else:
            node = record["node_helpers"]
            require(
                node["passed"] > 0
                and node["total"] == node["passed"] + len(node["skipped"])
                and record["passed_cases"] >= record["passed_suites"] > 0
                and record["grammar_fixtures"]
                and re.fullmatch(r"[a-f0-9]{64}", record["jest_sha256"]),
                "incomplete extension results",
            )


def execute(check, packet, output, token):
    subject = packet["subject"]
    if check == "configuration":
        configuration(packet["paths"])
    elif check == "conflicts":
        found = subprocess.run(["git", "grep", "-lE", r"^(<{7} |>{7} |={7}$)", subject["head"], "--"])
        require(found.returncode == 1, "conflict markers found or scan failed")
    elif check == "formatting":
        formatting(subject, output)
    elif check == "trusted-policy":
        trusted_checks(subject, output, token, packet["paths"])
    elif check in ("product-plan", "product"):
        product(packet, output, planning=check == "product-plan")
    else:
        run_control(check, packet, output)


def perform(phase, packet, output):
    token = os.environ.pop("GH_TOKEN", "")
    selected = ADMISSION if phase == "admission" else packet["obligations"][len(ADMISSION) :]
    require(selected, "phase without selected proof")
    results = [{"id": name, "status": "unattempted"} for name in selected]
    record = {"plan_sha256": digest(packet), "phase": phase, "results": results}
    for row in results:
        name = row["id"]
        print(f"::group::{name}", flush=True)
        start = time.monotonic()
        row["status"] = "failed"
        try:
            execute(name, packet, output, token)
            row["reports"] = native_receipts.reports(name, packet, output)
            row["status"] = "passed"
        finally:
            row["seconds"] = round(time.monotonic() - start, 3)
            save(output / f"{phase}.json", record)
            print("::endgroup::", flush=True)


def verify(packet, current, steps, evidence):
    require(packet["subject"] == current, "current membership or eligibility changed")
    group = current["phase"] == "qualification"
    require(not group or packet["run_attempt"] == "1", "cannot certify replayed qualification")
    for name in STEPS:
        required = group or name not in ("qualification", "just", "rust")
        expected = "success" if required else "skipped"
        require(
            steps[name].get("outcome") == steps[name].get("conclusion") == expected,
            f"wrong {name} step outcome or conclusion",
        )
    phases = ["admission", "qualification"] if group else ["admission"]
    require([e["phase"] for e in evidence] == phases, "phase evidence differs")
    for item in evidence:
        require(item["plan_sha256"] == digest(packet), "wrong subject, plan or attempt")
        expected = ADMISSION if item["phase"] == "admission" else packet["obligations"][len(ADMISSION) :]
        require(expected and [r["id"] for r in item["results"]] == expected, "missing or substituted checks")
        require(all(r["status"] == "passed" for r in item["results"]), "incomplete checks")


def check_retained(packet, steps, evidence, output):
    subject = packet["subject"]
    require(
        os.environ["GITHUB_JOB"] == "result"
        and os.environ["GITHUB_WORKFLOW_REF"] == f"{packet['repo']}/{WORKFLOW}@{os.environ['GITHUB_REF']}"
        and os.environ["GITHUB_WORKFLOW_SHA"] == steps["source"]["outputs"]["commit"] == subject["head"],
        "wrong workflow, job or checkout",
    )
    expected = {"subject": ("subject", "plan"), **{e["phase"]: (e["phase"],) for e in evidence}}
    digests = {}
    for name, reports in expected.items():
        for stem in reports:
            digests[f"{stem}.json"] = steps[name]["outputs"][stem + "_sha256"]
            require(
                digests[f"{stem}.json"] == native_receipts.digest(output / f"{stem}.json"),
                f"missing or changed {stem} step evidence",
            )
    for item in evidence:
        for row in item["results"]:
            require(
                row["reports"] == native_receipts.reports(row["id"], packet, output),
                f"changed {row['id']} evidence",
            )
    return digests


def publish(path, output, *stems):
    # Native step outputs survive a rewrite of the files in RUNNER_TEMP.
    with open(path, "a", encoding="utf-8") as stream:
        for stem in stems:
            print(f"{stem}_sha256={native_receipts.digest(output / (stem + '.json'))}", file=stream)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["plan", "admission", "qualification", "final"])
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    output = args.output.resolve()
    step_file = os.environ.pop("GITHUB_OUTPUT", None)
    packet = plan(read(output / "subject.json"))
    if args.action == "plan":
        save(output / "plan.json", packet)
        publish(step_file, output, "subject", "plan")
        print(
            f"{packet['subject']['phase']} on {packet['subject']['head']} "
            f"({len(packet['paths'])} changed paths): {', '.join(packet['obligations'])}"
        )
        return
    require(packet == read(output / "plan.json"), "selection drift")
    if args.action != "final":
        perform(args.action, packet, output)
        publish(step_file, output, args.action)
        return
    phase = packet["subject"]["phase"]
    steps = json.loads(os.environ["STEP_OUTCOMES"], object_pairs_hook=unique)
    evidence = [read(output / "admission.json")]
    if phase == "qualification":
        evidence.append(read(output / "qualification.json"))
    verify(packet, read(output / "current.json"), steps, evidence)
    step_sha256 = check_retained(packet, steps, evidence, output)
    if phase == "qualification":
        product_report = read(output / "product-run.json")
        validate_product(packet, read(output / "product-plan.json"), product_report)
        validate_editors(packet, product_report, output)
        if "merge-surface" in packet["obligations"]:
            import native_surface

            native_surface.validate(native_surface.SCRIPT.read_text(), read(output / "merge-suites.json"))
    subprocess.run(["git", "diff", "--quiet", "HEAD", "--"], check=True)
    save(
        output / "result.json",
        {
            "phase": phase,
            "plan_sha256": digest(packet),
            "step_sha256": step_sha256,
            "status": "passed",
            "subject": packet["subject"],
        },
    )
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
        print(
            f"### {phase.title()} passed\n\nCommit {packet['subject']['head']} "
            f"from {packet['subject']['base']}, tree {packet['subject']['tree']}.\n",
            file=summary,
        )
        if phase == "admission":
            print("Product tests run only in the native merge queue.\n", file=summary)
        for item in evidence:
            for row in item["results"]:
                print(f"- {row['id']} passed in {row['seconds']}s", file=summary)


if __name__ == "__main__":
    main()
