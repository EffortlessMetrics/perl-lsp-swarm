"""Non-product obligations for #9151. Keep command definitions in gate-policy."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

import yaml

import native_editors
import native_public_api
from queue_product_inputs import BUILD, CONTROL, STATUS

POLICY = ".ci/gate-policy.yaml"
SURFACE = (
    "scripts/ci/required-merge-surface.sh",
    "scripts/ci/native_",
    "scripts/ci/queue_",
    ".github/",
    ".ci/",
    "xtask/",
    "justfile",
    "scripts/lib/",
    "scripts/cargo",
    "policy/",
    "hooks/",
    "scripts/release/",
    "crates/perl-release-readiness/",
    "docs/agents/",
    "docs/how-to/",
    "editors/emacs/",
)
ENFORCEMENT_TESTS = (
    "validate_gate_enforcement_contract",
    "gate_enforcement_app_bindings",
    "reconcile_github_enforcement_snapshot",
    "observe_github_enforcement",
    "check_release_required_ci",
    "required_checks_doc_contract",
    "merge_queue_activation_checklist",
    "run_parser_integration",
    "staged_qualification_workflow_cutover",
    "generated_pr_metadata_dispatch",
    "pr_candidate_set_cache_contract",
    "rustfmt_required_workflow",
    "authority_transfer_review",
    "workflow_security_ratchet",
    "detect_required_check_registration",
    "validate_policy_checks_inventory",
    "required_merge_surface",
    "perf_nightly_alert",
    "codecov_test_results_workflows",
    "policy_validators_route_contract",
    "hosted_formatter_producers",
    "qualified_definition_protocol_probe",
)
RIPR_TESTS = (
    "ripr_campaign",
    "governed_ripr_proof",
    "ripr_event_operands",
    "ripr_summary",
    "ripr_liveness",
    "ripr_liveness_pagination_16153",
    "ripr_cache_authority_15055",
)

# These predicates move from unconditional shards to their affected surfaces.
# Missing command owners refuse. Changes to the owner itself select every row.
RULES = (
    (
        (".spec/11301-source-commit-api-and-caller-ledger/", "scripts/ci/check_source_commit_api.py"),
        "source_commit_api_check",
    ),
    (("README", "justfile"), "readme_heading_check"),
    (("docs/adr/",), "adr_link_check"),
    (("docs/agents/ledgers/", "xtask/src/tasks/agent_ledger"), "agent_ledgers_validate"),
    (
        (
            ".github/workflows/",
            "docs/agents/",
            "tests/test_docs_agents_contract_workflows.py",
            "policy/docs-agents-contract-workflows.toml",
            "policy/non-rust-allowlist.toml",
            "scripts/ci/native_policy.py",
        ),
        "docs_agents_contract_workflows",
    ),
    (
        (
            ".changes/",
            "CHANGELOG",
            "scripts/release",
            ".changie",
            "docs/project/RELEASE",
            "RELEASE_HISTORY.md",
            "docs/releases/",
            "scripts/check_release_history.sh",
            "scripts/check_release_tag_provenance.py",
        ),
        "release_history release_history_domain6_rerender",
    ),
    (
        (
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain",
            ".ci/policies/required-checks",
            "xtask/src/tasks/gate_policy",
        ),
        "msrv_authority_sync",
    ),
    (
        ("Cargo.toml", "Cargo.lock", ".ci/public-api-baselines/", "xtask/src/tasks/publish"),
        "publish_closure publish_manifest_check layer_check published_crate_count_pr_fast",
    ),
    ((".ci/public-api-baselines/", "scripts/ci/public_api"), "public_api_baseline_canonical"),
    (
        ("policy/release-trust", "xtask/src/tasks/release_trust", ".github/workflows/release"),
        "release_trust_invariants",
    ),
    (
        ("contracts/compiler/", "xtask/src/bin/compiler-", "docs/compiler/"),
        "compiler_concept_ledger compiler_proof_policy compiler_concept_proof",
    ),
    (
        ("contracts/compiler/", "xtask/src/tasks/compiler_performance", "fixtures/compiler"),
        "compiler_performance_receipt_contract",
    ),
    (
        (
            "contracts/dap/",
            "xtask/src/bin/kubernetes-",
            "schemas/kubernetes_dap_",
            "docs/project/status/kubernetes_dap_workspace_profiles.md",
        ),
        "kubernetes_dap_profiles",
    ),
    (("crates/perl-parser-pest/", "scripts/check-v2-"), "v2_bundle_sync"),
    (
        ("policy/completion-", "crates/perl-lsp-rs-core/src/", "xtask/src/tasks/completion"),
        "completion_candidate_ledger",
    ),
    (
        ("policy/code-action-generation", "crates/perl-lsp-rs-core/src/", "xtask/src/tasks/code_action"),
        "code_action_generation_ledger",
    ),
    (
        ("crates/perl-lsp-rs-core/src/", "xtask/src/tasks/inline_completion"),
        "inline_completion_quality_receipt",
    ),
    (
        ("policy/non-rust-", "docs/policy/NON_RUST_INVENTORY.md", "xtask/src/tasks/file_policy"),
        "non_rust_inventory_check",
    ),
    (
        ("AGENTS.md", ".ci/policies/agent-context", "xtask/src/tasks/check_agent_context"),
        "agent_context_coverage",
    ),
    (("xtask/src/tasks/ci_hygiene", "crates/perl-tdd-support/"), "must_context_check"),
    (
        ("xtask/src/bin/parser-behavior-proof", "crates/perl-parser/src/", "test_corpus/"),
        "parser_behavior_proof",
    ),
    ((".ci/parser-corpus", "test_corpus/", "xtask/src/tasks/parser_corpus"), "parser_corpus_ratchet"),
    (("xtask/src/tasks/cpan_corpus", ".ci/cpan-corpus"), "cpan_corpus_ratchet"),
    (("xtask/src/tasks/corpus_audit",), "parser_audit_closeout"),
    (
        ("crates/perl-lexer/", "crates/perl-parser", "crates/perl-ast/", ".ci/common-corpus"),
        "common_corpus_clean",
    ),
    (("crates/perl-parser/", "crates/perl-lsp-rs/", "rust-toolchain"), "docs_build"),
    (
        (
            "crates/perl-module/",
            "crates/perl-token/",
            "crates/perl-corpus/",
            "crates/perl-evidence-envelope/",
            "xtask/src/",
        ),
        "doctest_enforcement",
    ),
    (
        ("policy/clippy", "clippy.toml", "xtask/src/tasks/check_lint_policy", "Cargo.toml", "rust-toolchain"),
        "lint_policy",
    ),
    (
        (
            "xtask/src/bin/postfix-",
            "contracts/compiler/perl_compiler_concept",
            "docs/project/status/perl_compiler_concept",
            "docs/project/COMPILER_CAPABILITY_STATUS.md",
        ),
        "postfix_capability_closure",
    ),
    (
        ("features.toml", "Cargo.toml", "vscode-extension/package.json", "scripts/check-version-sync"),
        "version_sync",
    ),
    (
        ("crates/", "xtask/src/", "ci/check_unsafe", "policy/unsafe", "ci/regex_static", "ci/serial_test"),
        "unsafe_prod_check serial_test_ratchet regex_static_ratchet",
    ),
)


# Reuse the composite's existing stable IDs and validation. Overlaps with
# release history, version sync and code actions have one gate producer each.
INVENTORY = ".ci/policy-checks-inventory.json"
POLICIES = (
    (("xtask/src/tasks/ci_policy.rs", "xtask/src/tasks/commit_checks.rs"), "check_from_raw"),
    (
        (
            "crates/perl-lsp-rs/",
            "docs/project/status/memory_plateau.md",
            "docs/large-workspaces/RETAINED_STATE_INVENTORY.md",
            ".ci/receipts/registry.toml",
            ".ci/receipts/schemas/memory-plateau.schema.json",
            "xtask/src/tasks/ci_policy.rs",
        ),
        "memory_lifecycle_policy",
    ),
    (
        (
            "crates/perl-lsp",
            "crates/perl-semantic",
            "policy/semantic-",
            "policy/workspace-",
            "xtask/src/tasks/semantic_token_classes",
            "xtask/src/tasks/workspace_symbol_classes",
        ),
        "semantic_token_classes workspace_symbol_classes",
    ),
    (
        (
            "crates/perl-lsp",
            "policy/provider-",
            "xtask/src/tasks/provider_",
            "docs/project/status/provider_confidence_matrix.md",
        ),
        "provider_promotion_ledger provider_confidence_matrix",
    ),
    (
        (
            "vscode-extension/package.json",
            "vscode-extension/README.md",
            "crates/perl-dap/README.md",
            "docs/project/status/dap.md",
            "docs/tutorials/DAP_USER_GUIDE.md",
            "xtask/src/tasks/native_product",
        ),
        "native_product_surface_strict",
    ),
    (("ci/check_missing_docs.sh", ".ci/missing-docs", "crates/"), "missing_docs"),
    (("ci/check_parse_errors.sh", "crates/perl-parser"), "parse_errors"),
    (("features.toml", "scripts/check_features_invariants", "Cargo.toml"), "feature_invariants"),
)
DAP = (
    ".ci/dap/",
    "crates/perl-dap/",
    "scripts/ci/dap_",
    "scripts/tests/test_dap_",
    "policy/dap-",
    "clients/",
    "vscode-extension/src/debug",
)
CONTROL_SOURCES = (
    "scripts/ci/native_",
    "scripts/ci/queue_",
    "scripts/ci/run_parser_integration",
    ".github/workflows/native-queue.yml",
    POLICY,
    INVENTORY,
    ".ci/policies/required-checks.toml",
)


def registry(blob):
    import tomllib

    rows = tomllib.loads(blob.decode())["surface"]
    identities = {(row["id"], row["kind"]) for row in rows}
    if not identities or len(identities) != len(rows):
        raise ValueError("empty or duplicate status registry")
    return identities


def generated_status(base):
    old = registry(subprocess.check_output(["git", "show", f"{base}:{STATUS[0]}"]))
    if not old <= registry(Path(STATUS[0]).read_bytes()):
        raise ValueError("protected generated status contracts were removed")
    run("cargo", "run", "--locked", "-p", "xtask", "--bin", "generated-status-contract", "--", "--check")


def facade_scope(paths, base):
    """Include the old and new public owners and re-exported crate names."""
    prefix = ".ci/public-api-baselines/"
    if any(p.startswith(prefix) for p in paths):
        return True
    if not any(p.startswith("crates/") for p in paths):
        return False
    names = set()
    for ref in (base, "HEAD"):
        manifest = subprocess.check_output(["git", "show", f"{ref}:{prefix}ratchet-crates.txt"], text=True)
        keys = [line.partition("#")[0].strip() for line in manifest.splitlines()]
        owners = [k for k in keys if k]
        if not owners or len(owners) != len(set(owners)):
            raise ValueError("missing or duplicate public API owners")
        names.update(owners)
        result = subprocess.run(
            ["git", "grep", "-hEo", r"perl_[a-z0-9_]+::", ref, "--", prefix + "*.txt"],
            capture_output=True,
            text=True,
        )
        if result.returncode not in (0, 1):
            raise ValueError("cannot resolve public API dependencies")
        names.update(entry[:-2].replace("_", "-") for entry in result.stdout.splitlines())
    return any(p.startswith(tuple(f"crates/{name}/" for name in names)) for p in paths)


# The offline semver fixture checks the driver, both guard version inputs
# and the failure handling of the workflow that calls it.
SEMVER_PR_INPUTS = {
    "scripts/ci/test_semver_pr_check.py",
    "scripts/ci/semver_pr_check.sh",
    "scripts/lib/cargo-toolchain-guard.sh",
    "Cargo.toml",
    "rust-toolchain.toml",
    ".github/workflows/ci.yml",
}


DAP_TESTS = {
    "test_dap_" + name
    for name in (
        "protocol_authority",
        "nullability_inventory",
        "editor_transport_inventory",
        "editor_transport_security",
        "scorecard_runtime",
        "scorecard_packet",
    )
}


def changed_tests(paths):
    # Include both test_x.py and test-x.py. Match owners by complete stem,
    # never by substring. Three scripts use their own non-unittest protocol.
    chosen = set()
    for path in paths:
        match = re.fullmatch(r"scripts/tests/(test[-_][a-zA-Z0-9_-]+)\.py", path)
        if match:
            chosen.add(match[1])
        if path == "justfile":
            chosen.update(("test_just_doctor", "test_just_doc_paths", "test_just_agent_nextest"))
        if path in ("justfile", "scripts/ci/public_api_filter.awk"):
            chosen.add("test_public_api_canonical_isolation")
        if path == "hooks/pre-push":
            chosen.add("test_pre_push_validation_child")
        if path.startswith("scripts/") and not path.startswith("scripts/tests/"):
            stem = Path(path).stem
            for name in ("test_" + stem.replace("-", "_"), "test-" + stem.replace("_", "-")):
                if Path("scripts/tests", name + ".py").is_file():
                    chosen.add(name)
    return chosen


# The other selected scripts all use the native unittest case ledger.
SCRIPT_PROTOCOLS = (
    "test_pre_push_validation_child",
    "test-rebuild-11983-reject-identities",
    "test_dap_nullability_inventory",
)


def script_test(name, output):
    path = Path("scripts/tests", name + ".py")
    if name == "test_pre_push_validation_child":
        data = json.loads(
            subprocess.check_output(
                [sys.executable, path, "--hook", "hooks/pre-push", "--evidence", output / "push-fixtures"]
            )
        )
        if data["cases_passed"] <= 0:
            raise ValueError("empty publication fixture")
    elif name == "test-rebuild-11983-reject-identities":
        result = subprocess.check_output([sys.executable, path])
        if b"11983 reject-identity fixtures passed" not in result.splitlines():
            raise ValueError("missing identity fixture result")
    elif name == "test_dap_nullability_inventory":
        result = subprocess.check_output([sys.executable, path], text=True)
        expected = len(re.findall(r"^def test_", path.read_text(), re.M))
        if not expected or result.strip() != f"all {expected} falsifiers pass":
            raise ValueError("incomplete nullability tests")
    else:
        tests(["scripts.tests." + name], output / (name + ".json"))


def group_checks(paths, base):
    """Only merge_group calls this selector. Preserve both sides of renames."""

    def touches(prefixes):
        return any(p.startswith(prefixes) for p in paths)

    broad = touches(BUILD)
    changes_ci = broad or touches(CONTROL)
    result = ["product-plan"]
    if changes_ci:
        result.extend(["queue-contract", "enforcement", "workflow-policy"])
    if broad or any("ripr" in p.lower() or "badge" in p.lower() for p in paths):
        result.append("ripr-contract")
    scripts = changed_tests(paths)
    if "ripr-contract" in result:
        scripts.add("test-generate-badges")
    if touches(DAP):
        scripts.update(DAP_TESTS)
    result.extend("python:" + name for name in sorted(scripts))
    result.extend(native_public_api.selected(paths))
    if touches(STATUS):
        result.append("generated-status")
    if touches(DAP):
        result.append("dap-contract")
    result.append("trusted-policy")
    selected = set()
    for prefixes, names in RULES:
        if touches(prefixes) or POLICY in paths:
            selected.update(names.split())
    if any(Path(p).name == "Cargo.toml" for p in paths):
        selected.update(("publish_closure", "publish_manifest_check", "layer_check"))
    if any(Path(p).name == "Cargo.lock" for p in paths):
        selected.add("nested_lock_check")
    if any(p.endswith(".rs") for p in paths):
        selected.update(("ignored_tests_check_refs", "source_commit_api_check"))
    result.extend("gate:" + name for name in sorted(selected))
    members = set()
    for prefixes, names in POLICIES:
        if touches(prefixes) or touches((POLICY, INVENTORY)):
            members.update(names.split())
    if any(p.endswith(".rs") and p.startswith(("xtask/", "crates/", "examples/", "tests/")) for p in paths):
        members.add("check_from_raw")
    result.extend("policy:" + name for name in sorted(members))
    if broad or touches(SURFACE):
        result.append("merge-surface")
    result.append("product")
    result.extend(native_editors.selected(paths))
    if broad or facade_scope(paths, base):
        result.append("public-api")
    return result


def reviewed_checks(paths, base):
    """A selector edit must retain the previous protected selection on G."""
    candidate = group_checks(paths, base)
    if not any(p.startswith(CONTROL_SOURCES) for p in paths):
        return candidate
    owner = "scripts/ci/native_policy.py"
    if not subprocess.check_output(["git", "ls-tree", "--name-only", base, "--", owner]):
        # Initial installation is independently restricted to the reviewed tree.
        return candidate
    with tempfile.TemporaryDirectory() as tmp:
        files = ["native_policy.py", "queue_product_inputs.py", "native_editors.py", "native_public_api.py"]
        for name in files:
            path = "scripts/ci/" + name
            if subprocess.check_output(["git", "ls-tree", "--name-only", base, "--", path]):
                Path(tmp, name).write_bytes(subprocess.check_output(["git", "show", f"{base}:{path}"]))
        program = (
            "import sys,json;sys.path.insert(0,sys.argv[1]);from native_policy import group_checks;"
            "print(json.dumps(group_checks(json.load(sys.stdin), sys.argv[2])))"
        )
        required = json.loads(
            subprocess.check_output(
                [sys.executable, "-IB", "-c", program, tmp, base], input=json.dumps(paths).encode()
            )
        )
    dropped = sorted(set(required) - set(candidate))
    if dropped:
        raise ValueError(f"protected obligations removed: {dropped}")
    return candidate


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def tests(names, output):
    run(sys.executable, "scripts/ci/native_suites.py", output, *names)


def verify_staged(data, subject):
    (gate,) = data["gates"]
    if (
        data["metadata"]["git_sha"] != subject["base"]
        or data["agent_receipt"]["staged_tree_oid"] != subject["tree"]
        or gate["gate_name"] != "from_raw_staged"
        or gate["status"] != "pass"
        or data["summary"]["overall_status"] != "pass"
    ):
        raise ValueError("incomplete staged ExitStatus policy proof")


def exit_status_policy(subject, output):
    # The existing commit-tier evaluator shares the full-tree parser. Put
    # exactly the B..G delta in an isolated index. Never touch G's index.
    with tempfile.TemporaryDirectory(dir=os.environ["RUNNER_TEMP"]) as name:
        root = Path(name) / "staged"
        receipt = output / "from-raw-staged.json"
        run("git", "worktree", "add", "-q", "--no-checkout", "--detach", root, subject["base"])
        try:
            run("git", "read-tree", subject["head"], cwd=root)
            run("git", "checkout-index", "-a", cwd=root)
            run(
                "cargo",
                "run",
                "--locked",
                "-p",
                "xtask",
                "--",
                "gates",
                "--worktree-root",
                root,
                "--tier",
                "commit",
                "--gate",
                "from_raw_staged",
                "--staged",
                "--format",
                "json",
                "--receipt",
                "--receipt-path",
                receipt,
            )
            verify_staged(json.loads(receipt.read_bytes()), subject)
        finally:
            run("git", "worktree", "remove", "--force", root)


def run_control(check, packet, output):
    if check == "queue-contract":
        suites = sorted(
            p.stem
            for pattern in ("test_native_*.py", "test_queue_*.py")
            for p in Path("scripts/ci").glob(pattern)
        )
        if not {
            "test_native_queue",
            "test_native_receipts",
            "test_queue_subject",
            "test_queue_product",
            "test_queue_product_runtime",
            "test_queue_tool_build",
            "test_queue_request",
            "test_native_policy",
            "test_native_editors",
            "test_native_public_api",
        } <= set(suites):
            raise ValueError("missing native suite")
        if native_public_api.PRESENCE.intersection(packet["paths"]):
            suites.append("test_candidate_proof_presence")
        if SEMVER_PR_INPUTS.intersection(packet["paths"]):
            suites.append("test_semver_pr_check")
        tests(suites, output / "native-suites.json")
        # Initial installation includes a real broad fixture in test_queue_product.
        # Also project the complete portfolio of the actual repository without building it.
        run(
            sys.executable,
            "scripts/ci/queue_product.py",
            "plan",
            "--portfolio",
            "--base",
            packet["subject"]["base"],
            "--head",
            packet["subject"]["head"],
            "--receipt",
            output / "portfolio.json",
        )
    elif check == "enforcement":
        names = ["test_" + name for name in ENFORCEMENT_TESTS]
        # direct_command_guidance runs this exact test in merge-surface command 6.
        if "merge-surface" not in packet["obligations"]:
            names.append("test_cache_writer_authority_13924")
        tests(names, output / "enforcement-tests.json")
        receipt = output / "enforcement.json"
        run(
            sys.executable,
            "scripts/ci/validate_gate_enforcement_contract.py",
            "--root",
            ".",
            "--receipt",
            receipt,
        )
        run(
            sys.executable,
            "-c",
            "import json,sys;from scripts.ci.reconcile_github_enforcement_snapshot import "
            "validate_static;validate_static(json.load(open(sys.argv[1])))",
            receipt,
        )
        run(
            sys.executable,
            "scripts/ci/required_checks_doc_contract.py",
            "--root",
            ".",
            "--receipt",
            output / "docs-contract.json",
        )
    elif check.startswith("shell:"):
        native_public_api.execute(check, packet, output)
    elif check.startswith("python:"):
        script_test(check.removeprefix("python:"), output)
    elif check == "generated-status":
        generated_status(packet["subject"]["base"])
    elif check == "dap-contract":
        receipt = output / "dap-protocol-authority.json"
        protocol = "scripts/ci/dap_protocol_authority.py"
        run(
            sys.executable,
            protocol,
            "check",
            "--root",
            ".",
            "--manifest",
            ".ci/dap/protocol-authority.json",
            "--receipt",
            receipt,
        )
        run(sys.executable, protocol, "verify-receipt", "--root", ".", "--receipt", receipt)
        run(sys.executable, "scripts/ci/dap_nullability_inventory.py", "--check")
        run(
            sys.executable,
            "scripts/ci/dap_editor_transport_inventory.py",
            "check",
            "--root",
            ".",
            "--manifest",
            ".ci/dap/editor-transport-inventory.v1.json",
            "--receipt",
            output / "dap-transport.json",
        )
    elif check == "workflow-policy":
        run(
            "cargo",
            "run",
            "--locked",
            "-p",
            "xtask",
            "--",
            "workflow-trigger-lint",
            "--policy",
            ".ci/policies/required-checks.toml",
            "--receipt",
            output / "triggers.json",
            "--format",
            "json",
        )
    elif check == "ripr-contract":
        tests(["test_" + name for name in RIPR_TESTS], output / "ripr-tests.json")
    elif check == "merge-surface":
        import native_surface

        native_surface.run(output / "merge-suites.json")
        receipt = Path("target/receipts/required-merge-surface.json")
        data = json.loads(receipt.read_bytes())
        script = Path("scripts/ci/required-merge-surface.sh").read_bytes()
        count = data["commands_required"]
        if not (
            data["result"] == "pass"
            and data["head"] == packet["subject"]["head"]
            and data["commands_attempted"] == count == len(data["command_names"])
            and count >= 39
            and data["script_sha256"] == hashlib.sha256(script).hexdigest()
        ):
            raise ValueError("incomplete merge-surface receipt")
        shutil.copyfile(receipt, output / "merge-surface.json")
    elif check in ("extension-tests", "vim-host"):
        native_editors.run(check, packet, output)
    elif check == "public-api":
        tests(["test_public_api_filter"], output / "api-filter.json")
        run("rustup", "toolchain", "install", "nightly", "--profile", "minimal")
        # Skip optimization only while building the short-lived API checker (#19795).
        install_env = {**os.environ, "CARGO_PROFILE_RELEASE_OPT_LEVEL": "0"}
        run("cargo", "install", "cargo-public-api", "--locked", "--version", "0.50.1", env=install_env)
        run("just", "public-api-check")
    elif check.startswith("policy:"):
        from validate_policy_checks_inventory import check_paths

        errors = check_paths(Path(POLICY), Path(INVENTORY), Path("docs/ci/policy-checks-inventory.md"))
        if errors:
            raise ValueError(errors)
        name = check.removeprefix("policy:")
        (entry,) = [m for m in json.loads(Path(INVENTORY).read_bytes())["members"] if m["stable_id"] == name]
        if name == "check_from_raw" and entry["command"] == "cargo xtask check-from-raw":
            exit_status_policy(packet["subject"], output)
        else:
            run(*shlex.split(entry["command"]), timeout=entry["timeout"]["seconds"])
    elif check.startswith("gate:"):
        name = check.removeprefix("gate:")
        (gate,) = [g for g in yaml.safe_load(Path(POLICY).read_bytes())["gates"] if g["name"] == name]
        run("bash", "-euo", "pipefail", "-c", gate["command"], timeout=gate["timeout_seconds"])
    else:
        raise ValueError(f"unknown selected obligation {check}")
