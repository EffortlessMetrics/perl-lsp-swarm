#!/usr/bin/env python3
"""Focused falsifiers for validate_gate_enforcement_contract.py."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock
from pathlib import Path

SCRIPT = Path(__file__).with_name("validate_gate_enforcement_contract.py")
SPEC = importlib.util.spec_from_file_location("gate_enforcement_contract", SCRIPT)
assert SPEC and SPEC.loader
contract = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = contract
SPEC.loader.exec_module(contract)

WORKFLOW = """
name: CI
on:
  pull_request:
  merge_group: {}
jobs:
  pr-smoke:
    name: PR Smoke (Fast Feedback, advisory)
    if: github.event_name == 'pull_request'
    runs-on: ubuntu-latest
    continue-on-error: true
    steps: []
  compile:
    name: Compile All Targets
    runs-on: ubuntu-latest
    steps: []
  internal-helper:
    name: Internal helper
    runs-on: ubuntu-latest
    steps: []
"""


def run_git(root: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(root), *args],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()


def commit_all(root: Path, message: str = "fixture") -> None:
    if not (root / ".git").exists():
        run_git(root, "init", "-q")
        run_git(root, "config", "user.name", "Test")
        run_git(root, "config", "user.email", "test@example.invalid")
    run_git(root, "add", "-A")
    run_git(root, "commit", "-q", "--allow-empty", "-m", message)


def policy_text(
    checks: str,
    *,
    version: int = 2,
    source: str = "github-enforcement-union",
) -> str:
    return (
        f'version = {version}\nsource = "{source}"\n\n'
        + textwrap.dedent(checks).lstrip()
    )


def fixture(
    root: Path,
    checks: str,
    *,
    workflow: str = WORKFLOW,
    version: int = 2,
    source: str = "github-enforcement-union",
) -> Path:
    path = root / ".ci/policies/required-checks.toml"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        policy_text(checks, version=version, source=source),
        encoding="utf-8",
    )
    ci = root / ".github/workflows/ci.yml"
    ci.parent.mkdir(parents=True, exist_ok=True)
    ci.write_text(textwrap.dedent(workflow).lstrip(), encoding="utf-8")
    commit_all(root)
    return path


REQUIRED = """
[[checks]]
name = "Compile All Targets"
producer = "repository-job"
workflow = ".github/workflows/ci.yml"
job = "compile"
workflow_result = "propagate"
events = ["pull_request", "merge_group"]
required = true
policy_role = "required"
applicability = "always-or-scoped-noop"
enforcement = "github-ruleset"
"""

# Live repository surfaces for the #10536 A2 prerequisites. Unlike the
# fixture-based falsifiers above, the tests below read checked-in workflow
# files directly (test_rustfmt_required_workflow.py precedent) so a shape
# regression fails this lane instead of being rediscovered at ruleset
# registration time.
ROOT = Path(__file__).resolve().parents[2]
RATCHET_WORKFLOW_RELPATH = ".github/workflows/workflow-security-ratchet.yml"
RATCHET_JOB_ID = "trusted-base-ratchet"
RATCHET_CONTEXT_NAME = "Trusted-base workflow security ratchet"
MAIN_SELFCHECK_CONDITION = (
    "github.event_name == 'push' || github.event_name == 'workflow_dispatch'"
)

# Verbatim fields of the registry row proposed for post-registration landing:
# issue #10536, proposal comment 5431630603 (2026-08-26T22:01:53Z), Option A1.
# The row is intentionally absent from .ci/policies/required-checks.toml until
# owner step A2 makes its enforcement claim true (residual 1/2 in disposition
# comment 5433849110); validity against the live catalog is pinned here so the
# post-A2 reconciliation lands it verbatim instead of re-deriving it.
TRUSTED_BASE_DRAFT_ROW = {
    "name": RATCHET_CONTEXT_NAME,
    "producer": "repository-job",
    "workflow": RATCHET_WORKFLOW_RELPATH,
    "job": RATCHET_JOB_ID,
    "workflow_result": "propagate",
    "events": ["pull_request_target"],
    "required": True,
    "policy_role": "required",
    "applicability": "always-or-scoped-noop",
    "enforcement": "github-ruleset",
    # Single intentional deviation from proposal comment 5431630603: the
    # reason is phrased as post-A2 rather than asserting current live
    # enforcement, which does not exist until the owner registers the
    # context on ruleset 16664791. Every classification-relevant field is
    # verbatim; this validator ignores `reason` wording.
    "reason": (
        "Main ruleset (id 16664791) will require the trusted-base workflow "
        "security ratchet before merge once registration A2 executes (#10536), "
        "closing the gap where workflow-touching dependency PRs cannot land "
        "while pin rotation creates new baseline findings."
    ),
}

RESOLVER_STEP = "Resolve trusted-base scope"
CHECKOUT_STEP = "Checkout exact trusted base authority"
IMPORT_STEP = "Import exact PR head as inert Git data"
EVALUATOR_PROOF_STEP = "Prove trusted evaluator before use"
RATCHET_CHECK_STEP = "Reject new findings against the trusted base baseline"
BASELINE_VALIDATE_STEP = "Reject stale, pre-seeded, or tampered candidate baseline"
RECEIPT_UPLOAD_STEP = "Upload authoritative ratchet receipts"

EXPECTED_JOB_STEPS = (
    RESOLVER_STEP,
    CHECKOUT_STEP,
    IMPORT_STEP,
    EVALUATOR_PROOF_STEP,
    RATCHET_CHECK_STEP,
    BASELINE_VALIDATE_STEP,
    RECEIPT_UPLOAD_STEP,
)
# Scan-path steps only execute while the run is still healthy.
GUARDED_STEPS = (
    CHECKOUT_STEP,
    IMPORT_STEP,
    EVALUATOR_PROOF_STEP,
    RATCHET_CHECK_STEP,
    BASELINE_VALIDATE_STEP,
)
UPLOAD_GUARD = "${{ !cancelled() && env.SCOPED_NOOP != 'true' }}"


def _repo_text(relative: str) -> str:
    return ROOT.joinpath(*relative.split("/")).read_text(encoding="utf-8")


_LIVE_CATALOG: tuple[dict, dict] | None = None


def _live_catalog() -> tuple[dict, dict]:
    """Build the real workflow catalog and producer index once per process.

    The catalog parses each tracked workflow; share it across live tests.
    """
    global _LIVE_CATALOG
    if _LIVE_CATALOG is None:
        workflows = contract.read_workflow_catalog(ROOT)
        _LIVE_CATALOG = (workflows, contract.build_producer_index(workflows))
    return _LIVE_CATALOG


def _split_steps(job_block_lines: list[str]) -> dict[str, str]:
    """Map each step's `name:` value to its chunk text.

    The boundary is the repo-standard `- name: ` list item at six-space
    indent inside a job block; anything above that indentation belongs to the
    next chunk. Drift to another layout must fail this helper loudly rather
    than pass vacuously.
    """
    starts: list[tuple[int, str]] = []
    for index, line in enumerate(job_block_lines):
        if line.startswith("      - name: "):
            starts.append((index, line[len("      - name: ") :].strip()))
    if [name for _, name in starts] != list(EXPECTED_JOB_STEPS):
        raise AssertionError(
            "trusted-base-ratchet steps drifted from pinned inventory: "
            f"{[name for _, name in starts]!r}"
        )
    chunks: dict[str, str] = {}
    for position, (start, name) in enumerate(starts):
        end = starts[position + 1][0] if position + 1 < len(starts) else len(
            job_block_lines
        )
        chunks[name] = "\n".join(job_block_lines[start:end])
    return chunks


def _job_direct_children(job_block_lines: list[str]) -> list[str]:
    children: list[str] = []
    for line in job_block_lines[1:]:
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        if indent < 4:
            break
        if indent == 4 and ":" in line:
            children.append(line.strip().split(":", 1)[0].strip().strip("'\""))
    return children


class WorkflowCatalogCheckoutTests(unittest.TestCase):

    def test_split_workflows_reserve_each_check_name_for_its_executing_phase(self) -> None:
        workflows = contract.read_workflow_catalog(SCRIPT.parents[2])
        admission = workflows[".github/workflows/ci.yml"]
        group = workflows[".github/workflows/ci-group.yml"]
        self.assertEqual(admission.events, {"pull_request", "workflow_dispatch"})
        self.assertEqual(group.events, {"merge_group"})
        manual = ("github.event_name == 'workflow_dispatch' && inputs.run_pr_fast == true && "
                  "needs.draft-pr-check.outputs.run_ci == 'true' && "
                  "needs.preflight-latest-check.outputs.is_latest == 'true'")
        # The group caller has no dispatch inputs. Its inactive PR Smoke job
        # keeps the explicit manual event guard, which a group cannot satisfy.
        inactive_manual = manual.replace("inputs.run_pr_fast == true && ", "")
        on_group = "github.event_name == 'merge_group'"
        for job_id, context, owner, inactive, guard in (
            ("pr-smoke", "PR Smoke (Fast Feedback, advisory)", admission, group, manual),
            ("public-api-pr", "Public API Surface (facade PR)", group, admission, on_group),
            ("semver-pr", "Semver Compatibility (facade PR)", group, admission, on_group),
        ):
            with self.subTest(job=job_id):
                active_job, skipped_job = owner.jobs[job_id], inactive.jobs[job_id]
                self.assertEqual(active_job.name, context)
                self.assertTrue(active_job.name_static and skipped_job.name_static)
                self.assertNotEqual(skipped_job.name, context)
                # A rename must never conceal a second runnable job or let a
                # skipped declaration stand in for the executable producer.
                self.assertEqual(active_job.condition, guard)
                self.assertEqual(skipped_job.condition, inactive_manual if job_id == "pr-smoke" else guard)

    def test_sparse_checkout_must_materialize_every_tracked_workflow(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, REQUIRED)
            extra = ".github/workflows/maintenance.yaml"
            (root / extra).write_text("on: schedule\njobs: {}\n", encoding="utf-8")
            commit_all(root)
            # A legitimate partial checkout is clean, but is not a complete catalog.
            run_git(root, "sparse-checkout", "set", "--no-cone",
                    "/.ci/", "/.github/workflows/ci.yml")
            self.assertFalse((root / extra).exists())
            self.assertEqual(run_git(root, "status", "--porcelain"), "")
            with self.assertRaisesRegex(ValueError, r"missing.*maintenance\.yaml"):
                contract.validate(root, policy)
            run_git(root, "sparse-checkout", "disable")
            self.assertEqual(contract.validate(root, policy)["status"], "SUCCESS")

    def test_catalog_checks_membership_once_and_preserves_file_scope(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fixture(root, REQUIRED)
            workflows = root / ".github/workflows"
            (workflows / "subdir").mkdir()
            expected = ["ci.yml", "nightly report.yaml"]
            if os.name == "posix":
                # Git -z distinguishes line breaks in legal POSIX filenames.
                expected.extend(["a\rb.yml", "a\nb.yml"])
            for name in [*expected[1:], "subdir/not-a-workflow.yml", "README.md"]:
                (workflows / name).write_text("on: schedule\njobs: {}\n", encoding="utf-8")
            commit_all(root)
            with mock.patch.object(contract, "_git", wraps=contract._git) as git:
                catalog = contract.read_workflow_catalog(root)
            self.assertEqual(set(catalog), {f".github/workflows/{name}" for name in expected})
            self.assertEqual(git.call_count, 1)
            (workflows / "scratch.yaml").write_text("on: push\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, r"not tracked by git.*scratch\.yaml"):
                contract.read_workflow_catalog(root)


class ReadyResultPublisherTests(unittest.TestCase):
    """Exercise the real protected caller and both registered Result producers."""

    def validate_source(self, edit, duplicate=False):
        root = SCRIPT.parents[2]
        ready = contract.READY_WORKFLOW
        group = ".github/workflows/ci-group.yml"
        text = (root / ready).read_text()
        changed = edit(text)
        policy = (root / ".ci/policies/required-checks.toml").read_text()
        rows = [part for part in policy.split("[[checks]]")[1:]
                if part.lstrip().startswith('name = "Perl LSP CI Result"')]
        self.assertEqual(len(rows), 2)
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            for path, body in [(group, (root / group).read_text()), (ready, changed)]:
                dest = repo / path
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_text(body)
            if duplicate:
                (repo / ".github/workflows/duplicate.yml").write_text(changed)
            dest = repo / "policy.toml"
            dest.write_text(policy_text("".join("[[checks]]" + row for row in rows)))
            commit_all(repo)
            return contract.validate(repo, dest)

    def test_allowed_pair_is_disjoint_on_actual_phase_events(self):
        result = self.validate_source(lambda x: x)
        self.assertEqual("SUCCESS", result["status"], result["findings"])
        self.assertEqual(result["live_enforcement_status"], "NOT_PROVEN")

    def test_registered_ready_job_cannot_expose_a_skipped_or_dispatched_result(self):
        cases = [
            ("name: " + contract.READY_NAME_EXPRESSION, "name: Perl LSP CI Result"),
            ("'Queue admission (inactive)'", "'Perl LSP CI Result'"),
            ("if: " + contract.READY_GUARD, "if: false"),
            ("if: " + contract.READY_GUARD, "if: " + contract.READY_GUARD + " && false"),
            ("if: " + contract.READY_GUARD, "needs: previous\n    if: " + contract.READY_GUARD),
            ("if: " + contract.READY_GUARD, "continue-on-error: true\n    if: " + contract.READY_GUARD),
            ("  pull_request:", "  workflow_dispatch: {}\n  pull_request:"),
            ("  pull_request:", "  pull_request_target:"),
        ]
        for before, after in cases:
            with self.subTest(change=after):
                def mutate(source):
                    self.assertIn(before, source)
                    return source.replace(before, after, 1)
                result = self.validate_source(mutate)
                self.assertIn("invalid_ready_publisher", [finding["code"] for finding in result["findings"]])

    def test_similarly_named_job_elsewhere_cannot_share_the_context(self):
        result = self.validate_source(lambda s: s, duplicate=True)
        codes = {finding["code"] for finding in result["findings"]}
        self.assertIn("duplicate_emitted_context", codes)
        self.assertIn("unverified_ready_name_expression", codes)


class TrustedBaseRatchetRequiredShapeTests(unittest.TestCase):
    """Live-catalog falsifiers binding the #10536 residual (#12845 follow-up).

    Owner registration step A2 requires the proposed required context to
    satisfy ``applicability == always-or-scoped-noop``, which pins
    ``condition_class == always`` on the emitting job. These tests keep the
    three surfaces honest together: the real workflow, this validator's
    classification, and the deferred verbatim [[checks]] row.
    """

    def setUp(self) -> None:
        self.workflows, self.producers = _live_catalog()
        self.ratchet = self.workflows[RATCHET_WORKFLOW_RELPATH]
        self.job = self.ratchet.jobs[RATCHET_JOB_ID]
        lines = _repo_text(RATCHET_WORKFLOW_RELPATH).splitlines()
        start = lines.index(f"  {RATCHET_JOB_ID}:")
        end = lines.index("  main-selfcheck:")
        self.job_block = lines[start:end]

    def test_legacy_pr_target_registration_is_rejected_after_queue_cutover(self) -> None:
        findings, mapped = contract.validate_context(
            TRUSTED_BASE_DRAFT_ROW,
            self.workflows,
            self.producers,
        )
        self.assertTrue(findings)
        self.assertTrue(mapped)

    def test_emitting_job_is_unconditionally_reachable(self) -> None:
        self.assertIsNone(
            self.job.condition,
            "job-level event gate returned; applicability filtering must stay in-job",
        )
        self.assertEqual("always", self.job.condition_class)
        self.assertFalse(self.job.continue_on_error)
        self.assertTrue(self.job.continue_static)

    def test_context_identity_is_unique_and_static(self) -> None:
        self.assertEqual(RATCHET_CONTEXT_NAME, self.job.name)
        self.assertTrue(self.job.name_static)
        self.assertNotIn("pull_request_target", self.producers.get(RATCHET_CONTEXT_NAME, {}))
        self.assertIn("workflow_call", self.ratchet.events)

    def test_native_queue_cutover_has_no_automatic_pr_target_subscription(self) -> None:
        self.assertNotIn("pull_request_target", self.ratchet.events)

    def test_all_filtering_resolves_in_job_not_at_job_level(self) -> None:
        children = _job_direct_children(self.job_block)
        self.assertNotIn("if", children)
        steps = _split_steps(self.job_block)
        self.assertNotIn("if:", steps[RESOLVER_STEP])
        for name in GUARDED_STEPS:
            self.assertIn(
                "if: env.SCOPED_NOOP != 'true'",
                steps[name],
                f"step {name!r} lost its scoped guard",
            )

    def test_receipt_upload_survives_scan_failure(self) -> None:
        """A bare non-status `if` gets an implicit `success()` prefix.

        The receipt upload must keep an explicit status function so failing
        validation steps still upload their diagnostic receipts; this also
        keeps the scoped-noop skip for runs that never scanned.
        """
        chunks = _split_steps(self.job_block)
        self.assertIn(
            f"if: {UPLOAD_GUARD}",
            chunks[RECEIPT_UPLOAD_STEP],
        )

    def test_scope_resolver_delegates_non_pr_events_via_env_indirection(self) -> None:
        steps = _split_steps(self.job_block)
        resolver = steps[RESOLVER_STEP]
        self.assertIn('EVENT_NAME: ${{ github.event_name }}', resolver)
        self.assertEqual(1, resolver.count("${{"))
        self.assertIn('"$EVENT_NAME" != "pull_request_target"', resolver)
        self.assertIn("SCOPED_NOOP=true", resolver)
        # Delegation target must remain real: main-selfcheck still owns
        # push / workflow_dispatch validation of the trusted base.
        sibling = self.ratchet.jobs["main-selfcheck"]
        self.assertEqual(MAIN_SELFCHECK_CONDITION, sibling.condition)
        self.assertIn("push", self.ratchet.events)

    def test_reintroduced_job_level_event_gate_reddens_the_draft_row(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            workflow_dir = root / ".github/workflows"
            workflow_dir.mkdir(parents=True)
            regressed = _repo_text(RATCHET_WORKFLOW_RELPATH).replace(
                f"  {RATCHET_JOB_ID}:\n",
                f"  {RATCHET_JOB_ID}:\n"
                "    if: github.event_name == 'pull_request_target'\n",
                1,
            )
            (workflow_dir / "workflow-security-ratchet.yml").write_text(
                regressed, encoding="utf-8"
            )
            commit_all(root, "regression fixture")
            workflows = contract.read_workflow_catalog(root)
            job = workflows[RATCHET_WORKFLOW_RELPATH].jobs[RATCHET_JOB_ID]
            self.assertEqual("conditional", job.condition_class)
            findings, _ = contract.validate_context(
                TRUSTED_BASE_DRAFT_ROW,
                workflows,
                contract.build_producer_index(workflows),
            )
        self.assertIn(
            "applicability_mismatch",
            {finding.code for finding in findings},
        )


class ContractTests(unittest.TestCase):
    def test_truthful_advisory_and_required_mappings_pass(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                """
                [[checks]]
                name = "PR Smoke (Fast Feedback, advisory)"
                producer = "repository-job"
                workflow = ".github/workflows/ci.yml"
                job = "pr-smoke"
                workflow_result = "continue"
                events = ["pull_request"]
                required = false
                policy_role = "advisory"
                applicability = "conditional"
                enforcement = "neither"

                """
                + REQUIRED,
            )
            result = contract.validate(root, policy)
        self.assertEqual("SUCCESS", result["status"])
        self.assertEqual(2, result["mapped_jobs"])

    def test_required_repository_context_requires_job_mapping(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                """
                [[checks]]
                name = "Compile All Targets"
                producer = "repository-job"
                workflow = ".github/workflows/ci.yml"
                workflow_result = "propagate"
                events = ["pull_request"]
                required = true
                policy_role = "required"
                applicability = "always-or-scoped-noop"
                enforcement = "github-ruleset"
                """,
            )
            result = contract.validate(root, policy)
        self.assertIn(
            "required_context_unmapped",
            {finding["code"] for finding in result["findings"]},
        )

    def test_required_context_cannot_continue_on_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                """
                [[checks]]
                name = "PR Smoke (Fast Feedback, advisory)"
                producer = "repository-job"
                workflow = ".github/workflows/ci.yml"
                job = "pr-smoke"
                workflow_result = "propagate"
                events = ["pull_request"]
                required = true
                policy_role = "required"
                applicability = "conditional"
                enforcement = "github-ruleset"
                """,
            )
            result = contract.validate(root, policy)
        self.assertIn(
            "workflow_result_mismatch",
            {finding["code"] for finding in result["findings"]},
        )

    def test_absent_commented_and_dynamic_continue_on_error_are_not_conflated(self) -> None:
        for value in ("# rationale", "${{ matrix.continue }}"):
            workflow = WORKFLOW.replace(
                "continue-on-error: true",
                f"continue-on-error: {value}",
            )
            with self.subTest(value=value), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                policy = fixture(
                    root,
                    """
                    [[checks]]
                    name = "PR Smoke (Fast Feedback, advisory)"
                    producer = "repository-job"
                    workflow = ".github/workflows/ci.yml"
                    job = "pr-smoke"
                    workflow_result = "continue"
                    events = ["pull_request"]
                    required = false
                    policy_role = "advisory"
                    applicability = "conditional"
                    enforcement = "neither"
                    """,
                    workflow=workflow,
                )
                result = contract.validate(root, policy)
            self.assertIn(
                "job_continue_on_error_not_static",
                {finding["code"] for finding in result["findings"]},
            )

    def test_quoted_job_control_keys_are_parsed(self) -> None:
        workflow = WORKFLOW.replace(
            "    if: github.event_name == 'pull_request'",
            '    "if": false',
        ).replace(
            "    continue-on-error: true",
            '    "continue-on-error": true',
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                """
                [[checks]]
                name = "PR Smoke (Fast Feedback, advisory)"
                producer = "repository-job"
                workflow = ".github/workflows/ci.yml"
                job = "pr-smoke"
                workflow_result = "propagate"
                events = ["pull_request"]
                required = true
                policy_role = "required"
                applicability = "conditional"
                enforcement = "github-ruleset"
                """,
                workflow=workflow,
            )
            result = contract.validate(root, policy)
        codes = {finding["code"] for finding in result["findings"]}
        self.assertIn("job_unreachable", codes)
        self.assertIn("workflow_result_mismatch", codes)

    def test_constant_false_compound_condition_is_unreachable(self) -> None:
        for condition in (
            "${{ false && github.event_name == 'pull_request' }}",
            "${{ github.event_name == 'pull_request' && false }}",
            "${{ false || false }}",
            "${{ (false) && github.event_name == 'pull_request' }}",
            "${{ false || (false && github.event_name == 'push') }}",
        ):
            workflow = WORKFLOW.replace(
                "  compile:\n    name: Compile All Targets\n",
                f"  compile:\n    name: Compile All Targets\n    if: {condition}\n",
            )
            with self.subTest(condition=condition), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                policy = fixture(root, REQUIRED, workflow=workflow)
                result = contract.validate(root, policy)
            self.assertIn(
                "job_unreachable",
                {finding["code"] for finding in result["findings"]},
            )

    def test_context_dependent_conditions_are_not_folded_to_unreachable(self) -> None:
        """Constant folding must not over-reach and falsely block a live gate.

        Each expression depends on context this bounded parser does not
        evaluate, so it must stay `conditional` rather than becoming `never`.
        The label case is the discriminating one: a `false` substring inside a
        quoted string is not a boolean literal.
        """
        for condition in (
            "${{ github.event_name == 'pull_request' }}",
            "${{ false || github.event_name == 'push' }}",
            "${{ github.a && github.b }}",
            "${{ !cancelled() }}",
            "${{ contains(github.event.pull_request.labels.*.name, 'ci:false') }}",
        ):
            with self.subTest(condition=condition):
                self.assertEqual("conditional", contract._condition_class(condition))

    def test_advisory_role_cannot_claim_required_enforcement(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                """
                [[checks]]
                name = "PR Smoke (Fast Feedback, advisory)"
                producer = "repository-job"
                workflow = ".github/workflows/ci.yml"
                job = "pr-smoke"
                workflow_result = "continue"
                events = ["pull_request"]
                required = true
                policy_role = "advisory"
                applicability = "conditional"
                enforcement = "github-ruleset"
                """,
            )
            result = contract.validate(root, policy)
        codes = {finding["code"] for finding in result["findings"]}
        self.assertIn("role_required_mismatch", codes)
        self.assertIn("nonrequired_claims_github_enforcement", codes)

    def test_mapped_name_must_match_static_job_name(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                """
                [[checks]]
                name = "PR Smoke"
                producer = "repository-job"
                workflow = ".github/workflows/ci.yml"
                job = "pr-smoke"
                workflow_result = "continue"
                events = ["pull_request"]
                required = false
                policy_role = "advisory"
                applicability = "conditional"
                enforcement = "neither"
                """,
            )
            result = contract.validate(root, policy)
        self.assertIn(
            "context_name_mismatch",
            {finding["code"] for finding in result["findings"]},
        )

    def test_absent_job_name_uses_static_job_id(self) -> None:
        workflow = WORKFLOW.replace("    name: Compile All Targets\n", "")
        policy_value = REQUIRED.replace(
            'name = "Compile All Targets"',
            'name = "compile"',
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, policy_value, workflow=workflow)
            result = contract.validate(root, policy)
        self.assertEqual("SUCCESS", result["status"])

    def test_unlisted_internal_job_does_not_become_merge_policy(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, REQUIRED)
            result = contract.validate(root, policy)
        self.assertEqual("SUCCESS", result["status"])

    def test_condition_and_event_claims_are_verified(self) -> None:
        workflow = WORKFLOW.replace(
            "  merge_group: {}\n",
            "  merge_group:\n    paths: [\"src/**\"]\n",
        ).replace(
            "  compile:\n    name: Compile All Targets\n",
            "  compile:\n    name: Compile All Targets\n    if: false\n",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, REQUIRED, workflow=workflow)
            result = contract.validate(root, policy)
        codes = {finding["code"] for finding in result["findings"]}
        self.assertIn("job_unreachable", codes)
        self.assertIn("required_event_path_filtered", codes)

    def test_conditional_applicability_must_match_observed_job_condition(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                REQUIRED.replace(
                    'applicability = "always-or-scoped-noop"',
                    'applicability = "conditional"',
                ),
            )
            result = contract.validate(root, policy)
        self.assertIn(
            "applicability_mismatch",
            {finding["code"] for finding in result["findings"]},
        )

    def test_workflow_path_rejects_parent_traversal_and_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                REQUIRED.replace(
                    'workflow = ".github/workflows/ci.yml"',
                    'workflow = "../outside.yml"',
                ),
            )
            result = contract.validate(root, policy)
        self.assertIn(
            "workflow_missing",
            {finding["code"] for finding in result["findings"]},
        )

        if hasattr(os, "symlink"):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                policy = fixture(root, REQUIRED)
                outside = root / "outside.yml"
                outside.write_text(
                    textwrap.dedent(WORKFLOW).lstrip(),
                    encoding="utf-8",
                )
                link = root / ".github/workflows/ci.yml"
                link.unlink()
                link.symlink_to(outside)
                commit_all(root, "symlink")
                with self.assertRaisesRegex(ValueError, "traverses a symlink"):
                    contract.validate(root, policy)

    def test_duplicate_static_emitter_is_detected_even_when_unlisted(self) -> None:
        workflow = WORKFLOW.replace(
            "  internal-helper:\n    name: Internal helper\n",
            "  internal-helper:\n    name: Compile All Targets\n",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, REQUIRED, workflow=workflow)
            result = contract.validate(root, policy)
        self.assertIn(
            "duplicate_emitted_context",
            {finding["code"] for finding in result["findings"]},
        )

    def test_disjoint_event_producers_are_registered_without_collision(self) -> None:
        base_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  pull_request:",
        )
        second_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  merge_group: {}",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                REQUIRED.replace(
                    '["pull_request", "merge_group"]',
                    '["pull_request"]',
                )
                + REQUIRED.replace(
                    'workflow = ".github/workflows/ci.yml"',
                    'workflow = ".github/workflows/queue.yml"',
                ).replace(
                    '["pull_request", "merge_group"]',
                    '["merge_group"]',
                ),
                workflow=base_workflow,
            )
            (root / ".github/workflows/queue.yml").write_text(
                second_workflow,
                encoding="utf-8",
            )
            commit_all(root, "disjoint queue producer")
            result = contract.validate(root, policy)
        self.assertEqual("SUCCESS", result["status"], result["findings"])
        self.assertEqual(2, result["mapped_jobs"])

    def test_one_producer_may_emit_non_ledger_events_without_a_duplicate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                REQUIRED.replace('["pull_request", "merge_group"]', '["pull_request"]'),
            )
            result = contract.validate(root, policy)
        self.assertEqual("SUCCESS", result["status"], result["findings"])

    def test_two_registered_producers_cannot_share_an_unregistered_event(self) -> None:
        base_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  pull_request:\n  push: {}",
        )
        second_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  merge_group:\n  push: {}",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                REQUIRED.replace(
                    '["pull_request", "merge_group"]',
                    '["pull_request"]',
                )
                + REQUIRED.replace(
                    'workflow = ".github/workflows/ci.yml"',
                    'workflow = ".github/workflows/queue.yml"',
                ).replace(
                    '["pull_request", "merge_group"]',
                    '["merge_group"]',
                ),
                workflow=base_workflow,
            )
            (root / ".github/workflows/queue.yml").write_text(
                second_workflow,
                encoding="utf-8",
            )
            commit_all(root, "registered producers share an unregistered event")
            result = contract.validate(root, policy)
        self.assertEqual("BLOCKED", result["status"])
        self.assertIn(
            "duplicate_emitted_context",
            {finding["code"] for finding in result["findings"]},
        )

    def test_cross_event_producer_must_be_registered(self) -> None:
        base_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  pull_request:",
        )
        second_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  merge_group: {}",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                REQUIRED.replace('["pull_request", "merge_group"]', '["pull_request"]'),
                workflow=base_workflow,
            )
            (root / ".github/workflows/queue.yml").write_text(
                second_workflow,
                encoding="utf-8",
            )
            commit_all(root, "unregistered queue producer")
            result = contract.validate(root, policy)
        self.assertEqual("BLOCKED", result["status"])
        self.assertIn(
            "unregistered_emitted_context",
            {finding["code"] for finding in result["findings"]},
        )

    def test_same_event_duplicate_still_fails_with_two_policy_rows(self) -> None:
        base_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  pull_request:",
        )
        second_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  merge_group: {}",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                REQUIRED.replace(
                    '["pull_request", "merge_group"]',
                    '["pull_request"]',
                )
                + REQUIRED.replace(
                    'workflow = ".github/workflows/ci.yml"',
                    'workflow = ".github/workflows/queue.yml"',
                ).replace(
                    '["pull_request", "merge_group"]',
                    '["merge_group"]',
                ),
                workflow=base_workflow,
            )
            (root / ".github/workflows/queue.yml").write_text(
                second_workflow.replace("on:\n  merge_group: {}", "on:\n  pull_request:\n  merge_group: {}"),
                encoding="utf-8",
            )
            commit_all(root, "same-event duplicate producer")
            result = contract.validate(root, policy)
        self.assertEqual("BLOCKED", result["status"])
        codes = {finding["code"] for finding in result["findings"]}
        self.assertIn("duplicate_emitted_context", codes)

    def test_duplicate_policy_registration_on_one_event_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, REQUIRED + REQUIRED)
            result = contract.validate(root, policy)
        self.assertEqual("BLOCKED", result["status"])
        self.assertIn("duplicate_context", {finding["code"] for finding in result["findings"]})

    def test_external_producer_is_explicit_and_has_no_repository_job(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                """
                [[checks]]
                name = "codecov/patch"
                producer = "external"
                workflow = "codecov"
                required = false
                policy_role = "informational"
                applicability = "conditional"
                enforcement = "neither"
                """,
            )
            result = contract.validate(root, policy)
        self.assertEqual("SUCCESS", result["status"])
        self.assertEqual(0, result["mapped_jobs"])

    def test_receipt_is_bound_to_repo_policy_workflows_and_contexts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, REQUIRED)
            result = contract.validate(root, policy)
            repository_sha = run_git(root, "rev-parse", "HEAD")
            policy_digest = hashlib.sha256(policy.read_bytes()).hexdigest()
            workflow = root / ".github/workflows/ci.yml"
            workflow_digest = hashlib.sha256(workflow.read_bytes()).hexdigest()
        self.assertEqual(repository_sha, result["subjects"]["repository_sha"])
        self.assertFalse(result["subjects"]["repository_dirty"])
        self.assertEqual(
            policy_digest,
            result["subjects"]["policy"]["sha256"],
        )
        self.assertIn(
            {".github/workflows/ci.yml": workflow_digest},
            [
                {entry["path"]: entry["sha256"]}
                for entry in result["subjects"]["workflow_catalog"]
            ],
        )
        self.assertRegex(result["subject_sha256"], r"^[0-9a-f]{64}$")

    def test_unsupported_policy_version_and_source_are_not_proven(self) -> None:
        for version, source in (
            (3, "github-enforcement-union"),
            (2, "copied-list"),
        ):
            with (
                self.subTest(version=version, source=source),
                tempfile.TemporaryDirectory() as tmp,
            ):
                root = Path(tmp)
                policy = fixture(
                    root,
                    REQUIRED,
                    version=version,
                    source=source,
                )
                with self.assertRaisesRegex(ValueError, "unsupported policy"):
                    contract.validate(root, policy)

    def test_bad_policy_writes_not_proven_receipt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".github/workflows").mkdir(parents=True)
            (root / ".github/workflows/ci.yml").write_text(
                textwrap.dedent(WORKFLOW).lstrip(),
                encoding="utf-8",
            )
            bad = root / ".ci/policies/required-checks.toml"
            bad.parent.mkdir(parents=True)
            bad.write_text("[[checks]\n", encoding="utf-8")
            commit_all(root)
            receipt = root / "receipt.json"
            status = contract.main(
                [
                    "--root",
                    str(root),
                    "--policy",
                    str(bad),
                    "--receipt",
                    str(receipt),
                ]
            )
            payload = json.loads(receipt.read_text(encoding="utf-8"))
        self.assertEqual(1, status)
        self.assertEqual("NOT_PROVEN", payload["status"])
        self.assertEqual("NOT_PROVEN", payload["live_enforcement_status"])
        self.assertIsNone(payload["subject_sha256"])

    def test_empty_checks_collection_fails_closed(self) -> None:
        """An explicit `checks = []` must not report a vacuous SUCCESS.

        A prior version of the validator only checked
        ``isinstance(contexts, list)`` and accepted an empty list,
        producing ``status: SUCCESS`` with zero contexts validated and a
        real bound ``subject_sha256`` -- the exact dishonest vacuous-pass
        class this contract exists to eliminate.
        """
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, "checks = []\n")
            with self.assertRaisesRegex(ValueError, "at least one"):
                contract.validate(root, policy)

    def test_empty_checks_collection_writes_not_proven_receipt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, "checks = []\n")
            receipt = root / "receipt.json"
            status = contract.main(
                [
                    "--root",
                    str(root),
                    "--policy",
                    str(policy),
                    "--receipt",
                    str(receipt),
                ]
            )
            payload = json.loads(receipt.read_text(encoding="utf-8"))
        self.assertEqual(1, status)
        self.assertNotEqual("SUCCESS", payload["status"])
        self.assertEqual(0, payload["contexts"])

    def test_empty_events_list_fails_closed(self) -> None:
        """A repository-job context with `events = []` must not silently
        skip event-reachability checks. The same empty-collection hole
        exists in this sibling per-context list; it must fail closed with
        a named finding rather than a silent no-op.
        """
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                REQUIRED.replace(
                    'events = ["pull_request", "merge_group"]',
                    "events = []",
                ),
            )
            result = contract.validate(root, policy)
        self.assertEqual("BLOCKED", result["status"])
        self.assertIn(
            "invalid_events",
            {finding["code"] for finding in result["findings"]},
        )

    def test_unknown_context_field_fails_closed_with_actionable_identity(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(
                root,
                REQUIRED.replace(
                    'enforcement = "github-ruleset"',
                    'enforcement = "github-ruleset"\nenforcemnt = "github-branch-protection"',
                ),
            )
            result = contract.validate(root, policy)
        finding = next(
            finding
            for finding in result["findings"]
            if finding["code"] == "unknown_context_field"
        )
        self.assertEqual("BLOCKED", result["status"])
        self.assertEqual("Compile All Targets", finding["subject"])
        self.assertIn("enforcemnt", finding["message"])

    def test_context_source_order_does_not_move_semantic_subject(self) -> None:
        advisory = """
        [[checks]]
        name = "codecov/patch"
        producer = "external"
        workflow = "codecov"
        required = false
        policy_role = "informational"
        applicability = "conditional"
        enforcement = "neither"
        reason = "External telemetry is not merge authority."
        """
        with (
            tempfile.TemporaryDirectory() as left_tmp,
            tempfile.TemporaryDirectory() as right_tmp,
        ):
            left_root = Path(left_tmp)
            right_root = Path(right_tmp)
            left = contract.validate(
                left_root,
                fixture(left_root, advisory + REQUIRED),
            )
            right = contract.validate(
                right_root,
                fixture(right_root, REQUIRED + advisory),
            )
        self.assertEqual("SUCCESS", left["status"])
        self.assertEqual("SUCCESS", right["status"])
        self.assertEqual(left["semantic_subject"], right["semantic_subject"])
        self.assertEqual(left["subject_sha256"], right["subject_sha256"])
        self.assertNotEqual(
            left["subjects"]["policy"]["sha256"],
            right["subjects"]["policy"]["sha256"],
        )
        self.assertNotEqual(
            left["exact_source_sha256"],
            right["exact_source_sha256"],
        )

    def test_same_name_event_registrations_have_order_independent_subjects(self) -> None:
        base_policy = REQUIRED.replace('["pull_request", "merge_group"]', '["pull_request"]')
        queue_policy = REQUIRED.replace(
            'workflow = ".github/workflows/ci.yml"',
            'workflow = ".github/workflows/queue.yml"',
        ).replace('["pull_request", "merge_group"]', '["merge_group"]')
        base_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  pull_request:",
        )
        queue_workflow = WORKFLOW.replace(
            "on:\n  pull_request:\n  merge_group: {}",
            "on:\n  merge_group: {}",
        )
        with (
            tempfile.TemporaryDirectory() as left_tmp,
            tempfile.TemporaryDirectory() as right_tmp,
        ):
            roots = [Path(left_tmp), Path(right_tmp)]
            policies = [base_policy + queue_policy, queue_policy + base_policy]
            results = []
            for root, policy_text in zip(roots, policies, strict=True):
                policy = fixture(root, policy_text, workflow=base_workflow)
                (root / ".github/workflows/queue.yml").write_text(
                    queue_workflow,
                    encoding="utf-8",
                )
                commit_all(root, "same-name event registrations")
                results.append(contract.validate(root, policy))
        left, right = results
        self.assertEqual("SUCCESS", left["status"], left["findings"])
        self.assertEqual("SUCCESS", right["status"], right["findings"])
        self.assertEqual(left["semantic_subject"], right["semantic_subject"])
        self.assertEqual(left["subject_sha256"], right["subject_sha256"])

    def test_binding_movement_changes_semantic_subject(self) -> None:
        bound = REQUIRED.replace(
            'enforcement = "github-ruleset"',
            'enforcement = "github-ruleset"\nruleset_integration_id = 15368',
        )
        with (
            tempfile.TemporaryDirectory() as left_tmp,
            tempfile.TemporaryDirectory() as right_tmp,
        ):
            left_root = Path(left_tmp)
            right_root = Path(right_tmp)
            left = contract.validate(left_root, fixture(left_root, REQUIRED))
            right = contract.validate(right_root, fixture(right_root, bound))
        self.assertEqual("SUCCESS", left["status"])
        self.assertEqual("SUCCESS", right["status"])
        self.assertNotEqual(left["subject_sha256"], right["subject_sha256"])



class QualificationSourceTests(unittest.TestCase):
    """Opt-in staged source shape, not runtime qualification admission."""

    def run_source(self, workflow: str, selected: str = '.github/workflows/ci.yml'):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fixture(root, REQUIRED.replace('["pull_request", "merge_group"]', '["workflow_dispatch"]'),
                    workflow=workflow)
            result = subprocess.run(
                [sys.executable, str(SCRIPT), '--root', str(root), '--json',
                 '--qualification-source', selected], capture_output=True, text=True, timeout=10)
            self.assertNotEqual(result.returncode, 2, result.stderr)
            return result.returncode, json.loads(result.stdout)

    @staticmethod
    def source(on: str = 'on:\n  workflow_dispatch: {}', extra: str = '') -> str:
        return f'''name: qualification rehearsal
{on}
jobs:
  compile:
    name: Compile All Targets
    runs-on: ubuntu-latest
    steps: []
{extra}'''

    def test_explicit_dispatch_source_is_only_static_success(self):
        code, result = self.run_source(self.source())
        self.assertEqual(code, 0)
        self.assertEqual(result['qualification_status'], 'NOT_PROVEN')
        self.assertEqual(result['qualification_sources'], ['.github/workflows/ci.yml'])

    def test_ordinary_pr_draft_readiness_push_and_merge_roots_refuse(self):
        for event in ('pull_request', 'pull_request_target', 'push', 'merge_group',
                      'workflow_run', 'workflow_call', 'schedule', 'unknown_event'):
            with self.subTest(event=event):
                code, result = self.run_source(self.source(
                    'on:\n  workflow_dispatch: {}\n  ' + event + ': {}'))
                self.assertEqual(code, 1)
                self.assertIn('qualification_automatic_entry', {x['code'] for x in result['findings']})

    def test_comment_cannot_hide_lifecycle_entry(self):
        events, _ = contract._parse_events(
            'on:\n  workflow_dispatch: {}\n# comment\n  pull_request:\n    types: [synchronize, ready_for_review]\njobs:'.splitlines())
        self.assertIn('pull_request', events)
        code, result = self.run_source(self.source(
            'on:\n  workflow_dispatch: {}\n# comment\n  pull_request:\n    types: [synchronize, ready_for_review]'))
        self.assertEqual(code, 1)
        self.assertIn('qualification_automatic_entry', {x['code'] for x in result['findings']})

    def test_unresolved_reusable_edges_refuse_including_quoted_key(self):
        for key in ('uses', '"uses"', "'uses'"):
            with self.subTest(key=key):
                code, result = self.run_source(self.source(extra=
                    '  child:\n    ' + key + ': ./.github/workflows/product.yml\n'))
                self.assertEqual(code, 1)
                self.assertIn('qualification_unresolved_reusable', {x['code'] for x in result['findings']})

    def test_unsupported_jobs_and_event_shapes_do_not_pass(self):
        for text in (self.source(extra='  child: {uses: ./product.yml}'),
                     self.source(extra='  child: *shared'),
                     self.source(extra='  <<: *shared'),
                     self.source(extra='  child:\n    <<: *shared'),
                     self.source(extra='  child:\n    &key uses: ./product.yml'),
                     self.source(extra='  child:\n    ? uses\n    : ./product.yml'),
                     self.source('on:\n  workflow_dispatch: {}\n  &ev pull_request: {}'),
                     'on: workflow_dispatch\njobs: {child: {uses: ./product.yml}}',
                     self.source('on: {}'), self.source('on: [workflow_dispatch, push]'),
                     self.source('on:\n  workflow_dispatch: {}\non:\n  pull_request: {}')):
            with self.subTest(text=text):
                code, result = self.run_source(text)
                self.assertEqual(code, 1)
                self.assertNotEqual(result['status'], 'SUCCESS')

    def test_noncanonical_direct_job_indentation_is_unproven(self):
        for spaces in (6, 8):
            with self.subTest(spaces=spaces):
                code, result = self.run_source(self.source(extra=
                    '  child:\n' + ' ' * spaces + 'uses: ./.github/workflows/product.yml\n'))
                self.assertEqual(code, 1)
                self.assertIn('qualification_source_unsupported', {x['code'] for x in result['findings']})

    def test_step_action_reference_is_not_a_job_reusable_edge(self):
        code, result = self.run_source(self.source().replace('    steps: []',
            '    steps:\n      - uses: actions/checkout@' + 'a' * 40))
        self.assertEqual(code, 0)
        self.assertEqual(result['qualification_status'], 'NOT_PROVEN')

    def test_selection_binding_and_non_ci_root_regression(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = fixture(root, REQUIRED.replace('["pull_request", "merge_group"]', '["workflow_dispatch"]'),
                             workflow=self.source())
            paths = ['.github/workflows/ci.yml', '.github/workflows/ripr.yml',
                     '.github/workflows/em-ci-routed-rust.yml']
            for path in paths[1:]:
                (root / path).write_text(self.source().replace('name: Compile All Targets', 'name: ' + path))
            commit_all(root, 'staged selected roots')
            default = contract.validate(root, policy)
            one = contract.validate(root, policy, qualification_sources=paths[:1])
            all_sources = contract.validate(root, policy, qualification_sources=paths)
            self.assertEqual(all_sources['status'], 'SUCCESS')
            self.assertNotIn('qualification_status', default)
            self.assertNotEqual(one['subject_sha256'], all_sources['subject_sha256'])
            self.assertNotEqual(one['exact_source_sha256'], all_sources['exact_source_sha256'])
            for path in paths[1:]:
                (root / path).write_text(self.source('on:\n  workflow_dispatch: {}\n  pull_request:\n    types: [ready_for_review, synchronize, converted_to_draft]').replace(
                    'name: Compile All Targets', 'name: ' + path))
                commit_all(root, 'ordinary path reintroduced')
                args = [sys.executable, str(SCRIPT), '--root', str(root), '--json']
                for selected in paths:
                    args.extend(['--qualification-source', selected])
                run = subprocess.run(args, capture_output=True, text=True, timeout=10)
                self.assertEqual(run.returncode, 1, run.stderr)
                result = json.loads(run.stdout)
                self.assertTrue(any(row['code'] == 'qualification_automatic_entry' and row['subject'] == path
                                    for row in result['findings']))
                (root / path).write_text(self.source().replace('name: Compile All Targets', 'name: ' + path))
                commit_all(root, 'restore explicit root')

    def test_unknown_or_unsafe_source_does_not_pass(self):
        for path in ('.github/workflows/missing.yml', '../ci.yml'):
            with self.subTest(path=path):
                code, result = self.run_source(self.source(), selected=path)
                self.assertEqual(code, 1)
                self.assertNotEqual(result['status'], 'SUCCESS')


class QualificationCallerTests(unittest.TestCase):
    """Exercise the real CLI/catalog; never substitute a second YAML parser."""

    def run_catalog(self, extra):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fixture(root, REQUIRED.replace('["pull_request", "merge_group"]', '["workflow_dispatch"]'),
                    workflow=QualificationSourceTests.source())
            for name, source in extra.items():
                (root / '.github/workflows' / name).write_text(source)
            commit_all(root, 'caller perimeter')
            run = subprocess.run([sys.executable, str(SCRIPT), '--root', str(root), '--json',
                                  '--qualification-source', '.github/workflows/ci.yml'],
                                 capture_output=True, text=True, timeout=10)
            self.assertIn(run.returncode, (0, 1), run.stderr)
            return run.returncode, json.loads(run.stdout)

    @staticmethod
    def caller(target='ci.yml', event='pull_request', condition=''):
        return (f'on: {event}\njobs:\n  call:\n'
                f'    uses: ./.github/workflows/{target}\n' + condition)

    def test_incoming_automatic_manual_and_false_guarded_callers_refuse(self):
        for event in ('pull_request', 'pull_request_target', 'push', 'merge_group',
                      'workflow_dispatch', 'workflow_call'):
            for guard in ('', '    if: false\n'):
                with self.subTest(event=event, guard=guard):
                    code, result = self.run_catalog({'caller.yml': self.caller(event=event, condition=guard)})
                    self.assertEqual(code, 1)
                    self.assertTrue(any(row['code'] == 'qualification_unresolved_caller' and
                                        row['subject'].endswith('/caller.yml') for row in result['findings']))

    def test_transitive_and_cyclic_callers_do_not_disappear(self):
        code, result = self.run_catalog({
            'mid.yml': self.caller(event='workflow_call') + '  cycle:\n    uses: ./.github/workflows/top.yml\n',
            'top.yml': self.caller(target='mid.yml', event='push'),
        })
        self.assertEqual(code, 1)
        subjects = {row['subject'] for row in result['findings'] if row['code'] == 'qualification_unresolved_caller'}
        self.assertEqual(subjects, {'.github/workflows/mid.yml', '.github/workflows/top.yml'})

    def test_duplicate_job_preserves_first_edge_while_refusing_source(self):
        code, result = self.run_catalog({'duplicate.yml': self.caller() +
                                        '  call:\n    steps: []\n'})
        self.assertEqual(code, 1)
        findings = {row['code'] for row in result['findings']}
        self.assertIn('qualification_catalog_unsupported', findings)
        self.assertIn('qualification_unresolved_caller', findings)
        source = next(row for row in result['qualification_catalog']
                      if row['path'] == '.github/workflows/duplicate.yml')
        self.assertEqual(source['reusable_edges'],
                         [{'job': 'call', 'target': './.github/workflows/ci.yml'}])

    def test_hidden_unselected_edges_refuse(self):
        for source in ('on: push\njobs: {call: {uses: ./.github/workflows/ci.yml}}',
                       'on: {workflow_run: {workflows: [CI], types: [completed]}}\njobs:\n  finalize:\n    steps: []',
                       "'on': workflow_run\njobs:\n  finalize:\n    steps: []",
                       'on: push\njobs:\n  call: *alias',
                       'on: push\njobs:\n  call:\n    &key uses: ./.github/workflows/ci.yml',
                       self.caller() + '  call:\n    steps: []\n'):
            with self.subTest(source=source):
                code, result = self.run_catalog({'hidden.yml': source})
                self.assertEqual(code, 1)
                self.assertIn('qualification_catalog_unsupported', {row['code'] for row in result['findings']})

    def test_remote_missing_dynamic_and_merge_edges_are_unresolved(self):
        for target in ('owner/repo/.github/workflows/ci.yml@main', './.github/workflows/missing.yml',
                       '${{ inputs.workflow }}'):
            with self.subTest(target=target):
                code, result = self.run_catalog({'remote.yml': 'on: push\njobs:\n  call:\n    uses: ' + target})
                self.assertEqual(code, 1)
                self.assertIn('qualification_catalog_unresolved_reusable', {row['code'] for row in result['findings']})

    def test_dispatch_and_result_paths_need_provenance_even_with_false_guard(self):
        for command in ('gh workflow run ci.yml', 'gh api repos/o/r/actions/workflows/ci.yml/dispatches',
                        '>-\n          gh workflow\n          run ci.yml',
                        '|\n          gh workflow \\\n          run ci.yml',
                        'await github.rest.actions.createWorkflowDispatch({})',
                        'gh api repos/o/r/dispatches', 'await github.rest.repos.createDispatchEvent({})'):
            with self.subTest(command=command):
                code, result = self.run_catalog({'dispatch.yml':
                    'on: push\njobs:\n  dispatch:\n    if: false\n    steps:\n      - run: ' + command})
                self.assertEqual(code, 1)
                self.assertIn('qualification_unresolved_dispatch', {row['code'] for row in result['findings']})
        code, result = self.run_catalog({'result.yml':
            'on:\n  workflow_run:\n    workflows: [CI]\n    types: [completed]\njobs:\n  finalize:\n    steps: []'})
        self.assertEqual(code, 1)
        self.assertIn('qualification_unresolved_result_path', {row['code'] for row in result['findings']})
        self.assertEqual(result['qualification_status'], 'NOT_PROVEN')

    def test_metadata_and_unrelated_local_reusable_paths_remain_in_inventory(self):
        code, result = self.run_catalog({
            'metadata.yml': 'on: pull_request\njobs:\n  inspect:\n    steps: []\n# gh workflow run ci.yml',
            'unrelated.yml': self.caller(target='metadata.yml'),
        })
        self.assertEqual(code, 0)
        rows = {row['path']: row for row in result['qualification_catalog']}
        self.assertEqual(len(rows), 3)
        self.assertEqual(rows['.github/workflows/metadata.yml']['role'], 'unresolved-not-selected')
        self.assertEqual(rows['.github/workflows/ci.yml']['role'], 'selected-qualification')
        self.assertEqual(result['qualification_status'], 'NOT_PROVEN')


def load_tests(loader, standard_tests, pattern):
    """Keep #16469 registration falsifiers on the existing contract job.

    `.github/workflows/gate-enforcement-contract.yml` names this module
    explicitly. Discovering the sibling file here avoids editing that
    workflow while dependabot and other PRs are touching it.
    """
    del pattern
    sibling = Path(__file__).with_name("test_detect_required_check_registration.py")
    spec = importlib.util.spec_from_file_location(
        "test_detect_required_check_registration", sibling
    )
    if spec is None or spec.loader is None:
        raise RuntimeError(f"unable to load {sibling}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    standard_tests.addTests(loader.loadTestsFromModule(module))
    return standard_tests


class BootstrapPublisherTests(unittest.TestCase):
    def test_transition_title_requires_the_pinned_successor_source(self):
        path = ".github/workflows/transition-pr-title.yml"
        root = SCRIPT.parents[2]
        flow = contract._parse_workflow(root / path, path)
        job = flow.jobs["transition-title"]
        self.assertIn("codex/19326-native-queue-bootstrap-{0}", job.name_expression)
        producers = contract.build_producer_index({path: flow})
        self.assertEqual(producers["validate-title"], {"pull_request": [(path, job.job_id)]})
        # Giving an edited guard a static required name cannot reauthorize that source.
        static = job._replace(name="validate-title", name_static=True)
        changed = flow._replace(sha256="0" * 64, jobs={job.job_id: static})
        self.assertNotIn("validate-title", contract.build_producer_index({path: changed}))

    def test_reviewed_sources_and_scope_are_exact(self):
        root = SCRIPT.parents[2]
        for (path, job_id), (name, _) in contract.BOOTSTRAP_NAMES.items():
            with self.subTest(path=path, job=job_id):
                flow = contract._parse_workflow(root / path, path)
                job = flow.jobs[job_id]
                self.assertTrue(contract._bootstrap_publisher(flow, job))
                index = contract.build_producer_index({path: flow})
                self.assertEqual(index[name], {event: [(path, job_id)] for event in contract._bootstrap_events(path)})
                self.assertFalse(contract._bootstrap_publisher(flow._replace(path="other.yml"), job))
                self.assertFalse(contract._bootstrap_publisher(flow, job._replace(job_id="other")))
                self.assertFalse(contract._bootstrap_publisher(flow, job._replace(name_expression="wrong")))
                # Actual changed bytes must refuse even when the two terminal
                # names and original workflow/job coordinates are unchanged.
                text = (root / path).read_text()
                old = "c0f1524410e458fc11ecfcec447d89f3155cb3bd"
                self.assertIn(old, text)
                with tempfile.TemporaryDirectory() as directory:
                    changed = Path(directory) / "workflow.yml"
                    changed.write_text(text.replace(old, "a" * 40))
                    stale = contract._parse_workflow(changed, path)
                    self.assertFalse(contract._bootstrap_publisher(stale, stale.jobs[job_id]))
                    self.assertNotIn(name, contract.build_producer_index({path: stale}))


if __name__ == "__main__":
    unittest.main()
