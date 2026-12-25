"""Exercise the archive mode through the public package-consistency entrypoint."""

import hashlib
import json
from pathlib import Path
import stat
import subprocess
import tempfile
import unittest
from zipfile import ZipFile, ZipInfo


ENTRY = Path(__file__).with_name("test-distribution-manifest-consistency.sh")


class ScoopArchiveTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        directory = "perllsp-0.17.0-x86_64-pc-windows-msvc"
        self.zip = Path(temp.name, directory + ".zip")
        with ZipFile(self.zip, "w") as archive:
            for target in ("perllsp.exe", "perl-dap.exe"):
                archive.writestr(f"{directory}/{target}", target)
        self.arch = {
            "url": f"https://example.org/releases/download/v0.17.0/{self.zip.name}",
            "extract_dir": directory,
            "hash": hashlib.sha256(self.zip.read_bytes()).hexdigest(),
        }
        self.manifest = {
            "version": "0.17.0",
            "architecture": {"64bit": self.arch},
            "bin": ["perllsp.exe", "perl-dap.exe"],
        }
        self.path = Path(temp.name, "manifest.json")

    def verify(self, error=None):
        self.path.write_text(json.dumps(self.manifest))
        result = subprocess.run(
            ["bash", ENTRY, "--scoop-archive", self.path, self.zip],
            text=True, capture_output=True,
        )
        if error is None:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(error, result.stderr)

    def test_good_archive(self):
        self.verify()

    def test_wrong_hash(self):
        self.arch["hash"] = "0" * 64
        self.verify("SHA-256 mismatch")

    def test_stale_directory(self):
        self.arch["extract_dir"] = self.arch["extract_dir"].replace("0.17", "0.16")
        self.verify("extract_dir")

    def test_wrong_alias(self):
        self.manifest["bin"][1] = "other.exe"
        self.verify("respective executables")

    def test_missing_member_with_correct_hash(self):
        with ZipFile(self.zip, "w") as archive:
            archive.writestr(self.arch["extract_dir"] + "/perllsp.exe", b"test")
        self.arch["hash"] = hashlib.sha256(self.zip.read_bytes()).hexdigest()
        self.verify("perl-dap.exe")

    def test_unsupported_architecture(self):
        self.manifest["architecture"] = {"arm64": self.arch}
        self.verify("supported 64bit")

    def test_architecture_override_hides_good_global_bins(self):
        self.arch["bin"] = ["perllsp.exe"]
        self.verify("respective executables")

    def test_architecture_only_with_explicit_aliases(self):
        del self.manifest["bin"]
        self.arch["bin"] = [["PERLLSP.exe", "perllsp"], ["perl-dap.exe", "perl-dap"]]
        self.verify()

    def test_empty_override_falls_back(self):
        self.arch["bin"] = []
        self.verify()

    def test_architecture_override_hides_stale_global_bins(self):
        self.arch["bin"] = self.manifest["bin"]
        self.manifest["bin"] = ["stale.exe"]
        self.verify()

    def test_string_arguments_preserve_shim_identity(self):
        for args in ([], ["--stdio"], ["--log-level", "info"], ["--one", "two", "three"]):
            with self.subTest(args=args):
                self.arch["bin"] = [["perllsp.exe", "perllsp", *args], "perl-dap.exe"]
                self.verify()

    def test_arguments_cannot_supply_a_missing_shim_name(self):
        self.arch["bin"] = [["perllsp.exe", "other", "perllsp", "--stdio"], "perl-dap.exe"]
        self.verify("respective executables")

    def test_bin_tuple_requires_strings(self):
        for value in (7, False, None, ["nested"], {"key": "value"}):
            with self.subTest(value=value):
                self.arch["bin"] = [["perllsp.exe", "perllsp", "--log-level", value], "perl-dap.exe"]
                self.verify("bin tuple must contain only strings")

    def test_swapped_shim_names(self):
        self.arch["bin"] = [["perllsp.exe", "perl-dap"], ["perl-dap.exe", "perllsp"]]
        self.verify("respective executables")

    def test_case_ambiguous_archive(self):
        with ZipFile(self.zip, "a") as archive:
            archive.writestr(self.arch["extract_dir"] + "/Perl-Dap.exe", "other")
        self.arch["hash"] = hashlib.sha256(self.zip.read_bytes()).hexdigest()
        self.verify("found 2")

    def test_nonregular_or_empty_member(self):
        for mode, flags, data, error in [
            (stat.S_IFLNK, 0, b"other", "not a regular file"),
            (stat.S_IFDIR, 0, b"dir", "not a regular file"),
            (stat.S_IFREG, 0x10, b"dir", "not a regular file"),
            (stat.S_IFREG, 0, b"", "empty ZIP member"),
        ]:
            with self.subTest(mode=mode, flags=flags, data=data):
                directory = self.arch["extract_dir"]
                with ZipFile(self.zip, "w") as archive:
                    archive.writestr(directory + "/perllsp.exe", "test")
                    info = ZipInfo(directory + "/perl-dap.exe")
                    info.external_attr = (mode << 16) | flags
                    archive.writestr(info, data)
                self.arch["hash"] = hashlib.sha256(self.zip.read_bytes()).hexdigest()
                self.verify(error)

    def test_bad_member_crc_with_correct_archive_hash(self):
        with ZipFile(self.zip, "w") as archive:
            directory = self.arch["extract_dir"]
            archive.writestr(directory + "/perllsp.exe", b"sample")
            archive.writestr(directory + "/perl-dap.exe", b"original bytes")
        payload = self.zip.read_bytes()
        self.assertEqual(payload.count(b"original bytes"), 1)
        self.zip.write_bytes(payload.replace(b"original bytes", b"modified bytes"))
        self.arch["hash"] = hashlib.sha256(self.zip.read_bytes()).hexdigest()
        self.verify("Bad CRC")

    def test_missing_archive(self):
        self.zip.unlink()
        self.verify("No such file")


if __name__ == "__main__":
    unittest.main()
