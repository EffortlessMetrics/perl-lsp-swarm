#!/usr/bin/env python3
"""Structural contracts for rustfmt prevention: advisory producer + required Rust Small path."""

from __future__ import annotations

import copy
import hashlib
import importlib.util
import json
import re
import sys
import tomllib
import unittest

import yaml
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
PRODUCER_PATH = ROOT / "scripts" / "ci" / "hosted_formatter_producers.py"
PRODUCER_SPEC = importlib.util.spec_from_file_location(
    "hosted_formatter_producers", PRODUCER_PATH
)
assert PRODUCER_SPEC and PRODUCER_SPEC.loader
producers = importlib.util.module_from_spec(PRODUCER_SPEC)
sys.modules[PRODUCER_SPEC.name] = producers
PRODUCER_SPEC.loader.exec_module(producers)

WORKFLOW_PATH = ROOT / ".github" / "workflows" / "ci.yml"
RUST_SMALL_WORKFLOW_PATH = ROOT / ".github" / "workflows" / "em-ci-routed-rust.yml"
POLICY_PATH = ROOT / ".ci" / "policies" / "required-checks.toml"
JOB_ID = "rust-formatting"
CONTEXT_NAME = "Rust formatting"
RUN_STEP = "Run candidate-bound rustfmt check"
VERIFY_STEP = "Verify candidate-bound rustfmt receipt"
UPLOAD_STEP = "Upload candidate-bound rustfmt receipt"
SUBJECT_EXPRESSION = (
    "github.event_name == 'pull_request' && github.event.pull_request.head.sha || "
    "github.event_name == 'merge_group' && github.event.merge_group.head_sha || github.sha"
)
RUST_SMALL_LANE_JOBS = (
    "rust-small-cx53",
    "rust-small-cx43",
    "rust-small-github",
    "rust-small-fallback",
)
RUST_SMALL_RESULT_JOB = "rust-small-result"
FMT_COMMAND = "cargo fmt --all -- --check"
CONTRACT_TEST_FILES = (
    "scripts/ci/test_rustfmt_check.py",
    "scripts/ci/test_rustfmt_required_workflow.py",
    "scripts/ci/test_hosted_formatter_producers.py",
)
CARGO_FMT_RE = re.compile(r"cargo\s+fmt\b")
job_bodies = producers.job_bodies
active_code_lines = producers.active_code_lines


def load_triggers(source: str) -> dict[str, dict[str, Any]]:
    """Read the workflow's `on:` triggers with a real YAML parser.

    A line-based reader only sees block style, so a flow mapping such as
    `pull_request: { paths-ignore: ['**.md'] }` hid its own body and the
    docs-only guard passed on a workflow GitHub would skip for Markdown-only
    PRs. ci.yml already uses flow style (`merge_group: {}`), so this is a real
    spelling, not a hypothetical one. Parsing as YAML accepts every equivalent
    representation instead of one shape at a time.

    Scope, deliberately: this parses the WHOLE file, not the `on:` block alone.
    Trigger validation therefore depends on all of ci.yml being loadable by
    `safe_load`, and any construct anywhere in the file that PyYAML rejects
    reds this contract with "not valid YAML" even when the `on:` block itself
    is fine — stricter than the rest of the contract, which reads only the
    formatter job. The alternative, slicing the `on:` block out before parsing,
    needs a hand-rolled column-0 scan to find where the block ends, which is
    the exact class of reader this function replaced; letting YAML find the
    boundary is the point. If you add a YAML feature to ci.yml that PyYAML
    cannot load, expect it to surface here first.

    YAML 1.1 resolves the bare key `on` to boolean True, so both spellings are
    accepted.
    """
    try:
        document = yaml.safe_load(source)
    except yaml.YAMLError as error:
        raise AssertionError(f"workflow source is not valid YAML: {error}") from error
    if not isinstance(document, dict):
        raise AssertionError("workflow source is not a YAML mapping")
    node = document.get("on", document.get(True))
    if node is None:
        raise AssertionError("workflow declares no triggers")
    if isinstance(node, str):
        return {node: {}}
    if isinstance(node, list):
        return {str(event): {} for event in node}
    if not isinstance(node, dict):
        raise AssertionError("workflow triggers are not a mapping")
    triggers: dict[str, dict[str, Any]] = {}
    for event, body in node.items():
        if body is None:
            # A bare `pull_request:` is valid and means every activity type.
            triggers[str(event)] = {}
        elif isinstance(body, dict):
            triggers[str(event)] = body
        else:
            # Coercing an unsupported shape to {} would report an unconfigured
            # event body and let the docs-only and required-trigger checks pass
            # without the event configuration ever being valid.
            raise AssertionError(
                f"trigger {str(event)!r} has a {type(body).__name__} body; "
                "expected a mapping or an empty body"
            )
    return triggers


def load_workflow(text: str | None = None) -> dict[str, Any]:
    """Parse the formatter contract out of ci.yml, or out of `text` when supplied.

    Accepting source text lets the mutation tests drop the governed context from
    real workflow source instead of from an already-parsed dictionary (#9564).
    """
    source = WORKFLOW_PATH.read_text(encoding="utf-8") if text is None else text
    triggers = load_triggers(source)
    # Keep scalar spellings for existing action/shell contracts, and let YAML
    # resolve folded expressions and needs lists as the runner sees them.
    jobs = yaml.load(source, Loader=yaml.BaseLoader).get("jobs", {})
    return {"on": triggers, "jobs": {key: jobs.get(key, {}) for key in (JOB_ID, "draft-pr-check")}}


