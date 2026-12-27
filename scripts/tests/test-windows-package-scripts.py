"""Run the PowerShell that refreshes the Scoop manifest and installs the Chocolatey package.

Skips without `pwsh`. Chocolatey's own cmdlets are stubbed, so this covers the
paths the scripts choose, not a native Windows install.
"""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCOOP = ROOT / "distribution/scoop/perl-lsp.json"
UPDATER = ROOT / "distribution/windows/update-manifests.ps1"
CHOCO_INSTALL = ROOT / "distribution/chocolatey/tools/chocolateyinstall.ps1"
PACKAGE = "perllsp-0.18.0-x86_64-pc-windows-msvc"


def pwsh(*args, **env):
    return subprocess.run(
        ["pwsh", "-NoProfile", "-NonInteractive", *args],
        env={**os.environ, **env}, text=True, capture_output=True, timeout=60,
    )


@unittest.skipUnless(shutil.which("pwsh"), "requires pwsh")
class WindowsPackageScriptTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def refresh(self, path):
        result = pwsh("-File", str(UPDATER), "-Version", "0.18.0",
                      "-ReleaseSha256", "a" * 64, "-ScoopManifestPath", str(path))
        self.assertEqual(result.returncode, 0, result.stderr)
        return path.read_bytes()

    def test_scoop_refresh_updates_only_the_concrete_release(self):
        template = json.loads(SCOOP.read_text(encoding="utf-8"))
        # A manifest rendered before extract_dir existed must gain it.
        older = json.loads(json.dumps(template).replace("__RELEASE_VERSION__", "0.17.0"))
        del older["architecture"]["64bit"]["extract_dir"]
        for name, source in (("template", template), ("older", older)):
            with self.subTest(source=name):
                path = self.root / f"{name}.json"
                path.write_text(json.dumps(source), encoding="utf-8")
                first = self.refresh(path)
                expected = json.loads(json.dumps(source))
                expected["version"] = "0.18.0"
                expected["architecture"]["64bit"] = {
                    "url": "https://github.com/EffortlessMetrics/perl-lsp/releases/download/"
                           f"v0.18.0/{PACKAGE}.zip",
                    "extract_dir": PACKAGE,
                    "hash": "a" * 64,
                }
                self.assertEqual(json.loads(first), expected)
                self.assertEqual(self.refresh(path), first, "a repeated refresh must not drift")

    def test_chocolatey_shims_both_binaries_from_either_layout(self):
        driver = self.root / "driver.ps1"
        driver.write_text(
            "function Install-ChocolateyZipPackage {}\n"
            'function Install-BinFile { param($Name, $Path) Write-Output "SHIM $Name $Path" }\n'
            f". '{CHOCO_INSTALL}'\n",
            encoding="utf-8",
        )
        for prefix in (PACKAGE, ""):
            with self.subTest(prefix=prefix):
                folder = self.root / (prefix or "flat")
                binaries = folder / prefix
                binaries.mkdir(parents=True)
                for name in ("perllsp.exe", "perl-dap.exe"):
                    (binaries / name).write_bytes(b"fixture")
                result = pwsh("-File", str(driver), ChocolateyPackageVersion="0.18.0",
                              ChocolateyPackageFolder=str(folder))
                self.assertEqual(result.returncode, 0, result.stderr)
                shims = [line for line in result.stdout.splitlines() if line.startswith("SHIM ")]
                self.assertEqual(shims, [f"SHIM {name} {binaries / name}.exe"
                                         for name in ("perllsp", "perl-dap")])


if __name__ == "__main__":
    unittest.main()
