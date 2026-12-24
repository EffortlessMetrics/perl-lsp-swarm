"""Lock, source and isolation boundaries of the standalone observers."""

import os
from pathlib import Path
import tempfile
import tomllib
import unittest
from unittest.mock import patch

from scripts.ci import queue_tool_build as tools


ROOT = Path(__file__).resolve().parents[2]
LOCK = """version = 4
[[package]]
name = "serde"
version = "1.0.1"
source = "registry+https://example.invalid"
checksum = "trusted"
"""
PROJECTED = LOCK + """
[[package]]
name = "queue-policy"
version = "0.0.0"
"""


class ObserverBuildTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.base, self.work = root / "base", root / "work"
        self.base.mkdir()
        self.work.mkdir()
        (self.base / "Cargo.lock").write_text(LOCK)
        self.pin = self.base / "rust-toolchain.toml"
        self.pin.write_text('[toolchain]\nchannel = "1.100.0"\n')

    def build(self, resolution):
        def run(command, *, cwd, env, check, **_):
            self.assertEqual(cwd, self.work)
            self.assertTrue(check)
            for key in ("GH_TOKEN", "GITHUB_TOKEN", "CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR",
                        "RUSTUP_TOOLCHAIN", "RUSTC_WRAPPER"):
                self.assertNotIn(key, env)
            if "metadata" in command:
                self.assertEqual((cwd / "Cargo.lock").read_text(), LOCK)
                (cwd / "Cargo.lock").write_text(resolution)

        self.process = self.enterContext(patch.object(tools.subprocess, "run", side_effect=run))
        with patch.dict(os.environ, GH_TOKEN="fixture", GITHUB_TOKEN="fixture",
                        CARGO_TARGET_DIR="/fixture/product", CARGO_BUILD_BUILD_DIR="/fixture/build",
                        RUSTUP_TOOLCHAIN="nightly", RUSTC_WRAPPER="/fixture/wrapper"):
            return tools.build_tools(self.base, self.work, dependencies=("serde",),
                                     binaries={"observer": "src/main.rs"})

    def test_build_is_pinned_minimal_locked_and_private(self):
        self.assertEqual(self.build(PROJECTED), self.work / "target/debug")
        commands = [call.args[0] for call in self.process.call_args_list]
        self.assertEqual(commands[0][:4], ["rustup", "toolchain", "install", "1.100.0"])
        self.assertEqual(commands[1][:3], ["cargo", "+1.100.0", "metadata"])
        self.assertEqual(commands[2], ["cargo", "+1.100.0", "build", "--locked", "--bins", "--quiet"])
        manifest = tomllib.loads((self.work / "Cargo.toml").read_text())
        self.assertEqual(manifest["dependencies"], {"serde": {"version": "=1.0.1", "features": ["derive"]}})
        self.assertEqual(manifest["bin"], [{"name": "observer", "path": "src/main.rs"}])
        self.assertFalse(manifest["package"]["autobins"])

    def test_lock_drift_rejected_before_build(self):
        for field in ["trusted", "1.0.1", "example.invalid"]:
            with self.subTest(field=field):
                with self.assertRaisesRegex(ValueError, "untrusted dependency"):
                    self.build(PROJECTED.replace(field, "changed"))
                self.assertEqual(self.process.call_count, 2)

    def test_missing_or_ambiguous_dependency_stops_before_cargo(self):
        for lock in [LOCK.replace("serde", "other"), LOCK + LOCK[LOCK.index("[[package]]"):].replace("1.0.1", "1.0.2")]:
            (self.base / "Cargo.lock").write_text(lock)
            with self.assertRaises(ValueError):
                self.build(PROJECTED)
            self.process.assert_not_called()

    def test_unpinned_toolchain_stops_before_cargo(self):
        self.pin.write_text('[toolchain]\nchannel = "stable"\n')
        with self.assertRaisesRegex(ValueError, "exact stable"):
            self.build(PROJECTED)
        self.process.assert_not_called()

    def test_history_tool_uses_exact_sources_and_only_observer_dependencies(self):
        argv = ["queue_tool_build.py", "--bin", "main-history-event", "--work", str(self.work)]
        with patch("sys.argv", argv), patch.object(tools, "build_tools") as build:
            tools.main()
        self.assertEqual(set(build.call_args.kwargs["dependencies"]), {"clap", "duct", "serde", "serde_json"})
        for name in ["git_environment", "git_ancestry", "main_history_event"]:
            self.assertEqual((self.work / f"src/{name}.rs").read_bytes(),
                             (ROOT / f"xtask/src/{name}.rs").read_bytes())
        self.assertEqual((self.work / "src/main.rs").read_bytes(),
                         (ROOT / "xtask/src/bin/main-history-event.rs").read_bytes())


if __name__ == "__main__":
    unittest.main()
