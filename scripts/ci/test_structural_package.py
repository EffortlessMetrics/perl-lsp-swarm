"""Exercise compiler-concept-proof with a disposable protected observation and real contracts."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import run_parser_integration as runner

ROOT = runner.ROOT
PACKAGE = Path("contracts/compiler/postfix_hir_package.v1.toml")
OBSERVATION = Path("contracts/compiler/evidence/parser.hir.postfix_modifiers")
PROOF = Path("crates/perl-parser-core/tests/hir_statement_modifier_proof.rs")
CASES = (
    "postfix_modifiers_preserve_exact_flat_hir_condition_and_label",
    "postfix_modifiers_preserve_exact_body_hir_topology_and_sources",
    "prefix_control_flow_does_not_mint_postfix_modifier_proof",
    "typed_recovery_admission_rejects_malformed_and_chained_modifiers",
)
TRANSCRIPT = ("running 4 tests\n" + "".join(f"test {case} ... ok\n" for case in CASES)
              + "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n")


def sha(data):
    return hashlib.sha256(data).hexdigest()


class StructuralPackageTest(unittest.TestCase):
    def git(self, *args):
        return subprocess.check_output([
            "git", "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid",
            "-c", "core.hooksPath=/dev/null", *args,
        ], cwd=self.root, text=True, env=self.git_env).strip()

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        # A developer hook's GIT_DIR/GIT_INDEX_FILE must never redirect fixture writes.
        local = subprocess.check_output(["git", "rev-parse", "--local-env-vars"], text=True).splitlines()
        self.git_env = {key: value for key, value in os.environ.items() if key not in local}
        self.git("init", "--quiet")
        for file in [*Path(ROOT / "contracts/compiler").glob("*.toml"), ROOT / PROOF,
                     ROOT / "crates/perl-parser-core/src/hir/model.rs", runner.TARGETS_PATH, runner.LOCK_PATH,
                     Path(runner.__file__), ROOT / "scripts/ci/validate_structural_receipt.py"]:
            destination = self.root / file.relative_to(ROOT)
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(file, destination)
        self.git("add", ".")
        # The synthetic subject descends from the real reviewed gold, using only
        # read access to the source repository's objects. No fetch or push occurs.
        objects = subprocess.check_output(["git", "-C", str(ROOT), "rev-parse", "--path-format=absolute",
                                           "--git-path", "objects"], text=True, env=self.git_env).strip()
        (self.root / ".git/objects/info/alternates").write_text(objects + "\n")
        self.subject = self.git("commit-tree", self.git("write-tree"), "-p",
                                "3bae6a7276a60576bb87a5342b1124b9cb0b440f", "-m", "fixture subject")
        self.git("update-ref", "HEAD", self.subject)
        self.git("remote", "add", "origin", "https://github.com/EffortlessMetrics/perl-lsp-swarm.git")
        self.package = (self.root / PACKAGE).read_text()
        manifest = runner.TARGETS_PATH.read_bytes()
        lock = runner.LOCK_PATH.read_bytes()
        plans = runner.decode_targets(manifest)
        results = [dict(id=p.proof_id, package=p.package, target=p.target,
                        invocation_sha256=runner.invocation_digest(p), returncode=0,
                        result="passed") for p in plans]
        self.receipt = runner.receipt_payload(plans, results, manifest_sha256=sha(manifest), lock_sha256=sha(lock))
        (self.root / OBSERVATION).mkdir(parents=True)

    def observe(self, transcript=TRANSCRIPT, publish=True):
        receipt = json.dumps(self.receipt).encode()
        log = transcript.encode()
        witness = (f'subject = "{self.subject}"\nrun_id = 11\njob_id = 12\nartifact_id = 13\n'
                   'job_conclusion = "success"\ninstrument_conclusion = "success"\n'
                   f'archive_sha256 = "{sha(b"fixture archive")}"\nreceipt_sha256 = "{sha(receipt)}"\n'
                   f'target_log_sha256 = "{sha(log)}"\n')
        base = self.root / OBSERVATION
        (base / "observation.toml").write_text(witness)
        (base / "parser-integration.json").write_bytes(receipt)
        (base / "postfix-libtest.txt").write_bytes(log)
        self.git("add", str(OBSERVATION))
        self.git("commit", "-qm", "fixture retained observation")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD" if publish else self.subject)
        (self.root / PACKAGE).write_text(self.package + "\n[execution]\n" + witness)

    def cli(self, *args):
        return subprocess.run([os.environ["COMPILER_CONCEPT_PROOF"], *(args or ["--package-json"])], cwd=self.root,
                              text=True, capture_output=True, check=False, env=self.git_env)

    def test_real_entry_point_separates_missing_and_verified_execution(self):
        pending = self.cli()
        self.assertEqual(pending.returncode, 0, pending.stderr)
        self.assertEqual([c["disposition"] for c in json.loads(pending.stdout)["cells"]], ["NOT_PROVEN"] * 2)
        self.observe()
        admitted = self.cli()
        self.assertEqual(admitted.returncode, 0, admitted.stderr)
        data = json.loads(admitted.stdout)
        self.assertEqual([(c["stage"], c["disposition"]) for c in data["cells"]],
                         [("flat_hir", "satisfied"), ("body_hir", "satisfied")])
        self.assertEqual(data["execution_counts"]["passed_libtests"], 4)
        status = self.root / "docs/project/status/perl_compiler_concept_proof.md"
        status.parent.mkdir(parents=True)
        written = self.cli("--write-status")
        self.assertEqual(written.returncode, 0, written.stderr)
        self.assertIn('"disposition": "satisfied"', status.read_text())
        # A one-byte change to the producer-under-test's worktree stales the execution.
        with (self.root / PROOF).open("a") as source:
            source.write("\n")
        stale = self.cli()
        self.assertEqual(stale.returncode, 0, stale.stderr)
        self.assertEqual([c["disposition"] for c in json.loads(stale.stdout)["cells"]], ["STALE"] * 2)
        written = self.cli("--write-status")
        self.assertEqual(written.returncode, 0, written.stderr)
        self.assertIn('"disposition": "STALE"', status.read_text())
        self.assertNotIn('"disposition": "satisfied"', status.read_text())

    def test_pending_projection_survives_stale_source(self):
        with (self.root / PROOF).open("a") as source:
            source.write("\n")
        result = self.cli()
        self.assertEqual(result.returncode, 0, result.stderr)
        data = json.loads(result.stdout)
        self.assertEqual([c["disposition"] for c in data["cells"]], ["STALE", "STALE"])
        self.assertIn(str(PROOF), data["reason"])

    def test_claim_order_is_not_evidence(self):
        original = self.cli()
        self.assertEqual(original.returncode, 0, original.stderr)
        header, flat, body = self.package.split("[[claims]]")
        (self.root / PACKAGE).write_text(header + "[[claims]]" + body + "\n[[claims]]" + flat)
        reversed_order = self.cli()
        self.assertEqual(reversed_order.returncode, 0, reversed_order.stderr)
        self.assertEqual(original.stdout, reversed_order.stdout)

    def test_unlanded_observation_cannot_supply_authority(self):
        self.observe(publish=False)
        self.assertNotEqual(self.cli().returncode, 0)

    def test_authenticated_incomplete_manifest_receipt_is_refused(self):
        self.receipt["results"].pop()
        self.observe()
        self.assertIn("denominator", self.cli().stderr)

    def test_authenticated_filtered_execution_is_refused(self):
        self.observe(TRANSCRIPT.replace("0 filtered out", "1 filtered out"))
        self.assertIn("libtest", self.cli().stderr)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: python3 scripts/ci/test_structural_package.py PATH/TO/compiler-concept-proof")
    os.environ["COMPILER_CONCEPT_PROOF"] = str(Path(sys.argv.pop()).resolve())
    unittest.main()
