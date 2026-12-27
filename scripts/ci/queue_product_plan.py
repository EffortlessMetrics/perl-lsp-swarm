"""Project one immutable B..G change onto supported Cargo contexts, without rustc."""

from __future__ import annotations

import re
import shlex
import tomllib
from collections import defaultdict
from dataclasses import dataclass, field
from pathlib import Path

import yaml

if __package__:
    from . import run_parser_integration as parser
    from .queue_product_inputs import BUILD, CONTROL, STATUS, VIM_INPUTS, requires_extension, requires_vim
else:
    import run_parser_integration as parser
    from queue_product_inputs import BUILD, CONTROL, STATUS, VIM_INPUTS, requires_extension, requires_vim


# Extra behavioral edges mirror xtask/src/tasks/ci_scope.rs::WIDENER_RULES.
# In particular, a successful reverse-dependent check is not an LSP/DAP test.
PARSER = {
    "perl-parser",
    "perl-parser-core",
    "perl-lexer",
    "perl-ast",
    "perl-ast-v2",
    "perl-incremental-parsing",
    "perl-token",
    "perl-position-tracking",
    "perl-line-index",
}
ANALYSIS = {
    "perl-semantic-analyzer",
    "perl-semantic-facts",
    "perl-workspace",
    "perl-workspace-core",
    "perl-module",
    "perl-symbol",
    "perl-uri",
}
LSP = {"perl-lsp-rs", "perl-lsp-rs-core", "perllsp", "perl-lsp-ux-tests"}
DAP = "perl-dap"
CHANGIE = ("xtask", "changelog_advisory_render")
CHANGIE_INPUTS = {
    ".github/workflows/changelog-advisory.yml",  # archive version and digest
    ".changie.yaml",
    ".changes/header.tpl.md",
    ".changes/samples/product-example.yaml",
    ".changes/samples/vscode-example.yaml",
    "CHANGELOG.md",
    "vscode-extension/CHANGELOG.md",
    "policy/changelog.toml",
    "xtask/Cargo.toml",
    "xtask/src/main.rs",
    "xtask/src/tasks/changelog.rs",
    "xtask/tests/changelog_advisory_render.rs",
}
# xtask/src/tasks/ci_scope.rs::is_xtask_policy_guarded_input. These are
# additional behavioral edges. A path may still have a Cargo owner below.
VIM_CONTRACTS = tuple(
    f"vim_host_{topic}_contract"
    for topic in ("runner", "diagnostics", "freshness", "lifecycle", "recovery", "save_format")
)
WORKFLOW_CONTRACTS = ("main_history_event_workflow_contract", "required_context_binding_contract")
# Inputs read by an xtask contract that no Cargo dependency connects (#19886).
PUBLICATION_INPUTS = (
    ".github/PULL_REQUEST_TEMPLATE.md",
    *(f"{root}/skills/{name}/SKILL.md" for root in (".agents", ".claude") for name in ("publish-pr", "review-pr")),
)
# The Zed scan also reads scripts/ci/ and scripts/ux*. A new undeclared generator
# there does not select it: those trees change too often to run it each time.
ZED_INPUTS = (".ci/fixtures/zed-", "scripts/zed_assets/", "scripts/zed_host/")
ZED_SCRIPT = re.compile(r"scripts/[^/]*zed[^/]*\.sh")
ZED_AUTHORITY = ("xtask", "zed_source_authority")
GUARDED = {
    **{path: ("shift_left_publication_contract",) for path in PUBLICATION_INPUTS},
    ".ci/schemas/ci-route-plan.v1.schema.json": ("ci_route_plan_canonical",),
    "crates/perl-lsp-rs/tests/core_facade_contract.rs": ("lsp_internal_dependency_layers",),
    "scripts/ci/classify-ripr-lane-termination": (
        "ripr_e1_gap_precision_recall",
        "classifier_scale",
        "ripr_new_gap_gate_workflow",
    ),
    "vscode-extension/package.json": ("vscode_extension_types_fence",),
    ".github/dependabot.yml": ("vscode_extension_types_fence",),
    ".github/workflows/agent-flow-control-plane.yml": ("shift_left_publication_contract",),
    ".github/workflows/zed-integration-candidate.yml": ("zed_source_authority",),
    ".github/workflows/badge-endpoints.yml": ("badge_ripr_version_contract",),
    ".github/workflows/post-merge-status.yml": (
        "post_merge_status_cache_contract",
        "post_merge_status_regen_tests",
    ),
    ".github/workflows/ripr.yml": (
        "badge_ripr_version_contract",
        "quality_ci_wiring_policy",
        "ripr_new_gap_gate_workflow",
        "workflow_draft_snapshot_supersession",
        "workflow_head_freshness_supersession",
    ),
    ".github/workflows/release.yml": (
        "release_artifact_size_disposition",
        "release_package_channel_fanout",
        "release_publication_ordering",
    ),
    ".github/workflows/vim-hermetic-host.yml": VIM_CONTRACTS,
}
MANIFEST_MODULES = {
    "tasks::release_artifact_check::",
    "tasks::check_version_sync::",
    "tasks::publish_manifest_check::",
}
CONTROL_MODULES = {
    "tasks::gates::",
    "tasks::ci_scope::",
    "tasks::workflow_policy_lint::",
    "tasks::workflow_trigger_lint::",
    "tasks::publication_sync::",
}
GATES = ".ci/gate-policy.yaml"
MANIFEST = ".ci/parser-integration-targets.json"
LOCK = ".ci/parser-integration-targets.lock.json"
CONTROLS = {GATES, MANIFEST, LOCK, "scripts/ci/run_parser_integration.py"}
GATE_TESTS = {
    "inline_completion_registration",
    "lsp_registration_contract",
    "lsp_capability_snapshots",
    "perl_token_leaf_contract",
    "ci_subject_digest_oracle",
    "pending_parse_freshness",
    "pull_diagnostics_freshness",
    "unit_parser_stack_full",
    "unit_dap_support_full",
    "lsp_tier_a",
    "lsp_tier_b",
}
# Required behavior children of xtask's lsp_smoke_atomic (#8063). The registry
# is compiled into semantic_definition, including its Unix-only symlink guard.
REGISTRY_CASES = (
    "client_registry_matches_documented_editor_population",
    "client_registry_rejects_claim_inflation_and_missing_evidence",
    "protocol_profiles_are_bound_to_the_named_client_and_scenario",
    "registry_schema_rejects_unknown_persisted_fields",
    "bridge_boundaries_do_not_misrepresent_lsp_as_mcp_or_native_zed_registration",
    "generated_client_status_is_fresh",
    "repository_paths_reject_absolute_traversal_and_untracked_files",
    "repository_paths_reject_symlink_escape",
    "executable_receipt_schema_accepts_actual_client_and_rejects_relabeling",
    "executable_receipt_schema_rejects_failed_assertions_and_missing_product_artifact",
    "executable_subjects_require_reachable_source_and_bound_bytes",
    "executable_transcripts_require_existing_matching_bytes",
)
SMOKE_CASES = {
    "lsp_api_contracts": ("test_text_document_sync_option_keys_use_lsp_camel_case",),
    "semantic_definition": (
        "semantic_definition_tests::definition_finds_scalar_variable_declaration",
        "semantic_definition_tests::definition_finds_subroutine_declaration",
        "semantic_definition_tests::definition_resolves_scoped_variables",
        "semantic_definition_tests::definition_handles_package_qualified_calls",
        *("client_support_registry::" + name for name in REGISTRY_CASES),
    ),
}
# Additional runtime contracts from rust_small_proof::CARGO_STEPS, #17855,
# #19598 and #19486 not already named by the gate catalog or parser manifest.
SMOKE = {
    "perl-parser": ("parser_accuracy_e2e", "parser_accuracy_nodekind_vocabulary"),
    "perl-parser-core": ("postfix_hash_slice_tests",),
    "perl-lsp-rs": ("lsp_smoke", "lsp_features_snapshot_test", *SMOKE_CASES),
    "perllsp": ("lsp_critic_native_only_process",),
    "perl-lsp-ux-tests": ("ux_process_lifecycle_e2e",),
    DAP: ("dap_exact_session_matrix", "dap_lifecycle_matrix_tests"),
    "perl-core-test-runner": ("cli",),
}


