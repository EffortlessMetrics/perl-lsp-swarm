"""Exercise the native routes for the eight declared workflow-policy proofs."""

import contextlib
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parent))
import native_policy as policy
import native_receipts as receipts
import queue_product_plan as planner
import test_candidate_proof_presence as declared


LABEL = "shell:public-api-label"
RATCHET = "shell:public-api-ratchet"
LABEL_PATH = "scripts/tests/test-public-api-label.sh"
RATCHET_PATH = "scripts/tests/test-public-api-ratchet.sh"


class FixtureTest(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ))
        for name in list(os.environ):
            if name.startswith("GIT_"):
                del os.environ[name]


class ProofRoutes(FixtureTest):
    def test_scripts_and_owners_route_exactly_once(self):
        for path, expected in (
            (LABEL_PATH, [LABEL]),
            (RATCHET_PATH, [RATCHET]),
            (".github/ci-config.yml", [LABEL]),
            ("scripts/gh/ensure-labels.sh", [LABEL]),
            ("justfile", [RATCHET]),
            ("scripts/ci/public_api_filter.awk", [RATCHET]),
            (".ci/public-api-baselines/perl-lsp-rs.txt", [RATCHET]),
            (".ci/public-api-baselines/ratchet-crates.txt", [RATCHET]),
            (".github/workflows/workflow-policy.yml", [LABEL, RATCHET]),
            ("scripts/ci/native_public_api.py", [LABEL, RATCHET]),
            ("scripts/ci/test_candidate_proof_presence.py", [LABEL, RATCHET]),
            (LABEL_PATH + ".old", []),
            ("docs/justfile", []),
            (".ci/public-api-baselines-stale/package.txt", []),
        ):
            with self.subTest(path=path):
                group = policy.group_checks([path], "HEAD")
                self.assertEqual([x for x in group if x.startswith("shell:")], expected)
                if path in (LABEL_PATH, RATCHET_PATH):
                    self.assertEqual(
                        set(group),
                        {"product-plan", *expected, "trusted-policy", "product"},
                    )
        # Old and new names, owners and shared controls can all appear together.
        paths = [LABEL_PATH, RATCHET_PATH, "justfile", "scripts/ci/native_policy.py"]
        group = policy.reviewed_checks(paths, "HEAD")
        for check in (LABEL, RATCHET, "python:test_just_agent_nextest"):
            self.assertEqual(group.count(check), 1, check)

    def test_canonical_isolation_follows_recipe_filter_and_fixture_once(self):
        check = "python:test_public_api_canonical_isolation"
        owners = ["justfile", "scripts/ci/public_api_filter.awk"]
        fixture = "scripts/tests/test_public_api_canonical_isolation.py"
        for path in (*owners, fixture):
            with self.subTest(path=path):
                self.assertEqual(policy.group_checks([path], "HEAD").count(check), 1)
        overlap = [*owners, fixture, *owners, "scripts/ci/native_policy.py"]
        self.assertEqual(policy.reviewed_checks(overlap, "HEAD").count(check), 1)
        unrelated = ["docs/justfile", owners[1] + ".old", fixture + ".old", RATCHET_PATH]
        self.assertNotIn(check, policy.group_checks(unrelated, "HEAD"))

    def test_protected_selector_cannot_lose_a_fixture(self):
        # Include the new selector module when projecting the protected base.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sources = root / "scripts/ci"
            sources.mkdir(parents=True)
            for name in (
                "native_policy.py",
                "native_editors.py",
                "queue_product_inputs.py",
                "native_public_api.py",
            ):
                (sources / name).write_bytes((Path("scripts/ci") / name).read_bytes())
            with contextlib.chdir(root):
                subprocess.run(["git", "init", "-q"], check=True)
                subprocess.run(["git", "add", "scripts/ci"], check=True)
                subprocess.run(
                    [
                        "git",
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "commit",
                        "-qm",
                        "protected shell fixture selector",
                    ],
                    check=True,
                )
                paths = ["scripts/ci/native_public_api.py"]
                original = policy.group_checks(paths, "HEAD")
                for missing in (LABEL, RATCHET):
                    with (
                        self.subTest(missing=missing),
                        patch.object(
                            policy,
                            "group_checks",
                            return_value=[x for x in original if x != missing],
                        ),
                        self.assertRaisesRegex(ValueError, missing),
                    ):
                        policy.reviewed_checks(paths, "HEAD")

    def test_declared_targets_are_owned_and_selected_on_the_actual_checkout(self):
        workflow = Path(declared.WORKFLOW_PATH).read_text(encoding="utf-8")
        self.assertEqual(
            yaml.load(workflow, Loader=yaml.BaseLoader)["on"], {"workflow_dispatch": ""}
        )
        self.assertCountEqual(declared.proofs(workflow), declared.EXPECTED_PROOFS)
        metadata = subprocess.check_output(
            [
                "cargo",
                "metadata",
                "--offline",
                "--no-deps",
                "--format-version",
                "1",
                "--locked",
            ]
        )
        ws = planner.Workspace(Path.cwd(), json.loads(metadata))
        for name, path in declared.proofs(workflow):
            with self.subTest(name=name):
                self.assertTrue(Path(path).is_file())
                checks = policy.reviewed_checks([path], "HEAD")
                if path.endswith(".rs"):
                    self.assertIn("product", checks)
                    self.assertEqual(
                        Path(ws.targets["xtask", "test", name]["src_path"]),
                        Path.cwd() / path,
                    )
                    selected = planner.select(ws, [path], True)
                    self.assertEqual(
                        selected.tests,
                        {("xtask", t) for t in (*planner.WORKFLOW_CONTRACTS, name)},
                    )
                    self.assertFalse(selected.wide)
                else:
                    expected = {
                        LABEL_PATH: LABEL,
                        RATCHET_PATH: RATCHET,
                        "scripts/tests/test_just_agent_nextest.py": "python:test_just_agent_nextest",
                    }
                    self.assertEqual(checks.count(expected[path]), 1)