def load_policy(text: str | None = None) -> dict[str, object]:
    """Load the required-checks policy from disk, or from `text` when supplied."""
    source = POLICY_PATH.read_text(encoding="utf-8") if text is None else text
    return tomllib.loads(source)


def named_step(job: dict[str, Any], name: str) -> dict[str, Any]:
    matches = [item for item in job.get("steps", []) if item.get("name") == name]
    if len(matches) != 1:
        raise AssertionError(f"expected exactly one {name!r} step, found {len(matches)}")
    return matches[0]


# The c0f15244 installation selector binds the named same-repository PR to
# protected main, live H and live preview P. Pin the resolved job including
# its guard, API read/body, output mapping and failure semantics. This single
# temporary exception expires when the base advances.
BOOTSTRAP_SELECTOR_SHA256 = "1d74ed3b00878f103bac4e30e9804ad7555d6e07db72f0b503cebbf61873fb94"
BOOTSTRAP_FORMATTER_IF = (
    "always() && (github.event_name == 'workflow_dispatch' || "
    "(needs.draft-pr-check.result == 'success' && needs.draft-pr-check.outputs.bootstrap == 'true'))"
)


def validate_formatter_scope(workflow: dict[str, Any], owner: str, job: dict[str, Any]) -> None:
    if owner == producers.GROUP_WORKFLOW:
        if "needs" in job or "if" in job:
            raise AssertionError("group formatter must run terminally on every triggered subject")
        return
    pr = workflow["on"]["pull_request"]
    if (set(pr) - {"branches", "types"} or "main" not in pr.get("branches", ["main"])
            or pr.get("types") != ["opened"]):
        raise AssertionError("formatter must cover only the reviewed bootstrap opening")
    if job.get("needs") != "draft-pr-check" or job.get("if") != BOOTSTRAP_FORMATTER_IF:
        raise AssertionError("PR formatter must cover the exact bootstrap H and explicit dispatch")
    selector = workflow["jobs"].get("draft-pr-check")
    encoded = json.dumps(selector, sort_keys=True, separators=(",", ":")).encode("utf-8")
    if hashlib.sha256(encoded).hexdigest() != BOOTSTRAP_SELECTOR_SHA256:
        raise AssertionError("formatter bootstrap selector differs from the reviewed current B/H/P proof")