# Explicit supported feature subjects for suites whose Cargo manifests do
# not declare required-features. Metadata requirements are always additive.
CONTEXTS = {
    ("perl-parser", "missing_docs_ac_tests"): ("doc-coverage",),
    ("perl-parser-comparison", "current_upstream_subject"): ("current-upstream",),
    ("perl-lsp-rs", "lsp_capabilities_contract_lock"): ("lsp-ga-lock",),
    ("perl-lsp-rs", "utf16_round_trip_tests"): ("utf16-complete",),
    ("perl-lsp-rs", "execute_command_mutation_hardening_public_api_tests"): ("legacy-runner",),
    ("perl-lsp-rs", "workspace_e2e_test"): ("expose_lsp_test_api", "workspace"),
    ("perl-lsp-rs", "workspace_uri_edge_cases_test"): ("expose_lsp_test_api", "workspace"),
    **{
        ("perl-lsp-rs", name): ("expose_lsp_test_api",)
        for name in (
            "error_recovery_analysis_tests",
            "lsp_ai_inline_completion_tests",
            "lsp_perlcritic_diagnostics_tests",
            "multi_root_workspace_tests",
            "server_cancellation_test",
            "slow_operation_timeout_route_tests",
            "startup_indexing_gate_test",
            "syntax_only_diagnostics_test",
            "test_api_protocol_product_exclusion_tests",
            "ux_neovim_ranged_typing_latency_receipt",
        )
    },
    **{
        ("perl-parser", name): ("incremental",)
        for name in (
            "fix_13378_incremental_document_stale_geometry",
            "incremental_edge_cases_test",
            "incremental_node_position_index",
            "incremental_statistical_validation_test",
            "incremental_whitespace_geometry_test",
        )
    },
    **{("tree-sitter-perl-rs", name): ("queries",) for name in ("query_tests", "query_conformance_tests")},
}
HELPERS = {("perl-ast", "helpers"), ("perl-parser", "test_utils"), ("perl-parser", "prop_test_utils")}
# Other roots include this one as a module, but it also has a test of its own.
SHARED_ROOTS = {("xtask", "git_test_support")}
UX = "perl-lsp-ux-tests"
UX_DEEP = {
    "ux_cold_references_first_ask",
    "ux_package_scope_references",
    "ux_reference_declarations",
    "ux_scenario_18_real_repo_perf",
}
OUTSIDE_DEFAULT = {
    ("perllsp", "powershell_completion"): "Windows",
    ("perl-lsp-rs", "hash_in_string_latency_receipt"): "manual latency #19206",
    **{
        ("perl-lsp-rs", n): "stress-tests"
        for n in ("lsp_memory_pressure", "lsp_performance_benchmarks", "lsp_stress_tests")
    },
    **{
        ("perl-lsp-rs", n): "quarantined lsp-extras"
        for n in ("hash_key_bareword_tests", "lsp_advanced_features_test")
    },
    **{
        ("perl-workspace", n): "memory-profiling" for n in ("memory_leak_regression", "memory_profiling_test")
    },
    **{(UX, n): "ux-tests-full" for n in UX_DEEP - {"ux_cold_references_first_ask"}},
    # #18946 adds it. Needs a perllsp built with expose_lsp_test_api, named by
    # PERL_LSP_BIN, so it runs by hand only.
    (UX, "ux_cold_references_first_ask"): "cold-index-proof",
}

