"""Local attestation plans must track the current candidate bytes."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import test_release_terminal_manifest as fixture


class AttestationPlanTests(unittest.TestCase):
    def test_rechecks_archive_and_inventory_before_emitting_plan(self):
        with tempfile.TemporaryDirectory() as directory:
            root = fixture.candidate(Path(directory))
            _, inventory = fixture.subject.write_outputs(root, fixture.SOURCE, fixture.TAG)
            command = [
                sys.executable, "-B", str(Path(__file__).with_name("rehearse_attestation_plan.py")),
                "--candidate", str(root), "--source-sha", fixture.SOURCE, "--tag", fixture.TAG,
            ]
            expected = inventory.read_bytes()
            sums = root / "dist" / "SHA256SUMS"
            archive, = (root / "dist").glob("*.tar.gz")
            self.assertIn(b"  dist/" + archive.name.encode() + b"\n", expected)
            for path, invalid, diagnostic in [
                (sums, b"0" * 64 + b"  " + archive.name.encode() + b"\n", b"archive checksum mismatch"),
                (inventory, expected.replace(next(row for row in expected.splitlines(True)
                                                   if row.endswith(archive.name.encode() + b"\n")), b""),
                 b"attestation subject inventory"),
                (inventory, expected + b"0" * 64 + b"  dist/extra\n", b"attestation subject inventory"),
            ]:
                with self.subTest(diagnostic=diagnostic, invalid=invalid):
                    original = path.read_bytes()
                    path.write_bytes(invalid)
                    failed = subprocess.run(command, capture_output=True)
                    self.assertEqual(failed.returncode, 1, failed.stderr)
                    self.assertIn(diagnostic, failed.stderr)
                    self.assertEqual(failed.stdout, b"")
                    path.write_bytes(original)
                    good = subprocess.run(command, capture_output=True)
                    self.assertEqual(good.returncode, 0, good.stderr)
                    self.assertEqual(good.stdout, expected)
