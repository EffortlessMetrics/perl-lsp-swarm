"""Exercise the non-publishing preparation entrypoint on a committed Cargo workspace."""
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
import crate_archives as guard


class Preparation(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.temp = Path(tmp.name)
        self.repo = self.temp / "workspace"
        self.repo.mkdir()
        self.receipt = self.temp / "crate-archives.json"
        self.env = {**os.environ, "CARGO_NET_OFFLINE": "true"}
        for name in ["justfile", "scripts/crate_archives.py", ".github/workflows/publish-crates.yml",
                     "scripts/ci/check_publish_package_contents.py", "scripts/tests/test-publish-topo.py", "scripts/bash_binary.py",
                     "scripts/publish-topo.py", "scripts/generate_release_topology.py",
                     "scripts/release_subject_projection.py", "scripts/release_vsix_mapping.py",
                     "scripts/release_topology_json.py"]:
            dest = self.repo / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, dest)
        (self.repo / ".gitignore").write_text("/target/\n__pycache__/\n")
        (self.repo / "Cargo.toml").write_text(
            '[workspace]\nmembers=["lib", "tool"]\nresolver="2"\n[workspace.package]\n'
            'rust-version = "1.85"\n[workspace.metadata.publish]\nallow=["tool", "lib"]\n')
        for name in ("lib", "tool"):
            crate = self.repo / name
            (crate / "src").mkdir(parents=True)
            (crate / "src/lib.rs").write_text("pub fn hello() {}\n")
            (crate / "Cargo.toml").write_text(
                f'[package]\nname="{name}"\nversion="1.0.0"\nedition="2021"\n'
                '[package.metadata]\nkeep=true\n')
        with (self.repo / "tool/Cargo.toml").open("a") as out:
            out.write('[dependencies]\nlib={path="../lib",version="1.0.0"}\n')
        with (self.repo / "lib/Cargo.toml").open("a") as out:
            out.write('[target.\'cfg(unix)\'.dev-dependencies.tool]\npath="../tool"\nversion="1.0.0"\n')
        (self.repo / ".gitattributes").write_text("*.rs text eol=lf\n")
        fixture_version = self.call("cargo", "--version").stdout.split()[1]
        (self.repo / "rust-toolchain.toml").write_text(f'[toolchain]\nchannel="{fixture_version}"\n')
        self.call("git", "init", "-q")
        self.call("cargo", "generate-lockfile", "--offline")
        self.commit()

    def call(self, *argv, check=True):
        p = subprocess.run(argv, cwd=self.repo, env=self.env, capture_output=True, text=True)
        if check:
            self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        return p

    def commit(self):
        self.call("git", "add", ".")
        self.call("git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                  "commit", "-qm", "fixture")
        self.sha = self.call("git", "rev-parse", "HEAD").stdout.strip()

    def run_prep(self, *args, check=True):
        return self.call(sys.executable, "scripts/crate_archives.py", "prepare", "--receipt",
                         self.receipt, "--expected-sha", self.sha, *args, check=check)

    def test_clean_and_reviewed_rebuild_then_wrong_sha_dirty_or_different_subject(self):
        self.run_prep("--archive-dir", self.temp / "staged")
        raw = self.receipt.read_bytes()
        rows = json.loads(raw)["crates"]
        self.assertEqual([r["name"] for r in rows], ["lib", "tool"])
        for row in rows:
            archive = self.temp / "staged/package" / (row["name"] + "-1.0.0.crate")
            self.assertEqual(archive.stat().st_size, row["compressed_bytes"])
            self.assertEqual(hashlib.sha256(archive.read_bytes()).hexdigest(), row["sha256"])
        digest = hashlib.sha256(raw).hexdigest()
        self.run_prep("--reviewed-sha256", digest)
        self.assertIn("candidate SHA", self.run_prep("--expected-sha", "0"*40, check=False).stderr)
        (self.repo / "lib/src/lib.rs").write_text("pub fn changed() {}\n")
        self.assertNotEqual(self.run_prep(check=False).returncode, 0)
        self.commit()
        result = self.run_prep("--reviewed-sha256", digest, check=False)
        self.assertIn("differs from the reviewed", result.stderr)
        self.assertFalse(self.receipt.exists())

    def test_stale_output_missing_product_and_registry_failure(self):
        old = self.repo / "target/package"
        old.mkdir(parents=True)
        (old / "tool-1.0.0.crate").write_bytes(b"stale")
        # Keep real cargo metadata; inject a packager returning success without output.
        bindir = self.temp / "bin"
        bindir.mkdir()
        real = shutil.which("cargo")
        shim = bindir / "cargo"
        shim.write_text('#!/bin/sh\nif [ "$1" = package ] && [ "$2" != --list ]; then exit 0; fi\n'
                        'exec "$FIXTURE_CARGO" "$@"\n')
        shim.chmod(0o755)
        self.env.update(PATH=str(bindir) + os.pathsep + self.env["PATH"], FIXTURE_CARGO=real)
        result = self.run_prep(check=False)
        self.assertNotEqual(result.returncode, 0)
        rows = json.loads(self.receipt.read_bytes())["crates"]
        self.assertEqual([r["status"] for r in rows], ["not_proven", "not_proven"])
        self.assertIn("No such file", rows[0]["reason"])
        # Restore the real packager and force an unavailable dependency, offline.
        self.env["PATH"] = os.environ["PATH"]
        manifest = self.repo / "tool/Cargo.toml"
        with manifest.open("a") as out:
            out.write('missing-fixture-registry-crate="=98.76.54"\n')
        self.commit()
        self.assertNotEqual(self.run_prep(check=False).returncode, 0)
        self.assertFalse(self.receipt.exists() and all(r["status"] == "pass" for r in json.loads(self.receipt.read_bytes())["crates"]))

    def test_real_just_preparation_and_unpatched_publisher_subject(self):
        self.call("just", "publish-dry-run")
        receipt = self.repo / "target/receipts/crate-archives.json"
        shutil.copyfile(receipt, self.receipt)
        self.assertEqual([row["status"] for row in json.loads(receipt.read_bytes())["crates"]], ["pass", "pass"])
        # Exercise Cargo's single-package upload inputs without any network.
        # The local registry contains precisely the sibling bytes Cargo rehearsed.
        for name in ("lib", "tool"):
            self.call(sys.executable, "scripts/crate_archives.py", "strip", name + "/Cargo.toml")
        self.call("cargo", "package", "--no-verify", "--allow-dirty", "-p", "lib", "-p", "tool")
        self.call("git", "restore", "--", "lib/Cargo.toml", "tool/Cargo.toml", "Cargo.lock")
        self.env["CARGO_HOME"] = str(self.temp / "cargo-home")
        Path(self.env["CARGO_HOME"]).mkdir()
        (Path(self.env["CARGO_HOME"]) / "config.toml").write_text(
            '[source.crates-io]\nreplace-with="fixture"\n[source.fixture]\nlocal-registry='
            + json.dumps(str(self.repo / "target/package/tmp-registry")) + "\n")
        for name in ("lib", "tool"):
            manifest = name + "/Cargo.toml"
            self.call(sys.executable, "scripts/crate_archives.py", "strip", manifest)
            # Execute the workflow's literal transformed listing and verification
            # commands together. An unlocked listing rewrites the tracked lock.
            job = yaml.safe_load((self.repo / ".github/workflows/publish-crates.yml").read_text())["jobs"]["publish"]
            body = next(step["run"] for step in job["steps"] if step["name"] == "Publish all crates")
            prelude = body[body.index('cp Cargo.lock "$attempt_lock"'):body.index('  assert_only_manifest_dirty "$MANIFEST_REL"')]
            self.env.update(CRATE=name, VERSION="1.0.0", MANIFEST_PATH=str(self.repo / manifest),
                            RUNNER_TEMP=str(self.temp), attempt_lock=str(self.temp / "Cargo.lock"))
            self.call("bash", "-eu", "-c", prelude)
            if name == "lib":
                source = self.repo / "lib/src/lib.rs"
                clean = source.read_bytes()
                source.write_bytes(clean.replace(b"\n", b"\r\n"))
                self.assertEqual(self.call("git", "diff", "--quiet", "--", "lib/src/lib.rs").returncode, 0)
                result = self.call(sys.executable, "scripts/crate_archives.py", "verify-publish-input",
                                   name, "1.0.0", "--receipt", receipt, check=False)
                self.assertIn("differs from reviewed archive bytes", result.stderr)
                source.write_bytes(clean)
            self.assertNotIn("Cargo.lock", self.call("git", "diff", "--name-only").stdout.splitlines())
            self.call("git", "restore", "--", manifest, "Cargo.lock")

    def test_partial_sealed_topology_and_requested_override_refuse(self):
        self.run_prep()
        receipt = json.loads(self.receipt.read_bytes())
        topology = {"published_crates": [
            {"name":name, "version":"1.0.0", "package_path":name, "publish_order":order}
            for order, name in enumerate(("lib", "tool"), 1)
        ]}
        guard.check_reviewed_inventory(receipt, topology, self.sha)
        with self.assertRaisesRegex(ValueError, "differs from release topology"):
            guard.check_reviewed_inventory(receipt | {"crates": receipt["crates"][:1]}, topology, self.sha)
        with self.assertRaisesRegex(ValueError, "invalid compressed"):
            rows = [r | {"limit_bytes":99999999} for r in receipt["crates"]]
            guard.check_reviewed_inventory(receipt | {"crates":rows}, topology, self.sha)
        self.assertIn("unrecognized arguments", self.run_prep("--limit", "99999999", check=False).stderr)

    def test_filtered_source_bytes_refuse_before_credentials(self):
        path = self.repo / "tool/src/lib.rs"
        path.write_bytes(path.read_bytes().replace(b"\n", b"\r\n"))
        self.call("git", "diff", "--quiet", "HEAD")
        self.assertIn("package input differs from candidate bytes", self.run_prep(check=False).stderr)

    def test_stale_lock_is_refused_without_changing_the_checkout(self):
        lock = self.repo / "Cargo.lock"
        lock.write_text("version = 4\n")
        self.commit()
        self.assertNotEqual(self.run_prep(check=False).returncode, 0)
        self.assertEqual(lock.read_text(), "version = 4\n")

    def test_cross_component_dev_edge_selects_canonical_order(self):
        manifest = self.repo / "tool/Cargo.toml"
        manifest.write_text(manifest.read_text().split("[dependencies]")[0])
        self.call("cargo", "generate-lockfile", "--offline")
        self.commit()
        p = self.run_prep()
        packaging = [line.split()[1] for line in p.stderr.splitlines() if line.strip().startswith("Packaging ")]
        # The first selected product is tool. Cargo may additionally stage it as a
        # dependency of the second selection, after the dev edge has been stripped.
        self.assertEqual(packaging[0], "tool")
        self.assertEqual([r["name"] for r in json.loads(self.receipt.read_bytes())["crates"]], ["tool","lib"])

    def test_source_only_oversize_is_in_complete_receipt(self):
        (self.repo / "tool/payload").write_bytes(random.Random(198).randbytes(guard.UPLOAD_LIMIT))
        self.commit()
        self.assertNotEqual(self.run_prep(check=False).returncode, 0)
        first, second = json.loads(self.receipt.read_bytes())["crates"]
        self.assertEqual(first["status"], "pass")
        self.assertEqual(second["status"], "oversized")
        self.assertLess(second["headroom_bytes"], 0)


class PublisherWiring(unittest.TestCase):
    def test_reviewed_digest_and_full_rehearsal_precede_registry_token(self):
        workflow = yaml.safe_load((ROOT / ".github/workflows/publish-crates.yml").read_text())
        compute = workflow["jobs"]["compute-order"]
        (handoff,) = [s for s in compute["steps"] if s.get("id") == "handoff"]
        self.assertIn('.build_evidence.subjects[] | select(.path == "evidence/crate-archives.json")', handoff["run"])
        self.assertIn('test "$actual_manifest_sha256" = "$MANIFEST_SHA256"', handoff["run"])
        self.assertIn('sha256sum release-candidate/evidence/crate-archives.json', handoff["run"])
        self.assertEqual(compute["outputs"]["archive_receipt_sha256"], "${{ steps.handoff.outputs.archive_receipt_sha256 }}")
        job = workflow["jobs"]["publish"]
        self.assertEqual(job["needs"], "compute-order")
        steps = job["steps"]
        (verify,) = [s for s in steps if "scripts/crate_archives.py prepare" in s.get("run", "")]
        self.assertNotIn("if", verify)
        self.assertNotIn("continue-on-error", verify)
        self.assertIn('--reviewed-sha256 "$RECEIPT_SHA256"', verify["run"])
        self.assertEqual(verify["env"]["RECEIPT_SHA256"], "${{ needs.compute-order.outputs.archive_receipt_sha256 }}")
        (publish,) = [s for s in steps if "secrets.CARGO_REGISTRY_TOKEN" in str(s)]
        self.assertLess(steps.index(verify), steps.index(publish))
        self.assertEqual(publish["if"], "inputs.dry_run != true")
        self.assertIn('CARGO_RESOLVER_LOCKFILE_PATH="$attempt_lock" cargo publish -p', publish["run"])
        self.assertLess(publish["run"].index(" verify-publish-input "), publish["run"].index('cargo publish -p "$CRATE"'))


class Boundary(unittest.TestCase):
    def test_exact_compressed_boundary_and_archive_identity(self):
        # Legal zero padding following a gzip member lets the oracle set the wire size exactly.
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            source = base / "Cargo.toml"
            source.write_bytes(b'[package]\nname="sample"\nversion="1.0.0"\n')
            path = base / "sample-1.0.0.crate"
            def archive(manifest, sha):
                stream = io.BytesIO()
                with tarfile.open(fileobj=stream, mode="w") as tar:
                    for name, value in (("Cargo.toml", manifest), ("Cargo.toml.orig", source.read_bytes()),
                                        (".cargo_vcs_info.json", json.dumps({"git":{"sha1":sha},"path_in_vcs":"sample"}).encode())):
                        entry = tarfile.TarInfo("sample-1.0.0/" + name)
                        entry.size = len(value)
                        tar.addfile(entry, io.BytesIO(value))
                return gzip.compress(stream.getvalue(), mtime=0)
            def measure():
                return guard.measure(path, "sample", "1.0.0", "a"*40, "sample", source)
            data = archive(source.read_bytes(), "a"*40)
            for size, status in [(10485760, "pass"), (10485761, "oversized")]:
                path.write_bytes(data.ljust(size, b"\0"))
                self.assertEqual((measure()["status"], measure()["headroom_bytes"]), (status, 10485760-size))
            for old, new in [(b"sample", b"wrong"), (b"1.0.0", b"1.0.1")]:
                path.write_bytes(archive(source.read_bytes().replace(old, new), "a"*40))
                with self.assertRaisesRegex(ValueError, "wrong packaged name/version"):
                    measure()
            path.write_bytes(archive(source.read_bytes(), "b"*40))
            with self.assertRaisesRegex(ValueError, "wrong candidate"):
                measure()


if __name__ == "__main__":
    unittest.main()