# xtask integration roots that a prepared runtime cannot run for an xtask source
# change, because they start Cargo themselves (#17151). The required merge
# surface runs them instead. When it does not cover one, the plan reports the
# omission in `outside_source`. Editing a root still selects it, so a repair is
# proved by its own change and deletes its row here.
XTASK_OUTSIDE_SOURCE = {
    "lsp_jsonrpc_dependency_probe": "resolves and checks a probe crate with nested Cargo",
}


@dataclass
class Portfolio:
    """Selected policy data, never shell commands supplied by a manifest."""

    kernel: set[str] = field(default_factory=set)
    docs: set[str] = field(default_factory=set)
    suites: set[tuple[str, str, tuple[str, ...]]] = field(default_factory=set)

    def include(self, gates: bytes, manifest: bytes, lock: bytes) -> None:
        rows = yaml.safe_load(gates)["gates"]
        commands = {row["name"]: row["command"] for row in rows}
        if len(commands) != len(rows):
            raise ValueError("duplicate gate")
        # Only consume the tokens that identify supported suites and packages.
        # An unsupported command shape cannot become a successful empty selection.
        for gate in GATE_TESTS | {"clippy_tests_kernel", "doctest_contract_proof"}:
            selected = set()
            for clause in commands[gate].split("&&"):
                args = shlex.split(clause)
                if "--" in args:
                    args = args[: args.index("--")]
                packages = values(args, "-p")
                if gate == "clippy_tests_kernel":
                    self.kernel.update(packages)
                    selected.update(packages)
                elif gate == "doctest_contract_proof":
                    self.docs.update(packages)
                    selected.update(packages)
                elif "--test" in args:
                    (package,) = packages
                    features = tuple(sorted(f for s in values(args, "--features") for f in s.split(",")))
                    for test in values(args, "--test"):
                        self.suites.add((package, test, features))
                        selected.add(test)
            if not selected:
                raise ValueError(f"empty retained gate {gate}")
        plans = parser.decode_targets(manifest)
        parser.validate_lock(plans, parser.decode_lock(lock))
        for item in plans:
            if item.no_default_features or item.cargo_args or item.test_args != ("--test-threads=4",):
                raise ValueError(f"unsupported parser proof context {item.proof_id}")
            self.suites.add((item.package, item.target, item.features))
        for package, names in SMOKE.items():
            self.suites.update((package, test, ()) for test in names)