def validate_contract(workflow: dict[str, Any], policy: dict[str, object], owner: str = producers.CI_WORKFLOW) -> None:
    triggers = workflow.get("on", {})
    for event in sorted(producers.FORMATTER_EVENTS[owner]):
        if event not in triggers:
            raise AssertionError(f"workflow must report on {event}")

    group = triggers.get("merge_group", {})
    if owner == producers.GROUP_WORKFLOW and group not in ({}, {"types": ["checks_requested"]}):
        raise AssertionError("formatter must run on every requested group")
    pull_request = triggers.get("pull_request", {})
    if "paths" in pull_request or "paths-ignore" in pull_request:
        raise AssertionError("formatter context must remain terminal for docs-only PRs")

    job = workflow.get("jobs", {}).get(JOB_ID)
    if not isinstance(job, dict):
        raise AssertionError("formatter job is missing")
    if job.get("name") != CONTEXT_NAME:
        raise AssertionError("formatter context name drifted")
    if job.get("continue-on-error") == "true":
        raise AssertionError("formatter job must fail on formatter or instrument failure")
    validate_formatter_scope(workflow, owner, job)
    if job.get("env", {}).get("SUBJECT_SHA") != "${{ " + SUBJECT_EXPRESSION + " }}":
        raise AssertionError("formatter subject must bind PR, merge-group, and push commits exactly")

    checkout = named_step(job, "Checkout exact formatter subject")
    checkout_with = checkout.get("with", {})
    if checkout_with.get("ref") != "${{ env.SUBJECT_SHA }}":
        raise AssertionError("checkout must use the exact formatter subject")
    if checkout_with.get("persist-credentials") != "false":
        raise AssertionError("formatter checkout must not persist workflow credentials")

    install = named_step(job, "Install pinned formatter toolchain")
    install_with = install.get("with", {})
    if install_with.get("toolchain") != "1.100.0" or install_with.get("components") != "rustfmt":
        raise AssertionError("formatter must remain pinned to Rust 1.100.0 rustfmt")

    run_step = named_step(job, RUN_STEP)
    if run_step.get("continue-on-error") == "true":
        raise AssertionError("formatter run step must not continue on error")
    run = run_step.get("run", "")
    for required_fragment in (
        "scripts/ci/rustfmt_check.py",
        '--candidate-sha "$SUBJECT_SHA"',
        '--candidate-tree-sha "$SUBJECT_TREE_SHA"',
        "rustup which --toolchain 1.100.0 rustfmt",
        "rustup which --toolchain 1.100.0 rustc",
        '--rustc "$rustc_bin"',
    ):
        if required_fragment not in run:
            raise AssertionError(f"formatter invocation missing {required_fragment!r}")
    if "|| true" in run:
        raise AssertionError("formatter failure must not be ignored")

    verify_step = named_step(job, VERIFY_STEP)
    if verify_step.get("continue-on-error") == "true":
        raise AssertionError("receipt verifier must not continue on error")
    verify_run = verify_step.get("run", "")
    for required_fragment in (
        "scripts/ci/verify_rustfmt_receipt.py",
        '--receipt "$RECEIPT_PATH"',
        "--producer scripts/ci/rustfmt_check.py",
        '--candidate-sha "$SUBJECT_SHA"',
        '--candidate-tree-sha "$SUBJECT_TREE_SHA"',
        '--rustc "$rustc_bin"',
    ):
        if required_fragment not in verify_run:
            raise AssertionError(f"receipt verifier missing {required_fragment!r}")
    if "|| true" in verify_run:
        raise AssertionError("receipt verifier must not be bypassed")
    steps = job.get("steps", [])
    if steps.index(verify_step) <= steps.index(run_step) or steps.index(verify_step) >= steps.index(named_step(job, UPLOAD_STEP)):
        raise AssertionError("receipt verifier must run after producer and before upload")

    upload = named_step(job, UPLOAD_STEP)
    upload_with = upload.get("with", {})
    if upload.get("if") != "always()":
        raise AssertionError("formatter receipt upload must always run")
    artifact = "rustfmt-check-${{ env.SUBJECT_SHA }}"
    if owner == producers.GROUP_WORKFLOW:
        artifact += "-${{ github.run_id }}-${{ github.run_attempt }}"
    if upload_with.get("name") != artifact:
        raise AssertionError("formatter artifact name must bind the exact subject")
    if upload_with.get("path") != "${{ env.RECEIPT_PATH }}":
        raise AssertionError("formatter artifact path must use the receipt path")
    if upload_with.get("if-no-files-found") != "error":
        raise AssertionError("missing formatter receipt must fail closed")

    expected_steps = [
        "Checkout exact formatter subject", "Install pinned formatter toolchain",
        "Bind formatter evidence to the checked-out tree", RUN_STEP, VERIFY_STEP, UPLOAD_STEP,
    ]
    if [step.get("name") for step in steps] != expected_steps:
        raise AssertionError("formatter proof steps are missing or out of order")
    if any("if" in step for step in steps[:-1]) or any("continue-on-error" in step for step in steps):
        raise AssertionError("formatter proof and receipt steps must run and propagate failures")
    binding = steps[2]["run"]
    if ('test "$actual_sha" = "$SUBJECT_SHA"' not in binding
            or 'echo "SUBJECT_TREE_SHA=$(git rev-parse HEAD^{tree})" >> "$GITHUB_ENV"' not in binding):
        raise AssertionError("formatter evidence must bind the checkout commit and tree")
    producers.validate_formatter_policy(policy)
    entry = next(row for row in policy["checks"] if row.get("name") == CONTEXT_NAME and row.get("workflow") == owner)
    if set(entry["events"]) != set(triggers):
        raise AssertionError("formatter registration must match the owning workflow triggers")


class RustfmtRequiredWorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        self.workflow = load_workflow()
        self.policy = load_policy()

    def job(self, workflow: dict[str, Any]) -> dict[str, Any]:
        return workflow["jobs"][JOB_ID]

    def test_checked_in_workflow_and_policy_are_coherent(self) -> None:
        validate_contract(self.workflow, self.policy)

    def test_bootstrap_subject_selection_and_group_terminal_refuse_regressions(self) -> None:
        for field, wrong in (
            ("needs", []), ("if", "always()"), ("if", "github.event_name == 'workflow_dispatch'"),
            ("if", "needs.draft-pr-check.outputs.run_ci == 'true'"),
            ("if", "always() && (github.event_name == 'workflow_dispatch' || "
                   "needs.draft-pr-check.outputs.bootstrap == 'true')"),
        ):
            with self.subTest(field=field, wrong=wrong):
                broken = copy.deepcopy(self.workflow)
                self.job(broken)[field] = wrong
                with self.assertRaisesRegex(AssertionError, "exact bootstrap H"):
                    validate_contract(broken, self.policy)
        for key in ("if", "outputs", "steps"):
            with self.subTest(selector=key):
                broken = copy.deepcopy(self.workflow)
                selector = broken["jobs"]["draft-pr-check"]
                if key == "if":
                    selector[key] = "always()"
                elif key == "outputs":
                    selector[key]["bootstrap"] = "true"
                else:
                    next(s for s in selector[key] if s.get("id") == "pr-phase")["run"] = 'echo bootstrap=true >> "$GITHUB_OUTPUT"'
                with self.assertRaisesRegex(AssertionError, "reviewed current B/H/P"):
                    validate_contract(broken, self.policy)
        group = load_workflow((ROOT / producers.GROUP_WORKFLOW).read_text())
        for field, value in (("if", "false"), ("needs", "draft-pr-check")):
            broken = copy.deepcopy(group)
            self.job(broken)[field] = value
            with self.assertRaisesRegex(AssertionError, "group formatter must run terminally"):
                validate_contract(broken, self.policy, producers.GROUP_WORKFLOW)

    def test_selected_formatter_cannot_skip_work_or_ignore_receipt_failure(self) -> None:
        for name in (RUN_STEP, VERIFY_STEP):
            broken = copy.deepcopy(self.workflow)
            named_step(self.job(broken), name)["if"] = "false"
            with self.assertRaisesRegex(AssertionError, "propagate failures"):
                validate_contract(broken, self.policy)
        broken = copy.deepcopy(self.workflow)
        named_step(self.job(broken), UPLOAD_STEP)["continue-on-error"] = "true"
        with self.assertRaisesRegex(AssertionError, "propagate failures"):
            validate_contract(broken, self.policy)
        broken = copy.deepcopy(self.workflow)
        broken["on"]["pull_request"]["types"] = ["opened", "synchronize"]
        with self.assertRaisesRegex(AssertionError, "only the reviewed bootstrap opening"):
            validate_contract(broken, self.policy)

    def test_missing_merge_group_subject_fails_closed(self) -> None:
        broken = copy.deepcopy(self.workflow)
        self.job(broken)["env"]["SUBJECT_SHA"] = "${{ github.sha }}"
        with self.assertRaisesRegex(AssertionError, "bind PR, merge-group, and push"):
            validate_contract(broken, self.policy)

    def test_run_step_cannot_continue_on_error(self) -> None:
        broken = copy.deepcopy(self.workflow)
        named_step(self.job(broken), RUN_STEP)["continue-on-error"] = "true"
        with self.assertRaisesRegex(AssertionError, "run step must not continue"):
            validate_contract(broken, self.policy)

    def test_verifier_cannot_be_removed_or_bypassed(self) -> None:
        broken = copy.deepcopy(self.workflow)
        self.job(broken)["steps"] = [step for step in self.job(broken)["steps"] if step.get("name") != VERIFY_STEP]
        with self.assertRaisesRegex(AssertionError, "expected exactly one"):
            validate_contract(broken, self.policy)
        broken = copy.deepcopy(self.workflow)
        named_step(self.job(broken), VERIFY_STEP)["continue-on-error"] = "true"
        with self.assertRaisesRegex(AssertionError, "verifier must not continue"):
            validate_contract(broken, self.policy)
        broken = copy.deepcopy(self.workflow)
        named_step(self.job(broken), VERIFY_STEP)["run"] += "\ntrue || true"
        with self.assertRaisesRegex(AssertionError, "verifier must not be bypassed"):
            validate_contract(broken, self.policy)

    def test_wrong_artifact_name_is_rejected(self) -> None:
        broken = copy.deepcopy(self.workflow)
        named_step(self.job(broken), UPLOAD_STEP)["with"]["name"] = "rustfmt-check-latest"
        with self.assertRaisesRegex(AssertionError, "artifact name"):
            validate_contract(broken, self.policy)

    def test_wrong_artifact_path_is_rejected(self) -> None:
        broken = copy.deepcopy(self.workflow)
        named_step(self.job(broken), UPLOAD_STEP)["with"]["path"] = "target/other.json"
        with self.assertRaisesRegex(AssertionError, "artifact path"):
            validate_contract(broken, self.policy)

    def test_upload_without_always_is_rejected_despite_decoy(self) -> None:
        broken = copy.deepcopy(self.workflow)
        job = self.job(broken)
        named_step(job, UPLOAD_STEP).pop("if")
        job["steps"].append({"name": "Decoy always", "if": "always()", "run": "true"})
        with self.assertRaisesRegex(AssertionError, "upload must always run"):
            validate_contract(broken, self.policy)

    def test_missing_receipt_cannot_report_green(self) -> None:
        broken = copy.deepcopy(self.workflow)
        named_step(self.job(broken), UPLOAD_STEP)["with"]["if-no-files-found"] = "warn"
        with self.assertRaisesRegex(AssertionError, "must fail closed"):
            validate_contract(broken, self.policy)

    def test_premature_required_policy_is_rejected(self) -> None:
        broken = copy.deepcopy(self.policy)
        entry = next(item for item in broken["checks"] if item.get("name") == CONTEXT_NAME)
        entry["required"] = True
        entry["policy_role"] = "required"
        entry["enforcement"] = "github-ruleset"
        with self.assertRaisesRegex(AssertionError, "remain advisory"):
            validate_contract(self.workflow, broken)


def replace_pull_request_trigger(workflow_text: str, replacement: str) -> str:
    """Swap the entire `on.pull_request` block for `replacement`.

    The real block carries comment lines and a `types:` key, so replacing only
    its first line would leave them dangling and produce invalid YAML rather
    than the equivalent workflow the mutation is meant to express.

    The block ends at the next sibling key at the same indent, found by scan
    rather than by naming whichever trigger happens to follow. Hardcoding
    `merge_group:` as the delimiter meant that reordering `on:` moved the
    boundary silently past `push:`, so the mutation expressed more than it
    said. Fails closed with a named error, like every other helper here.
    """
    lines = workflow_text.splitlines(keepends=True)
    start = next(
        (
            index
            for index, line in enumerate(lines)
            if line.rstrip("\n") == "  pull_request:"
        ),
        None,
    )
    if start is None:
        raise AssertionError("`on.pull_request` block is not present in workflow source")
    end = next(
        (
            index
            for index in range(start + 1, len(lines))
            if lines[index].strip()
            and lines[index].startswith("  ")
            and not lines[index].startswith("   ")
        ),
        None,
    )
    if end is None:
        raise AssertionError(
            "`on.pull_request` block has no following sibling key to bound it"
        )
    return "".join(lines[:start] + [replacement] + lines[end:])


