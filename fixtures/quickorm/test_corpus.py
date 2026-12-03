"""Regression controls for the QuickORM authority and the public corpus command."""

import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

import corpus


class CorpusTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for filename in ("corpus.py", "manifest.toml", "README.md"):
            shutil.copyfile(corpus.HERE / filename, self.root / filename)
        self.source = self.root / "manifest.toml"

    def run_tool(self, *args):
        return subprocess.run([sys.executable, self.root / "corpus.py", *args],
                              capture_output=True, text=True)

    def test_subject_admission(self):
        subject = ["https://github.com/exodist/DBIx-QuickORM",
                   "99d7d6155933efd54ce7d66d8bfeb9e1ebda81a5", "0.000029"]
        result = self.run_tool("check", "--subject", *subject)
        self.assertEqual(result.returncode, 0, result.stderr)
        for index, other in [(0, "https://github.com/other/DBIx-QuickORM"),
                             (1, "0" * 40), (1, "master"), (2, "0.000030"), (2, ">=0.000029")]:
            with self.subTest(other=other):
                changed = subject.copy()
                changed[index] = other
                result = self.run_tool("check", "--subject", *changed)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("unsupported_version / not_proven", result.stderr)

    def test_stale_projection_and_unverified_render(self):
        doc = self.root / "README.md"
        doc.write_bytes(b"stale\n")
        result = self.run_tool("check")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("stale README", result.stderr)
        self.assertNotEqual(self.run_tool("render").returncode, 0)
        self.assertEqual(doc.read_bytes(), b"stale\n")

    def test_duplicate_case_and_missing_digest(self):
        baseline = self.source.read_text()
        for old, new, message in [('case_id = "table.kind"', 'case_id = "table.row_base"', "duplicate"),
                                  ('"lib/DBIx/QuickORM.pm" =', '"lost.pm" =', "missing blob digest")]:
            with self.subTest(message=message):
                self.source.write_text(baseline.replace(old, new))
                result = self.run_tool("check")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)

    def test_case_inventory_and_api_binding(self):
        manifest = tomllib.loads(self.source.read_text())
        rows = {row["case_id"]: row for row in manifest["cases"]}
        required = {
            "import": "mode filter machinery reinstall alias_survival collision unimport downstream explicit_empty",
            "table": "one_shot kind row_base qorm_table manual_field",
            "schema": "containment names columns conflict table_class primary_key index link",
            "runtime": "autofill autorow process_name accessors hooks collision",
            "api": "return_registry",
        }
        for family, names in required.items():
            self.assertTrue({f"{family}.{name}" for name in names.split()} <= rows.keys())
        self.assertEqual(rows["import.collision"]["basis"], "hash_order")
        for name in required["runtime"].split():
            self.assertIn(rows[f"runtime.{name}"]["basis"], {"runtime", "database", "callback"})

        matrix = (corpus.HERE.parents[1] / "docs/specs/quickorm-api-return-matrix.md").read_text()
        subject = manifest["subject"]
        self.assertIn(f"DBIx::QuickORM `{subject['version']}`", matrix)
        self.assertIn(f"({subject['repository']}/tree/{subject['commit']})", matrix)
        self.assertIn("Registry: `quickorm.api-return.1.v1`", matrix)
        bound = {path for path, _, _ in corpus.references(rows["api.return_registry"])}
        self.assertEqual(bound, set(re.findall(r"`(lib/DBIx/[\w/]+\.pm):\d+`", matrix)))

    def test_git_evidence_from_committed_bytes(self):
        # A miniature object database exercises the verifier offline. It supplies no semantic rows.
        def git(*args):
            return subprocess.check_output(["git", "-C", self.root, *args], text=True).strip()

        git("init", "-q")
        name = "lib/DBIx/QuickORM.pm"
        path = self.root / name
        path.parent.mkdir(parents=True)
        path.write_bytes(b"package Example;\nour $VERSION = '0.000001';\n")
        git("add", name)
        git("-c", "user.name=Fixture", "-c", "user.email=fixture@invalid", "commit", "-qm", "fixture")
        oid = git("rev-parse", f"HEAD:{name}")
        manifest = {
            "subject": {"commit": git("rev-parse", "HEAD"), "version": "0.000001"},
            "blobs": {name: oid}, "cases": [{"case_id": "test", "evidence": [f"{name}:1-2"]}],
        }
        path.write_text("dirty worktree\n")
        corpus.verify_upstream(manifest, self.root)
        manifest["subject"]["commit"] = git("rev-parse", "HEAD^{tree}")
        with self.assertRaisesRegex(ValueError, "not a commit"):
            corpus.verify_upstream(manifest, self.root)
        manifest["subject"]["commit"] = git("rev-parse", "HEAD")
        manifest["blobs"][name] = "0" * 40
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            corpus.verify_upstream(manifest, self.root)
        manifest["blobs"][name] = oid
        manifest["subject"]["version"] = "0.000002"
        with self.assertRaisesRegex(ValueError, "module version"):
            corpus.verify_upstream(manifest, self.root)
        manifest["subject"]["version"] = "0.000001"
        manifest["cases"][0]["evidence"] = [f"{name}:1-3"]
        with self.assertRaisesRegex(ValueError, "range exceeds"):
            corpus.verify_upstream(manifest, self.root)


if __name__ == "__main__":
    unittest.main()