def values(args, option):
    return [args[i + 1] for i, arg in enumerate(args) if arg == option]


class Workspace:
    """Cargo --no-deps exposes local paths, aliases, required features and targets."""

    def __init__(self, root: Path, metadata: dict):
        self.root = root.resolve()
        if Path(metadata["workspace_root"]).resolve() != self.root:
            raise ValueError("wrong metadata workspace")
        self.packages = {p["name"]: p for p in metadata["packages"]}
        ids = {p["id"] for p in self.packages.values()}
        if not ids or len(ids) != len(metadata["packages"]) or ids != set(metadata["workspace_members"]):
            raise ValueError("incomplete or ambiguous Cargo metadata")
        self.owners = {}
        self.targets = {}
        self.consumers = defaultdict(set)
        for name, pkg in self.packages.items():
            directory = Path(pkg["manifest_path"]).resolve().parent
            directory.relative_to(self.root)
            if directory in self.owners or not pkg["targets"]:
                raise ValueError(f"ambiguous Cargo package {name}")
            self.owners[directory] = name
            for target in pkg["targets"]:
                (kind,) = target["kind"]
                key = name, kind, target["name"]
                if key in self.targets or set(target["name"]) & set("*?[]"):
                    raise ValueError(f"ambiguous target {key}")
                Path(target["src_path"]).resolve().relative_to(self.root)
                self.targets[key] = target
        for name, pkg in self.packages.items():
            for dep in pkg["dependencies"]:
                if dep.get("path"):
                    owner = self.owners.get(Path(dep["path"]).resolve())
                    if owner is None or owner != dep["name"]:
                        raise ValueError(f"unresolved local dependency of {name}: {dep['name']}")
                    self.consumers[owner].add(name)

    def affected(self, packages):
        # Include optional, renamed, build and dev path dependencies. Limiting
        # traversal to Cargo's currently enabled edges misses feature contexts.
        out, pending = set(packages), list(packages)
        while pending:
            new = self.consumers[pending.pop()] - out
            pending.extend(new)
            out.update(new)
        return out

    def source_owner(self, path):
        for directory in (self.root / path).parents:
            if directory in self.owners:
                return self.owners[directory], (self.root / path).relative_to(directory)
        return None, None

    def members(self, package, kind):
        return sorted(name for pkg, k, name in self.targets if (pkg, k) == (package, kind))


@dataclass
class Selection:
    source: set[str] = field(default_factory=set)
    tests: set[tuple[str, str]] = field(default_factory=set)
    wide: set[str] = field(default_factory=set)
    ux: bool = False
    vim: bool = False
    extension: bool = False
    xtask_modules: set[str] = field(default_factory=set)
    bins: set[tuple[str, str]] = field(default_factory=set)


def registry_changed(root, paths):
    source = "policy/lsp-client-support.toml"
    if any(
        path.startswith("docs/receipts/lsp-clients/")
        or path
        in {
            source,
            "docs/project/status/lsp_clients.md",
            "xtask/src/tasks/lsp_smoke_atomic.rs",
            "crates/perl-lsp-rs/tests/lsp_client_support_registry.rs",
        }
        for path in paths
    ):
        return True
    registry = tomllib.loads((root / source).read_text(encoding="utf-8"))
    evidence = {e["path"] for client in registry["client"] for e in client["evidence"]}
    evidence.add(registry["meta"]["source_document"])
    return not evidence.isdisjoint(paths)