def drop_governed_job(workflow_text: str) -> str:
    """Delete the whole `rust-formatting:` job block from workflow source.

    This reproduces the exact #9564 regression shape: the governed context
    disappears and every other job in the workflow survives untouched.
    """
    lines = workflow_text.splitlines(keepends=True)
    header = f"  {JOB_ID}:"
    start = next(
        (index for index, line in enumerate(lines) if line.rstrip("\n") == header),
        None,
    )
    if start is None:
        raise AssertionError(f"{JOB_ID!r} job block is not present in workflow source")
    end = len(lines)
    for cursor in range(start + 1, len(lines)):
        candidate = lines[cursor].rstrip("\n")
        if candidate.startswith("  ") and not candidate.startswith("   "):
            end = cursor
            break
    return "".join(lines[:start] + lines[end:])


def policy_entry_index(blocks: list[str], name: str) -> int:
    """Locate the single `[[checks]]` block declaring `name`, or fail closed."""
    hits = [index for index, block in enumerate(blocks) if f'name = "{name}"' in block and f'workflow = "{producers.CI_WORKFLOW}"' in block]
    if len(hits) != 1:
        raise AssertionError(f"expected exactly one {name!r} policy entry, found {len(hits)}")
    return hits[0]


def drop_policy_entry(policy_text: str, name: str) -> str:
    """Delete exactly one `[[checks]]` entry by context name from policy source."""
    blocks = policy_text.split("[[checks]]")
    del blocks[policy_entry_index(blocks, name)]
    return "[[checks]]".join(blocks)


def mutate_policy_entry(policy_text: str, name: str, old: str, new: str) -> str:
    """Rewrite `old` into `new` inside exactly the named `[[checks]]` entry.

    Scoping the rewrite to one entry keeps the mutation independent of key order
    and of every unrelated context in the policy file.
    """
    blocks = policy_text.split("[[checks]]")
    index = policy_entry_index(blocks, name)
    if old not in blocks[index]:
        raise AssertionError(f"{old!r} is not present in the {name!r} policy entry")
    blocks[index] = blocks[index].replace(old, new, 1)
    return "[[checks]]".join(blocks)


