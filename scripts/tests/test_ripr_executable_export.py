"""Execute the real diagnostic exporter with owned fixture executables; no Cargo."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

from test_ripr_host_build_order import WORKFLOW, bash_run, field, steps

ROOT = Path(__file__).resolve().parents[2]
EXPORTER = Path(os.environ.get(
    "RIPR_EXPORTER_UNDER_TEST", ROOT / "scripts/ci/export-ripr-executable.sh"))
VERSION = "ripr 0.11.0 (" + "9" * 40 + ")"


class ExportTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="ripr-executable-test-")
        self.addCleanup(self.temporary.cleanup)
        self.work = Path(self.temporary.name)
        self.repo = self.work / "repo"
        self.repo.mkdir()
        self.handoff = self.work / "handoff"
        self.handoff.mkdir()
        self.artifact = self.handoff / "ripr-executable"
        self.script = self.repo / "scripts/ci/export-ripr-executable.sh"
        self.script.parent.mkdir(parents=True)
        shutil.copyfile(EXPORTER, self.script)
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith("GIT_") and k != "BASH_ENV"}
        self.git("init", "--quiet", "--template=")
        self.git("add", "scripts")
        self.git("commit", "--quiet", "-m", "fixture base")
        base = self.git("rev-parse", "HEAD")
        self.git("commit", "--quiet", "--allow-empty", "-m", "fixture head")
        self.head = self.git("rev-parse", "HEAD")
        self.binary = self.work / "fixture-ripr"
        self.binary.write_text("#!/bin/sh\n[ \"$1\" = --version ] || exit 2\n"
                               f"printf '%s\\n' '{VERSION}'\n")
        self.binary.chmod(0o755)
        self.sha = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        self.env.update(
            RIPR_FRESHNESS_HANDOFF=str(self.handoff), RIPR_FRESHNESS_TOKEN="123/2/fixture",
            RIPR_GIT_REPOSITORY="https://github.com/example/ripr.git", RIPR_GIT_REV="9" * 40,
            RIPR_VERSION="0.11.0", RIPR_BASE_SHA=base, RIPR_EVALUATED_SHA=self.head,
            GITHUB_RUN_ID="123", GITHUB_RUN_ATTEMPT="2",
            MEASUREMENT_IMAGE_ID="sha256:" + "a" * 64,
            MEASUREMENT_IMAGE_DIGEST="rust@sha256:" + "b" * 64)

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", *args],
            cwd=self.repo, env=self.env, text=True, stderr=subprocess.PIPE).strip()

    def run_script(self, mode="export", *, changes=None, sha=None, version=VERSION):
        command = ["bash", str(self.script), mode]
        if mode == "export":
            command += [str(self.binary), self.sha if sha is None else sha, version,
                        "rustc 1.100.0 (fixture)", "cargo 1.100.0 (fixture)"]
        return subprocess.run(command, cwd=self.repo, env=self.env | (changes or {}),
                              text=True, capture_output=True, timeout=10)

    def export_ok(self):
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads((self.artifact / "manifest.json").read_text())

    def test_exact_bytes_manifest_and_host_readback(self):
        manifest = self.export_ok()
        self.assertEqual({p.name for p in self.artifact.iterdir()}, {"ripr", "manifest.json"})
        self.assertEqual((self.artifact / "ripr").read_bytes(), self.binary.read_bytes())
        self.assertEqual(manifest["binary"], {
            "file": "ripr", "sha256": self.sha, "bytes": self.binary.stat().st_size,
            "observed_version": VERSION})
        self.assertEqual(manifest["requested_source"], {
            "repository": self.env["RIPR_GIT_REPOSITORY"], "revision": "9" * 40,
            "version": "0.11.0"})
        self.assertEqual(manifest["subject"], {"base": self.env["RIPR_BASE_SHA"], "head": self.head})
        self.assertEqual(manifest["run"], {"id": "123", "attempt": "2", "freshness_token": "123/2/fixture"})
        self.assertEqual(manifest["image"], {"id": self.env["MEASUREMENT_IMAGE_ID"],
                                             "digest": self.env["MEASUREMENT_IMAGE_DIGEST"]})
        self.assertEqual(manifest["toolchain"], {"rustc": "rustc 1.100.0 (fixture)",
                                                 "cargo": "cargo 1.100.0 (fixture)"})
        self.assertEqual(manifest["kind"], "ripr_executable_diagnostic")
        self.assertEqual(self.run_script("verify").returncode, 0)
        self.assertEqual((self.artifact / "ripr").stat().st_mode & 0o777, 0o555)
        self.assertTrue((self.artifact / "manifest.json").stat().st_mode & 0o004)
        self.assertTrue(self.artifact.stat().st_mode & 0o005)

    def test_missing_binary_and_observation_mismatches_publish_nothing(self):
        for defect in ["missing", "nonexecutable", "hash", "version"]:
            with self.subTest(defect=defect):
                self.export_ok()  # A failed replacement must not retain a stale success.
                original = self.binary.read_bytes()
                if defect == "missing":
                    self.binary.unlink()
                elif defect == "nonexecutable":
                    self.binary.chmod(0o644)
                result = self.run_script(sha="0" * 64 if defect == "hash" else None,
                                         version="different version" if defect == "version" else VERSION)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.artifact.exists())
                self.assertEqual(list(self.handoff.glob(".ripr-executable.*")), [])
                self.binary.write_bytes(original)
                self.binary.chmod(0o755)

    def test_output_io_failure_cannot_publish(self):
        blocked = self.work / "blocked-handoff"
        blocked.write_text("a file cannot contain an artifact directory")
        result = self.run_script(changes={"RIPR_FRESHNESS_HANDOFF": str(blocked)})
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.artifact.exists())

    def test_partial_copy_and_changed_copy_never_publish(self):
        tools = self.work / "fault-tools"
        tools.mkdir()
        copy = tools / "cp"
        real_copy = shutil.which("cp")
        for defect in ["partial", "changed"]:
            with self.subTest(defect=defect):
                self.export_ok()
                if defect == "partial":
                    copy.write_text('#!/bin/sh\nprintf partial > "$3"\nexit 74\n')
                else:
                    copy.write_text(f'#!/bin/sh\n"{real_copy}" "$@"\n'
                                    'printf "# changed copy\\n" >> "$3"\n')
                copy.chmod(0o755)
                result = self.run_script(changes={"PATH": str(tools) + os.pathsep + self.env["PATH"]})
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.artifact.exists())
                self.assertEqual(list(self.handoff.glob(".ripr-executable.*")), [])

    def test_host_rejects_stale_run_subject_source_and_image(self):
        self.export_ok()
        for key in ["GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "RIPR_FRESHNESS_TOKEN",
                    "RIPR_GIT_REV", "RIPR_VERSION", "RIPR_EVALUATED_SHA",
                    "MEASUREMENT_IMAGE_ID", "MEASUREMENT_IMAGE_DIGEST"]:
            with self.subTest(key=key):
                self.assertNotEqual(self.run_script("verify", changes={key: "other"}).returncode, 0)

    def test_host_rejects_changed_bytes_manifest_and_extra_member(self):
        for defect in ["bytes", "manifest", "extra", "symlink"]:
            with self.subTest(defect=defect):
                self.export_ok()
                binary = self.artifact / "ripr"
                if defect == "bytes":
                    binary.chmod(0o755)
                    binary.write_bytes(binary.read_bytes().replace(b"ripr", b"rIpr", 1))
                elif defect == "manifest":
                    manifest = self.artifact / "manifest.json"
                    manifest.chmod(0o644)
                    manifest.write_text("not json")
                elif defect == "extra":
                    (self.artifact / "unexpected").touch()
                else:
                    binary.unlink()
                    binary.symlink_to(self.binary)
                self.assertNotEqual(self.run_script("verify").returncode, 0)

    def test_requested_source_and_observed_version_remain_distinct(self):
        changes = {"RIPR_VERSION": "requested-other", "RIPR_GIT_REV": "8" * 40}
        result = self.run_script(changes=changes)
        self.assertEqual(result.returncode, 0, result.stderr)
        manifest = json.loads((self.artifact / "manifest.json").read_text())
        self.assertEqual(manifest["requested_source"]["version"], "requested-other")
        self.assertEqual(manifest["requested_source"]["revision"], "8" * 40)
        self.assertEqual(manifest["binary"]["observed_version"], VERSION)
        self.assertEqual(self.run_script("verify", changes=changes).returncode, 0)
        self.assertNotEqual(self.run_script("verify").returncode, 0)

    def workflow_fragment(self, fragment, **extra):
        env = self.env | dict(
            ripr_path=str(self.binary), ripr_sha256=self.sha, ripr_version=VERSION,
            rustc_version="rustc 1.100.0 (fixture)", cargo_version="cargo 1.100.0 (fixture)",
            image_id=self.env["MEASUREMENT_IMAGE_ID"], image_digest=self.env["MEASUREMENT_IMAGE_DIGEST"],
            GITHUB_ENV=str(self.work / "github-env")) | extra
        return subprocess.run(["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", fragment],
                              cwd=self.repo, env=env, text=True, capture_output=True, timeout=10)

    def optional_export_fragment(self):
        generation = bash_run(steps(WORKFLOW.read_text())["Generate PR evidence"])
        match = re.search(r"(?ms)^    if ! timeout .*?export-ripr-executable.sh export .*?^    fi$", generation)
        self.assertIsNotNone(match, "export must be optional inside the container")
        return match.group() + '\nexit "$ANALYSIS_STATUS"\n'

    def test_optional_export_preserves_success_and_failed_analysis(self):
        fragment = self.optional_export_fragment()
        for status in ["0", "47"]:
            for broken in [False, True]:
                with self.subTest(status=status, broken=broken):
                    result = self.workflow_fragment(fragment, ANALYSIS_STATUS=status,
                                                    ripr_sha256="0" * 64 if broken else self.sha)
                    self.assertEqual(result.returncode, int(status), result.stderr)
                    self.assertEqual(self.artifact.exists(), not broken)

    def test_stalled_copied_binary_times_out_without_changing_analysis(self):
        self.export_ok()
        self.binary.write_text('#!/bin/sh\n[ "$1" = --version ] || exit 2\n'
                               'if [ "$0" = "$RIPR_ORIGINAL_BINARY" ]; then\n'
                               f"  printf '%s\\n' '{VERSION}'; exit 0\nfi\n"
                               'printf entered > "$STALL_ENTERED"\nexec sleep 10\n')
        self.sha = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        observed = subprocess.check_output([str(self.binary), "--version"], text=True,
                                           env=self.env | {"RIPR_ORIGINAL_BINARY": str(self.binary)},
                                           timeout=2).strip()
        self.assertEqual(observed, VERSION)
        # Keep the real GNU timeout/process boundary with a shorter fixture clock.
        # Also force kill-after escalation by making the exporter ignore TERM.
        # Reject changes to the production timeout flags.
        tools = self.work / "timeout-tools"
        tools.mkdir()
        timeout = tools / "timeout"
        real_timeout = shutil.which("timeout")
        timeout.write_text('#!/bin/sh\n[ "$1" = --signal=TERM ] && '
                           '[ "$2" = --kill-after=5s ] && [ "$3" = 30s ] || exit 97\n'
                           'shift 3\n'
                           'if [ "$FORCE_KILL" = true ]; then\n'
                           f'  "{real_timeout}" --signal=TERM --kill-after=0.2s 1s '
                           'bash -c \'trap "" TERM; exec "$@"\' stalled-export "$@"\n'
                           'else\n'
                           f'  "{real_timeout}" --signal=TERM --kill-after=0.2s 1s "$@"\n'
                           'fi\n'
                           'status=$?\nprintf "%s\\n" "$status" > "$TIMEOUT_RESULT"\nexit "$status"\n')
        timeout.chmod(0o755)
        marker = self.work / "stall-entered"
        timeout_result = self.work / "timeout-result"
        for force_kill in [False, True]:
            for status in ["0", "47"]:
                with self.subTest(status=status, force_kill=force_kill):
                    marker.unlink(missing_ok=True)
                    timeout_result.unlink(missing_ok=True)
                    result = self.workflow_fragment(
                        self.optional_export_fragment(), ANALYSIS_STATUS=status,
                        PATH=str(tools) + os.pathsep + self.env["PATH"],
                        RIPR_ORIGINAL_BINARY=str(self.binary), STALL_ENTERED=str(marker),
                        TIMEOUT_RESULT=str(timeout_result), FORCE_KILL=str(force_kill).lower())
                    self.assertEqual(result.returncode, int(status), result.stderr)
                    self.assertEqual(marker.read_text(), "entered")
                    self.assertEqual(timeout_result.read_text(), "137\n" if force_kill else "124\n")
                    self.assertIn("::warning::RIPR executable export unavailable", result.stderr)
                    self.assertFalse(self.artifact.exists())
                    self.assertNotEqual(self.run_script("verify").returncode, 0)
                    self.assertEqual(list(self.handoff.glob("ripr-executable/*")), [])
                    # Forced death can leave private staging. It must never be
                    # accepted by verification or selected by the upload path.
                    if force_kill:
                        self.assertTrue(list(self.handoff.glob(".ripr-executable.*")))

    def test_host_readiness_is_bound_and_cannot_change_container_verdict(self):
        self.export_ok()
        generation = bash_run(steps(WORKFLOW.read_text())["Generate PR evidence"])
        fragment = generation[generation.index("executable_ready=false"):]
        for status in ["0", "47"]:
            for stale, unwritable in [(False, False), (True, False), (False, True)]:
                with self.subTest(status=status, stale=stale, unwritable=unwritable):
                    output = self.work / "github-env"
                    output.unlink(missing_ok=True)
                    result = self.workflow_fragment(
                        fragment, container_status=status,
                        GITHUB_RUN_ATTEMPT="other" if stale else "2",
                        GITHUB_ENV=str(self.work) if unwritable else str(output))
                    self.assertEqual(result.returncode, int(status), result.stderr)
                    if not unwritable:
                        self.assertEqual(output.read_text(),
                                         f"RIPR_EXECUTABLE_EXPORT_READY={str(not stale).lower()}\n")

    def test_optional_uploader_precedes_final_cache_save_and_receipts_keep_their_owner(self):
        parts = steps(WORKFLOW.read_text())
        upload = parts["Upload exact RIPR executable"]
        self.assertEqual(list(parts)[-2:], [
            "Upload exact RIPR executable", "Save memoized ripr-plus receipt",
        ])
        self.assertEqual(field(upload, "if"), "always() && env.RIPR_EXECUTABLE_EXPORT_READY == 'true'")
        self.assertEqual(field(upload, "continue-on-error"), "true")
        self.assertEqual(field(upload, "path", 10), "${{ env.RIPR_FRESHNESS_HANDOFF }}/ripr-executable/*")
        self.assertIn("github.run_id", field(upload, "name", 10))
        self.assertIn("github.run_attempt", field(upload, "name", 10))
        self.assertNotIn("ripr-executable", parts["Upload ripr PR evidence"])
        for name in ["Enforce new RIPR gap quality gate", "Validate PR evidence contracts"]:
            self.assertNotIn("RIPR_EXECUTABLE_EXPORT_READY", parts[name])
            self.assertNotEqual(field(parts[name], "continue-on-error"), "true")


if __name__ == "__main__":
    unittest.main()