def select(ws, paths, installed, policy_paths=None):
    # A covered Rust test body still contributes to the workflow-policy path set.
    policy_paths = paths if policy_paths is None else policy_paths
    scope = Selection(vim=requires_vim(policy_paths), extension=requires_extension(policy_paths))
    if "perl-lsp-rs" in ws.packages and registry_changed(ws.root, policy_paths):
        scope.tests.update(("perl-lsp-rs", name) for name in SMOKE_CASES)
    if "xtask" in ws.packages:
        if any(path.startswith(CONTROL + BUILD) for path in policy_paths):
            scope.tests.update(("xtask", name) for name in WORKFLOW_CONTRACTS)
        if any(path.startswith(STATUS) for path in policy_paths):
            scope.bins.add(("xtask", "generated-status-contract"))
        if any(path.startswith(VIM_INPUTS) for path in policy_paths):
            scope.tests.update(("xtask", name) for name in VIM_CONTRACTS)
    for path in sorted(paths):
        pkg, relative = ws.source_owner(path)
        scope.tests.update(("xtask", name) for name in GUARDED.get(path, ()))
        if path.startswith(ZED_INPUTS) or ZED_SCRIPT.fullmatch(path):
            scope.tests.add(ZED_AUTHORITY)
        if path.startswith("crates/") and path.endswith("/Cargo.toml"):
            scope.xtask_modules.update(MANIFEST_MODULES)
        if path == ".github/workflows/release.yml":
            scope.xtask_modules.add("tasks::release_artifact_check::")
        # Compiled via #[path] in xtask/src/vim_host_run.rs. The Vim
        # contracts, normal xtask and actual host all exercise this file.
        if path == "xtask/tests/support/vim_host_runner.rs" or (not pkg and path.startswith(VIM_INPUTS)):
            continue
        if path in CHANGIE_INPUTS:
            scope.tests.add(CHANGIE)
            if not pkg:
                continue
        if pkg in {"perllsp", "perl-lsp-rs", UX} or path.startswith(("tests/ux/", "scripts/ux")):
            scope.ux = True
        if (
            path in {"Cargo.toml", "Cargo.lock", "clippy.toml", "rust-toolchain.toml", "rust-toolchain"}
            or path.startswith(".cargo/")
            or path.endswith("/build.rs")
            or path in CONTROLS
            or (installed and path.startswith("scripts/ci/queue_product"))
        ):
            scope.wide.add(path)
        elif pkg and (
            relative.parts[0] == "tests"
            or any(
                Path(t["src_path"]) == ws.root / path and t["kind"] == ["test"]
                for t in ws.packages[pkg]["targets"]
            )
        ):
            # Never infer Cargo's name from a filename. A removed target,
            # shared helper or unknown nested module widens *even if* a
            # different file selected a known root in this same change.
            matches = [
                name
                for name in ws.members(pkg, "test")
                if Path(ws.targets[pkg, "test", name]["src_path"]) == ws.root / path
            ]
            if any((pkg, name) in HELPERS | SHARED_ROOTS for name in matches):
                matches = []
            names = matches or ws.members(pkg, "test")
            if names:
                scope.tests.update((pkg, name) for name in names)
            else:
                scope.source.add(pkg)
        elif pkg:
            scope.source.add(pkg)
            for binary in ws.members(pkg, "bin"):
                target = ws.targets[pkg, "bin", binary]
                if target["test"] and Path(target["src_path"]) == ws.root / path:
                    scope.bins.add((pkg, binary))
        elif path.startswith(("tests/ux/", "scripts/ux")) and UX in ws.packages:
            scope.source.add(UX)
        elif path.startswith(("tests/parser/", "test_corpus/", "fixtures/parser/")):
            parser_packages = PARSER & ws.packages.keys()
            scope.source.update(parser_packages)
            if not parser_packages:
                scope.wide.add(path)
        elif (
            path.startswith(
                (
                    "docs/",
                    ".github/",
                    ".ci/",
                    "scripts/ci/",
                    "scripts/tests/",
                    "hooks/",
                    "policy/",
                    "ci/",
                    ".changes/",
                    ".spec/",
                    "plans/",
                    "vscode-extension/",
                    "clients/",
                    ".claude/",
                    ".agents/",
                    ".codex/",
                )
            )
            or path
            in {
                "justfile",
                "LICENSE-APACHE",
                "LICENSE-MIT",
                ".gitignore",
                "tests/test_docs_agents_contract_workflows.py",
                "scripts/bash_binary.py",
            }
            or ("/" not in path and path.endswith((".md", ".rst", ".adoc", ".txt")))
        ):
            # Non-product owners (including editor and policy checks) run
            # independently in the same G result. No arbitrary extension skip.
            continue
        else:
            scope.wide.add(path)
    return scope