class GovernedContextSourceMutationTests(unittest.TestCase):
    """Prove the contract rejects the governed context being dropped from real source.

    The dict-level mutations above prove `validate_contract` discriminates *after*
    parsing succeeded. They cannot fail if the hand-rolled workflow parser simply
    stops seeing the job, which is exactly how the #6858 rebase dropped the
    `Rust formatting` governed context with nothing going red (#9564).
    """

    def setUp(self) -> None:
        self.workflow_text = WORKFLOW_PATH.read_text(encoding="utf-8")
        self.policy_text = POLICY_PATH.read_text(encoding="utf-8")

    def validate_source(self, workflow_text: str, policy_text: str) -> None:
        """Run the contract against workflow and policy source text."""
        validate_contract(load_workflow(workflow_text), load_policy(policy_text))

    def test_unmutated_source_satisfies_the_contract(self) -> None:
        # Anti-vacuity anchor: the mutations below must be the reason the contract
        # fails. Also proves the optional-text path agrees with the disk path.
        self.validate_source(self.workflow_text, self.policy_text)

    def test_trigger_parsing_does_not_absorb_unrelated_top_level_sections(self) -> None:
        # Regression: the `on` section never terminated, so `concurrency`,
        # `permissions`, and `env` children (`group`, `contents`,
        # `CARGO_TERM_COLOR`, ...) were accepted as if they were workflow events.
        triggers = load_workflow(self.workflow_text)["on"]
        for leaked in ("group", "cancel-in-progress", "contents", "CARGO_TERM_COLOR"):
            self.assertNotIn(leaked, triggers)
        self.assertEqual(
            set(triggers) - {"push"}, {"pull_request", "workflow_dispatch"}
        )

    # The next four tests are a deliberate 2x2: {paths, paths-ignore} x
    # {block, flow}. A diagonal of two would cover the contract today, because
    # the axes are resolved in different functions — representation in
    # load_triggers, key in validate_contract. The full matrix is what detects
    # that separation breaking, and it costs four assertions. If you prune
    # these, prune to a diagonal deliberately; do not drop an axis.
    def test_docs_only_path_filter_fails_closed(self) -> None:
        # Regression: trigger bodies parsed as empty dicts, so validate_contract's
        # docs-only guard was unreachable on real source no matter what it said.
        broken = self.workflow_text.replace(
            "  pull_request:\n    branches:",
            "  pull_request:\n    paths:\n      - '**.rs'\n    branches:",
            1,
        )
        self.assertNotEqual(broken, self.workflow_text)
        with self.assertRaisesRegex(AssertionError, "terminal for docs-only"):
            self.validate_source(broken, self.policy_text)

    def test_paths_ignore_filter_fails_closed(self) -> None:
        broken = self.workflow_text.replace(
            "  pull_request:\n    branches:",
            "  pull_request:\n    paths-ignore:\n      - '**.md'\n    branches:",
            1,
        )
        self.assertNotEqual(broken, self.workflow_text)
        with self.assertRaisesRegex(AssertionError, "terminal for docs-only"):
            self.validate_source(broken, self.policy_text)

    def test_flow_style_docs_only_filter_fails_closed(self) -> None:
        # A line-based reader saw `pull_request: { ... }` as an empty body and
        # let the docs-only guard pass on a workflow GitHub would skip for
        # Markdown-only PRs. ci.yml already uses flow style (`merge_group: {}`),
        # so this spelling is real, not hypothetical.
        broken = replace_pull_request_trigger(
            self.workflow_text,
            "  pull_request: { branches: [ main, master ], paths-ignore: ['**.md'] }\n",
        )
        self.assertNotEqual(broken, self.workflow_text)
        self.assertIn("paths-ignore", load_triggers(broken)["pull_request"])
        with self.assertRaisesRegex(AssertionError, "terminal for docs-only"):
            self.validate_source(broken, self.policy_text)

    def test_flow_style_paths_filter_fails_closed(self) -> None:
        broken = replace_pull_request_trigger(
            self.workflow_text,
            "  pull_request: { branches: [ main, master ], paths: ['**.rs'] }\n",
        )
        self.assertNotEqual(broken, self.workflow_text)
        with self.assertRaisesRegex(AssertionError, "terminal for docs-only"):
            self.validate_source(broken, self.policy_text)

    def test_non_mapping_trigger_body_fails_closed(self) -> None:
        # Regression: every non-mapping body was coerced to {}, so a workflow
        # whose event configuration is not even valid reported an unconfigured
        # event and satisfied both the required-trigger and docs-only checks.
        for spelling in ("true", "[branches]", "'yes'", "42"):
            broken = replace_pull_request_trigger(
                self.workflow_text, f"  pull_request: {spelling}\n"
            )
            self.assertNotEqual(broken, self.workflow_text)
            with self.assertRaisesRegex(AssertionError, "expected a mapping"):
                self.validate_source(broken, self.policy_text)

    def test_empty_trigger_body_parses_but_cannot_admit_synchronize(self) -> None:
        # Positive control for the check above: a bare `pull_request:` is legal
        # GitHub Actions, so rejecting non-mappings must not reject null bodies.
        relaxed = replace_pull_request_trigger(self.workflow_text, "  pull_request:\n")
        self.assertEqual(load_triggers(relaxed)["pull_request"], {})
        self.assertEqual(load_triggers(relaxed)["pull_request"], {})
        with self.assertRaisesRegex(AssertionError, "only the reviewed bootstrap opening"):
            self.validate_source(relaxed, self.policy_text)

    def test_unparseable_workflow_source_fails_closed(self) -> None:
        # A corrupted or truncated ci.yml must red the gate with a named error,
        # not escape as a raw parser exception.
        with self.assertRaisesRegex(AssertionError, "not valid YAML"):
            load_triggers(self.workflow_text + "\n  : : :\n\t- bad\n")

    def test_trigger_replacement_stops_at_the_next_sibling_key(self) -> None:
        # Regression: the boundary was found by hardcoding `merge_group:`, so
        # reordering `on:` moved it silently past `push:` and the mutation
        # expressed more than it said — the failure mode this suite exists to
        # catch, in the suite's own helper.
        # An explicit syntax fixture keeps a following push sibling even when
        # the current split carrier has no landed-commit producer.
        reordered = self.workflow_text.replace(
            "  workflow_dispatch:\n", "  push: {}\n  merge_group: {}\n  workflow_dispatch:\n", 1
        )
        self.assertNotEqual(reordered, self.workflow_text)
        swapped = replace_pull_request_trigger(
            reordered, "  pull_request: { branches: [ main, master ] }\n"
        )
        self.assertIn("push", load_triggers(swapped))
        self.assertIn("merge_group", load_triggers(swapped))

    def test_trigger_replacement_helper_fails_closed(self) -> None:
        # The helper carries the same fail-closed duty as the rest: a named
        # error, never a raw ValueError and never a silent wrong region.
        with self.assertRaisesRegex(AssertionError, "not present in workflow source"):
            replace_pull_request_trigger("on:\n  push: {}\n", "  pull_request: {}\n")
        with self.assertRaisesRegex(AssertionError, "no following sibling key"):
            replace_pull_request_trigger(
                "on:\n  pull_request:\n    branches: [ main ]\n", "x\n"
            )

    def test_quoted_on_key_is_read_the_same_as_the_bare_key(self) -> None:
        # YAML 1.1 resolves a bare `on` to boolean True; the quoted spelling
        # stays a string. Both must yield the same trigger set.
        quoted = self.workflow_text.replace("\non:\n", '\n"on":\n', 1)
        self.assertNotEqual(quoted, self.workflow_text)
        self.assertEqual(load_triggers(quoted), load_triggers(self.workflow_text))
        self.validate_source(quoted, self.policy_text)

    def test_dropping_a_required_trigger_from_source_fails_closed(self) -> None:
        broken = replace_pull_request_trigger(self.workflow_text, "")
        self.assertNotEqual(broken, self.workflow_text)
        with self.assertRaisesRegex(AssertionError, "must report on pull_request"):
            self.validate_source(broken, self.policy_text)

    def test_landed_formatter_remains_registered(self) -> None:
        # The formatter is archived on the accepted G. M is associated by
        # independent protected-update evidence in test_landed_rust_baselines.
        rows = [row for row in load_policy()["checks"] if row["name"] == CONTEXT_NAME]
        self.assertCountEqual([(row["workflow"], row["job"], set(row["events"])) for row in rows], [
            (producers.CI_WORKFLOW, JOB_ID, {"pull_request", "workflow_dispatch"}),
            (producers.GROUP_WORKFLOW, JOB_ID, {"merge_group"}),
        ])
        self.assertNotIn("push", load_triggers(self.workflow_text))
        group = load_workflow((ROOT / producers.GROUP_WORKFLOW).read_text())
        validate_contract(group, load_policy(), producers.GROUP_WORKFLOW)
        jobs = yaml.safe_load((ROOT / producers.GROUP_WORKFLOW).read_text())["jobs"]
        self.assertIn(JOB_ID, jobs["merge-gate"]["needs"])

    def test_exact_group_formatter_registration(self) -> None:
        source = (ROOT / producers.GROUP_WORKFLOW).read_text()
        policy = load_policy()
        validate_contract(load_workflow(source), policy, producers.GROUP_WORKFLOW)
        with self.assertRaisesRegex(AssertionError, "formatter context name drifted"):
            validate_contract(load_workflow(drop_governed_job(source)), policy, producers.GROUP_WORKFLOW)
        for old, new, reason in [
            ("  merge_group:", "  pull_request:", "must report on merge_group"),
            ("types: [checks_requested]", "types: [destroyed]", "every requested group"),
            ("--candidate-sha", "--wrong-sha", "invocation missing"),
        ]:
            broken = source.replace(old, new)
            self.assertNotEqual(source, broken)
            with self.assertRaisesRegex(AssertionError, reason):
                validate_contract(load_workflow(broken), policy, producers.GROUP_WORKFLOW)
        for key, value in [("events", ["workflow_dispatch"]), ("workflow", producers.CI_WORKFLOW)]:
            broken = copy.deepcopy(policy)
            entry = next(row for row in broken["checks"] if row["name"] == CONTEXT_NAME and row["workflow"] == producers.GROUP_WORKFLOW)
            entry[key] = value
            with self.assertRaises(AssertionError):
                validate_contract(load_workflow(source), broken, producers.GROUP_WORKFLOW)

    def test_dropping_the_governed_job_from_workflow_source_fails_closed(self) -> None:
        broken = drop_governed_job(self.workflow_text)
        self.assertNotIn(f"  {JOB_ID}:\n", broken)
        self.assertLess(len(broken), len(self.workflow_text))
        # The mutation stays surgical: the rest of the workflow is still there.
        self.assertIn("\njobs:\n", broken)
        self.assertIn("pull_request:", broken)
        with self.assertRaisesRegex(AssertionError, "formatter context name drifted"):
            self.validate_source(broken, self.policy_text)

    def test_renaming_the_governed_context_in_workflow_source_fails_closed(self) -> None:
        broken = self.workflow_text.replace(
            f"name: {CONTEXT_NAME}", "name: Rust format check", 1
        )
        self.assertNotEqual(broken, self.workflow_text)
        with self.assertRaisesRegex(AssertionError, "formatter context name drifted"):
            self.validate_source(broken, self.policy_text)

    def test_dropping_the_policy_entry_from_source_fails_closed(self) -> None:
        broken = drop_policy_entry(self.policy_text, CONTEXT_NAME)
        self.assertEqual(broken.count(f'name = "{CONTEXT_NAME}"'), self.policy_text.count(f'name = "{CONTEXT_NAME}"') - 1)
        with self.assertRaisesRegex(AssertionError, "exactly one formatter context"):
            self.validate_source(self.workflow_text, broken)

    def test_repointing_the_policy_entry_in_source_fails_closed(self) -> None:
        broken = mutate_policy_entry(
            self.policy_text, CONTEXT_NAME, f'job = "{JOB_ID}"', 'job = "rust-fmt"'
        )
        self.assertNotEqual(broken, self.policy_text)
        with self.assertRaisesRegex(AssertionError, "must name the owning job"):
            self.validate_source(self.workflow_text, broken)

    def test_promoting_the_policy_entry_in_source_fails_closed(self) -> None:
        # The advisory-before-promotion rule must bind real policy source too.
        broken = mutate_policy_entry(
            self.policy_text, CONTEXT_NAME, "required = false", "required = true"
        )
        self.assertNotEqual(broken, self.policy_text)
        with self.assertRaisesRegex(AssertionError, "remain advisory"):
            self.validate_source(self.workflow_text, broken)