class ShellEvidence(FixtureTest):
    def setUp(self):
        super().setUp()
        import native_public_api as api

        self.packet = {
            "subject": {"phase": "qualification"},
            "run_id": "101",
            "run_attempt": "1",
            "paths": [LABEL_PATH],
            "obligations": [LABEL],
        }
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.enterContext(contextlib.chdir(tmp.name))
        subprocess.run(["git", "init", "-q"], check=True)
        self.path = Path(LABEL_PATH)
        self.path.parent.mkdir(parents=True)
        self.output = Path("retained")
        self.output.mkdir()
        self.report = self.output / "public-api-label.json"
        self.enterContext(
            patch.dict(api.CASES, {LABEL: (2, hashlib.sha256(b"one\ntwo\n").hexdigest())})
        )
        self.script = "echo PASS one\necho PASS two\n"
        self.path.write_text(self.script)

    def commit_script(self):
        # Commit the exact program under test, including the negative controls.
        subprocess.run(["git", "add", LABEL_PATH], check=True)
        subprocess.run(
            [
                "git",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
            check=True,
        )
        head, tree = subprocess.check_output(
            ["git", "log", "-1", "--format=%H %T"], text=True
        ).split()
        self.packet["subject"].update(head=head, tree=tree)

    def test_script_changed_after_selection_is_not_the_selected_checker(self):
        self.commit_script()
        self.path.write_text(self.script + "# replaced after checkout\n")
        with self.assertRaisesRegex(ValueError, "fixture changed"):
            self.run_check()
        self.assertFalse(self.report.exists())

    def run_check(self):
        policy.run_control(LABEL, self.packet, self.output)

    def read(self):
        return receipts.reports(LABEL, self.packet, self.output)

    def test_case_census_and_fixture_boundary(self):
        self.path.write_text(
            'test -z "$GH_TOKEN$GITHUB_TOKEN$BASH_ENV$CI_CONFIG_PATH" || exit 2\n'
            'test -d "$HOME" && test "$HOME" = "$TMPDIR" || exit 3\n'
            "rustc +nightly --version >/dev/null || exit 4\n" + self.script
        )
        self.commit_script()
        with patch.dict(
            os.environ,
            GH_TOKEN="fixture",
            GITHUB_TOKEN="fixture",
            BASH_ENV="unexpected",
            CI_CONFIG_PATH="unexpected",
        ):
            self.run_check()
        self.assertEqual(
            self.read(),
            {self.report.name: hashlib.sha256(self.report.read_bytes()).hexdigest()},
        )
        value = json.loads(self.report.read_bytes())
        self.assertEqual(value["cases"], ["one", "two"])
        self.assertEqual(value["argv"], ["bash", LABEL_PATH])
        self.assertEqual(value["script_sha256"], hashlib.sha256(self.path.read_bytes()).hexdigest())

    def test_partial_forged_or_failed_success_is_red(self):
        for lines in (
            "",
            "echo PASS one",
            "echo PASS one; printf 'PASS two'",
            "echo PASS one; echo PASS one",
            "echo PASS two; echo PASS one",
            "echo PASS one; echo PASS replaced",
            self.script + "echo PASS extra",
            self.script + "echo 'FAIL bad'",
            self.script + "exit 17",
            *[
                cmd + " || true\n" + self.script
                for cmd in (
                    "gh --version",
                    "cargo --version",
                    "rustc --version",
                    "rustup --version",
                )
            ],
        ):
            with self.subTest(lines=lines):
                self.report.unlink(missing_ok=True)
                self.path.write_text(lines)
                self.commit_script()
                with self.assertRaises((ValueError, subprocess.CalledProcessError)):
                    self.run_check()
                self.assertFalse(self.report.exists())

    def test_missing_command_script_and_indirection_fail(self):
        self.commit_script()
        with (
            patch("native_public_api.shutil.which", return_value=None),
            self.assertRaisesRegex(FileNotFoundError, "missing fixture tool"),
        ):
            self.run_check()
        self.path.unlink()
        with self.assertRaises((FileNotFoundError, ValueError)):
            self.run_check()
        other = self.path.with_name("substitute")
        other.write_text(self.script)
        self.path.symlink_to(other.name)
        with self.assertRaises(ValueError):
            self.run_check()

    def test_evidence_cannot_be_rebound_or_truncated(self):
        self.commit_script()
        self.run_check()
        original = json.loads(self.report.read_bytes())
        self.read()
        for key, value in (
            ("cases", []),
            ("cases", ["one", "one"]),
            ("cases", ["two", "one"]),
            ("cases", ["one\ntwo"]),
            ("cases", [None, 1]),
            ("argv", ["true"]),
            ("script_sha256", "0" * 64),
            ("packet_sha256", "0" * 64),
            ("status", "failed"),
            ("unexpected", True),
        ):
            with self.subTest(key=key, value=value):
                self.report.write_text(json.dumps({**original, key: value}))
                with self.assertRaises(ValueError):
                    self.read()
        self.report.write_text(json.dumps(original))
        for field, value in (
            ("run_attempt", "2"),
            ("run_id", "99"),
            ("paths", [RATCHET_PATH]),
            ("obligations", []),
            ("subject", {"head": "d" * 40}),
        ):
            with self.subTest(field=field), patch.dict(self.packet, {field: value}):
                with self.assertRaises(ValueError):
                    self.read()
        self.path.write_text(self.script + "\n")
        with self.assertRaises(ValueError):
            self.read()
        self.report.unlink()
        with self.assertRaises(ValueError):
            self.read()
        with self.assertRaises(ValueError):
            receipts.reports("shell:../../unknown", self.packet, self.output)