def enabled_features(local, selected):
    enabled = set()
    pending = list(selected)
    while pending:
        key = pending.pop()
        enabled.add(key)
        pending.extend(f for f in local[key] if f in local and f not in enabled)
    return enabled


def package_args(packages):
    return [part for name in sorted(packages) for part in ("-p", name)]


def feature_args(features):
    return ["--features", ",".join(features)] if features else []


def plan(ws, scope, portfolio, covered=frozenset()):
    """Each invocation is an obligation. A runtime invocation owns exact suites."""
    all_names = set(ws.packages)
    owners = set(scope.source)
    if scope.wide:
        owners.update(all_names)
    if owners & PARSER:
        owners.update((PARSER | ANALYSIS) & all_names)
    if owners & (PARSER | ANALYSIS | {"perl-lsp-rs-core", DAP}):
        owners.update((LSP | {DAP}) & all_names)
    elif owners & {"perllsp", "perl-lsp-rs"}:
        owners.update(LSP & all_names)
    rows = []

    def add(identity, kind, args, **attributes):
        rows.append({"id": identity, "kind": kind, "argv": ["cargo", *args], **attributes})

    # Tests don't alter downstream library behavior. Compile the changed
    # target(s) in their runtime context rather than checking all consumers.
    selected = defaultdict(set)

    def suite(pkg, kind, name, features=()):
        target = ws.targets.get((pkg, kind, name))
        if not target or not target["test"]:
            raise ValueError(f"missing enabled test {pkg}:{kind}:{name}")
        required = tuple(sorted(set(features) | set(target.get("required-features", []))))
        if set(required) - ws.packages[pkg]["features"].keys():
            raise ValueError(f"unknown required features on {pkg}:{name}")
        selected[pkg, required].add((kind, name))

    named = defaultdict(list)
    for pkg, name, features in sorted(portfolio.suites):
        named[pkg, name].append(features)
    filtered = set()
    outside = {}

    def integration(pkg, name):
        key = pkg, name
        if key in HELPERS:
            return
        if key in OUTSIDE_DEFAULT:
            outside[f"{pkg}:{name}"] = OUTSIDE_DEFAULT[key]
            return
        for features in named.get(key, [CONTEXTS.get(key, ())]):
            if (
                key in covered
                and key != CHANGIE  # An unfiltered command would skip the required ignored case.
                and not features
                and not ws.targets[pkg, "test", name].get("required-features")
            ):
                filtered.add((pkg, name))
            else:
                suite(pkg, "test", name, features)

    if scope.xtask_modules:
        suite("xtask", "bin", "xtask")
    if scope.wide and "xtask" in all_names:
        for name in {ZED_AUTHORITY[1], *WORKFLOW_CONTRACTS}.union(*GUARDED.values()):
            integration("xtask", name)
        suite("xtask", "bin", "generated-status-contract")
    if scope.wide and (CHANGIE[0], "test", CHANGIE[1]) in ws.targets:
        integration(*CHANGIE)
    if (scope.ux or scope.wide) and UX in all_names:
        owners.add(UX)
        for name in ws.members(UX, "test"):
            integration(UX, name)
    for pkg, binary in sorted(scope.bins):
        suite(pkg, "bin", binary)
    for pkg, name in sorted(scope.tests):
        integration(pkg, name)
        if (pkg, name) in OUTSIDE_DEFAULT:
            owners.add(pkg)
    for pkg in sorted(owners):
        for lib in ws.members(pkg, "lib"):
            if pkg != "perllsp":  # This facade's cases are in --bin and --test, not --lib.
                suite(pkg, "lib", lib, ("incremental",) if pkg == "perl-parser" else ())
        for binary in ws.members(pkg, "bin"):
            if binary in {
                "perllsp",
                "perl-dap",
                "perl-core-test-runner",
                "xtask",
                "perl-parse",
                "perl-ci-hygiene",
            } or (not ws.members(pkg, "lib") and not ws.members(pkg, "test")):
                suite(pkg, "bin", binary)
        # Preserve directly affected integrations, plus bounded suites at
        # behavioral edges. Changed integration roots are selected above,
        # including the xtask roots that a source change alone omits.
        if pkg in scope.source:
            for test in ws.members(pkg, "test"):
                if pkg != "xtask" or test not in XTASK_OUTSIDE_SOURCE or (pkg, test) in covered:
                    integration(pkg, test)
        for package, name in named:
            if package == pkg:
                integration(pkg, name)
        if pkg in {"tree-sitter-perl-rs", "perl-parser-bench"}:
            for test in ws.members(pkg, "test"):
                integration(pkg, test)

    # Report an omission only when no other edge of this change selected it.
    outside_source = {}
    if "xtask" in scope.source:
        chosen = {name for (pkg, _), members in selected.items() if pkg == "xtask" for _, name in members}
        chosen.update(name for pkg, name in filtered if pkg == "xtask")
        outside_source = {
            f"xtask:{name}": reason
            for name, reason in XTASK_OUTSIDE_SOURCE.items()
            if name not in chosen and ("xtask", "test", name) in ws.targets
        }

    affected = ws.affected(owners)
    workload = owners | {pkg for pkg, _ in selected}
    if (scope.vim or scope.extension or workload & (LSP | {DAP})) and "perllsp" not in all_names:
        raise ValueError("missing normal server for a selected LSP consumer")
    for binary, consumers in (("perllsp", LSP | {DAP}), (DAP, {DAP}), ("xtask", set())):
        editor = (scope.vim or scope.wide) and binary in {"perllsp", "xtask"}
        if binary in all_names and (
            editor or (binary == "perllsp" and scope.extension) or consumers & workload
        ):
            if binary not in ws.members(binary, "bin"):
                raise ValueError(f"missing product {binary}")
            local = ws.packages[binary]["features"]
            add(
                "build:" + binary,
                "product",
                ["build", "--locked", "-p", binary, "--bin", binary],
                package=binary,
                profile="dev",
                target=binary,
                executable=f"products/{binary}",
                features=sorted(enabled_features(local, ["default"] if "default" in local else [])),
            )

    if "perl-parser" in owners:
        for mode, features in (("minimal", []), ("incremental", ["incremental"])):
            add(
                "parser:" + mode,
                "check",
                [
                    "check",
                    "--locked",
                    "-p",
                    "perl-parser",
                    "--lib",
                    "--no-default-features",
                    *feature_args(features),
                ],
                features=features,
            )
    # Clippy's supported all-targets cohort already checks those targets.
    # Keep strict lib/bin lint on the remaining direct product packages.
    kernel = portfolio.kernel & workload
    if affected - kernel:
        add(
            "consumers",
            "check",
            ["check", "--locked", "--all-targets", *package_args(affected - kernel)],
        )
    if kernel:
        add(
            "lint:kernel",
            "lint",
            [
                "clippy",
                "--locked",
                "--all-targets",
                *package_args(kernel),
                "--",
                "-D",
                "warnings",
                "-A",
                "missing_docs",
            ],
        )
    libs = {pkg for pkg in owners - kernel if ws.members(pkg, "lib")}
    bins = {
        pkg
        for pkg in owners - kernel
        if any(
            not ws.targets[pkg, "bin", binary].get("required-features") for binary in ws.members(pkg, "bin")
        )
    }
    if libs:
        add(
            "lint:lib",
            "lint",
            [
                "clippy",
                "--locked",
                "--lib",
                *package_args(libs),
                "--",
                "-D",
                "warnings",
                "-A",
                "missing_docs",
            ],
        )
    if bins:
        add(
            "lint:bins",
            "lint",
            [
                "clippy",
                "--locked",
                "--bins",
                "--no-deps",
                *package_args(bins),
                "--",
                "-D",
                "clippy::unwrap_used",
                "-D",
                "clippy::expect_used",
            ],
        )

    if "perl-parser" in owners:
        # Live-site half of collapsible_if_occupancy (#12732). The suite scans
        # for allow attributes, so every remaining site reaches this denial.
        add(
            "lint:collapsible-if",
            "lint",
            [
                "clippy",
                "--locked",
                "--all-targets",
                "--no-deps",
                "-p",
                "perl-parser",
                "--features",
                "incremental",
                "--",
                *(arg for group in ("warnings", "clippy::all", "clippy::restriction") for arg in ("-A", group)),
                "-D",
                "clippy::collapsible_if",
            ],
        )

    products = sorted(row["package"] for row in rows if row["kind"] == "product")
    for (pkg, features), members in sorted(selected.items()):
        # The same Rust registry source is also an auto-discovered integration
        # root. Only fold it when both would run in this exact feature context.
        if pkg == "perl-lsp-rs" and ("test", "semantic_definition") in members:
            source = Path(ws.targets[pkg, "test", "semantic_definition"]["src_path"])
            if (
                '#[path = "lsp_client_support_registry.rs"]\nmod client_support_registry;'
                not in source.read_text(encoding="utf-8")
            ):
                raise ValueError("semantic_definition lost its client registry")
            key = "test", "lsp_client_support_registry"
            if key in members:
                standalone = Path(ws.targets[pkg, *key]["src_path"])
                if standalone == source.with_name("lsp_client_support_registry.rs"):
                    members.remove(key)
        local = ws.packages[pkg]["features"]
        requested = [*features, *(["default"] if "default" in local else [])]
        resolved = enabled_features(local, requested)
        companions = []
        if any(kind == "test" for kind, _ in members):
            companions = [
                name
                for name in ws.members(pkg, "bin")
                if name not in products
                and set(ws.targets[pkg, "bin", name].get("required-features", ())) <= resolved
            ]
        args = ["test", "--locked", "--no-run", "-p", pkg, *feature_args(features)]
        suites = []
        for kind, name in sorted(members):
            args.append("--" + kind)
            if kind != "lib":
                args.append(name)
            item = {"kind": kind, "name": name}
            if (pkg, kind, name) == ("xtask", "bin", "xtask"):
                if pkg in owners:
                    item["required_modules"] = sorted(CONTROL_MODULES | scope.xtask_modules)
                elif scope.xtask_modules:
                    item["module_filters"] = sorted(scope.xtask_modules)
            if pkg == "perl-lsp-rs" and kind == "test" and name in SMOKE_CASES:
                item["required_cases"] = sorted(SMOKE_CASES[name])
            if kind == "test" and (pkg, name) == CHANGIE:
                item.update(
                    include_ignored=True, required_case="official_renderer_exercises_the_advisory_cli"
                )
            suites.append(item)
        add(
            ":".join(("test", pkg, ",".join(features) or "default")),
            "test",
            args,
            package=pkg,
            profile="test",
            features=list(features),
            resolved_features=sorted(resolved),
            companions=companions,
            products=products,
            suites=suites,
        )
    for pkg in sorted(owners & portfolio.docs):
        add("doc:" + pkg, "doc", ["test", "--locked", "-p", pkg, "--doc"], package=pkg)
    for pkg in sorted(affected):
        by_feature = defaultdict(list)
        for name in ws.members(pkg, "example"):
            by_feature[tuple(sorted(ws.targets[pkg, "example", name].get("required-features", [])))].append(
                name
            )
        for features, examples in sorted(by_feature.items()):
            args = ["test", "--locked", "--no-run", "-p", pkg, *feature_args(features)]
            args.extend(a for name in examples for a in ("--example", name))
            add(
                ":".join(("examples", pkg, ",".join(features) or "default")),
                "examples",
                args,
                package=pkg,
                features=list(features),
                examples=examples,
            )
    if (workload and not selected) or len({r["id"] for r in rows}) != len(rows):
        raise ValueError("empty or ambiguous product plan")
    return {
        "source": sorted(scope.source),
        "wide": sorted(scope.wide),
        "consumers": sorted(affected),
        "runtime_packages": sorted(workload),
        "outside_default": outside,
        "outside_source": outside_source,
        "covered_by_merge_surface": [list(pair) for pair in sorted(filtered)],
        "obligations": rows,
    }