def load_rust_small_workflow_text() -> str:
    return RUST_SMALL_WORKFLOW_PATH.read_text(encoding="utf-8")


def validate_rust_small_fmt_contract(workflow_text: str) -> None:
    jobs = job_bodies(workflow_text)
    missing = [job_id for job_id in RUST_SMALL_LANE_JOBS if job_id not in jobs]
    if missing:
        raise AssertionError(f"required Rust Small lane jobs missing: {missing}")

    for job_id in RUST_SMALL_LANE_JOBS:
        body = jobs[job_id]
        active_lines = active_code_lines(body)
        if not any(line.strip().strip("'\"") == FMT_COMMAND for line in active_lines):
            raise AssertionError(
                f"{job_id} must run workspace-wide {FMT_COMMAND!r}; "
                "commenting it out or deleting it is a silent revert of #12320"
            )
        active = "\n".join(active_lines)
        if "git diff --name-only" in active:
            raise AssertionError(
                f"{job_id} reintroduced changed-file narrowing around rustfmt"
            )
        if CARGO_FMT_RE.search(active) and re.search(
            r"cargo\s+fmt\b(?![^\n]*--all)", active
        ):
            raise AssertionError(
                f"{job_id} must keep cargo fmt --all; dropping --all reintroduces "
                "changed-file or crate-local narrowing"
            )
        if re.search(r"cargo\s+fmt\b[^\n]*--files\b", active):
            raise AssertionError(
                f"{job_id} must not pass --files to cargo fmt / rustfmt"
            )

    result_job = jobs.get(RUST_SMALL_RESULT_JOB)
    if not isinstance(result_job, str):
        raise AssertionError("Perl LSP Rust Small Result job is missing")
    result_active_lines = active_code_lines(result_job)
    result_active = "\n".join(result_active_lines)
    if not any(
        line.strip().startswith("python3 -m unittest") for line in result_active_lines
    ):
        raise AssertionError(
            "Perl LSP Rust Small Result must invoke the rustfmt prevention tests"
        )
    for test_file in CONTRACT_TEST_FILES:
        if test_file not in result_active:
            raise AssertionError(
                f"Perl LSP Rust Small Result must run {test_file} so a silent "
                "revert fails a required check"
            )
    prove = _named_step_body(result_job, "Prove rustfmt prevention contract")
    if re.search(r"^\s+if:", prove, re.MULTILINE):
        raise AssertionError(
            "rustfmt prevention contract must not be skipped with if: "
            "(draft-skip stays in the evaluate step, #10006)"
        )
    if "continue-on-error: true" in prove:
        raise AssertionError("rustfmt prevention contract must not continue on error")
    if "RUST_SMALL_GATE_VERDICT=draft-no-proof" not in _named_step_body(
        result_job, "Evaluate routed result"
    ):
        raise AssertionError(
            "draft-skip must remain explicit no-proof in the evaluate step (#9603)"
        )


def _named_step_body(job_text: str, step_name: str) -> str:
    marker = f"- name: {step_name}"
    start = job_text.find(marker)
    if start < 0:
        raise AssertionError(f"missing step {step_name!r}")
    rest = job_text[start + len(marker) :]
    next_step = rest.find("\n      - name:")
    return rest if next_step < 0 else rest[:next_step]


class RustSmallRequiredFmtTests(unittest.TestCase):
    def setUp(self) -> None:
        self.workflow_text = load_rust_small_workflow_text()

    def test_checked_in_rust_small_fmt_contract_holds(self) -> None:
        validate_rust_small_fmt_contract(self.workflow_text)

    def test_echo_decoy_fmt_command_fails_closed(self) -> None:
        broken = self.workflow_text.replace(
            FMT_COMMAND, f'echo "{FMT_COMMAND}"', 1
        )
        with self.assertRaisesRegex(AssertionError, "silent revert of #12320"):
            validate_rust_small_fmt_contract(broken)

    def test_fmt_command_with_or_true_fails_closed(self) -> None:
        broken = self.workflow_text.replace(FMT_COMMAND, f"{FMT_COMMAND} || true", 1)
        with self.assertRaisesRegex(AssertionError, "silent revert of #12320"):
            validate_rust_small_fmt_contract(broken)

    def test_commenting_out_one_lane_fmt_fails_closed(self) -> None:
        broken = self.workflow_text.replace(FMT_COMMAND, f"# {FMT_COMMAND}", 1)
        with self.assertRaisesRegex(AssertionError, "silent revert of #12320"):
            validate_rust_small_fmt_contract(broken)

    def test_dropping_all_flag_fails_closed(self) -> None:
        broken = self.workflow_text.replace(FMT_COMMAND, "cargo fmt -- --check", 1)
        with self.assertRaisesRegex(AssertionError, "dropping --all|silent revert"):
            validate_rust_small_fmt_contract(broken)

    def test_changed_file_narrowing_fails_closed(self) -> None:
        broken = self.workflow_text.replace(
            FMT_COMMAND,
            "cargo fmt --all -- --check --files $(git diff --name-only origin/main)",
            1,
        )
        with self.assertRaisesRegex(AssertionError, "changed-file narrowing|--files|silent revert"):
            validate_rust_small_fmt_contract(broken)

    def test_echo_decoy_unittest_invocation_fails_closed(self) -> None:
        broken = self.workflow_text.replace(
            "python3 -m unittest", 'echo "python3 -m unittest"', 1
        )
        with self.assertRaisesRegex(
            AssertionError, "must invoke the rustfmt prevention tests"
        ):
            validate_rust_small_fmt_contract(broken)

    def test_removing_result_job_test_invocation_fails_closed(self) -> None:
        broken = "\n".join(
            line
            for line in self.workflow_text.splitlines()
            if "python3 -m unittest" not in line
            and all(test_file not in line for test_file in CONTRACT_TEST_FILES)
        )
        with self.assertRaisesRegex(
            AssertionError, "must invoke the rustfmt prevention tests|must run "
        ):
            validate_rust_small_fmt_contract(broken)

    def test_skipping_the_contract_step_with_if_fails_closed(self) -> None:
        broken = self.workflow_text.replace(
            "- name: Prove rustfmt prevention contract\n        shell: bash",
            "- name: Prove rustfmt prevention contract\n        if: false\n        shell: bash",
        )
        with self.assertRaisesRegex(AssertionError, "must not be skipped with if"):
            validate_rust_small_fmt_contract(broken)


if __name__ == "__main__":
    unittest.main()

