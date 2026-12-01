#!/usr/bin/env python3
"""Prepare and measure the complete crates.io rehearsal, without publishing."""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from pathlib import Path

from ci.check_publish_package_contents import check_package
from generate_release_topology import cargo_metadata, derive_crates, git_head

# crates.io src/config/publish_limits.rs and controllers/krate/publish.rs.
# No reviewed per-crate registry grants for this workspace (#19266).
UPLOAD_LIMIT = 10 * 1024 * 1024
DEV_DEP_TABLE = re.compile(
    r"^\[(?:dev-dependencies(?:\.[^\]\r\n]+)?"
    r"|target\.[^\]\r\n]+\.dev-dependencies(?:\.[^\]\r\n]+)?)\].*?(?=^\[|\Z)",
    flags=re.MULTILINE | re.DOTALL,
)


def strip_dev_dependencies(path):
    """Apply the publisher's manifest-only edit and reject unsupported forms."""
    original = path.read_text(encoding="utf-8")
    stripped = DEV_DEP_TABLE.sub("", original)
    expected = tomllib.loads(original)
    for table in [expected, *expected.get("target", {}).values()]:
        table.pop("dev-dependencies", None)
    # Dropping the only table for a target also drops its implicit TOML parents.
    actual = tomllib.loads(stripped)
    for document in (expected, actual):
        if "target" in document:
            document["target"] = {key: value for key, value in document["target"].items() if value}
            if not document["target"]:
                del document["target"]
    if actual != expected:
        raise ValueError(f"unsupported dev-dependency transform in {path}")
    path.write_text(stripped, encoding="utf-8")


def measure(path, name, version, source_sha, package_path, manifest):
    prefix = f"{name}-{version}/"
    if path.is_symlink():
        raise ValueError(f"expected a regular archive: {path}")
    with path.open("rb") as data:
        digest = hashlib.file_digest(data, "sha256").hexdigest()
        size = os.fstat(data.fileno()).st_size
        data.seek(0)
        with tarfile.open(fileobj=data, mode="r:gz") as archive:
            def read_member(member):
                matches = [m for m in archive.getmembers() if m.name == prefix + member]
                if len(matches) != 1 or not matches[0].isreg():
                    raise ValueError(f"missing or ambiguous {member} for {name}@{version}")
                return archive.extractfile(matches[0]).read()

            package = tomllib.loads(read_member("Cargo.toml").decode())["package"]
            vcs = json.loads(read_member(".cargo_vcs_info.json"))
            if (package["name"], package["version"]) != (name, version):
                raise ValueError(f"wrong packaged name/version for {name}@{version}")
            if vcs["git"]["sha1"] != source_sha or vcs["path_in_vcs"] != package_path:
                raise ValueError(f"wrong candidate in {name}@{version}")
            if read_member("Cargo.toml.orig") != manifest.read_bytes():
                raise ValueError(f"wrong publish manifest in {name}@{version}")
    return {
        "name": name, "version": version, "package_path": package_path, "sha256": digest,
        "compressed_bytes": size, "limit_bytes": UPLOAD_LIMIT, "headroom_bytes": UPLOAD_LIMIT - size,
        "status": "pass" if size <= UPLOAD_LIMIT else "oversized",
    }


def check_reviewed_inventory(receipt, topology, source_sha):
    """Bind the receipt to the subjects and order already verified by release topology."""
    rows = receipt["crates"]
    if (receipt["source_sha"] != source_sha or type(receipt["producer_exit"]) is not int
            or receipt["producer_exit"] != 0 or not rows or type(receipt["schema_version"]) is not int
            or receipt["schema_version"] != 1 or not re.fullmatch("[0-9a-f]{64}", receipt["lock_sha256"])
            or not receipt["cargo"].startswith("cargo ")):
        raise ValueError("incomplete or wrong-candidate crate archive receipt")
    expected = [(r["publish_order"], r["name"], r["version"], r["package_path"])
                for r in topology["published_crates"]]
    measured = [(i, r["name"], r["version"], r["package_path"]) for i, r in enumerate(rows, 1)]
    if measured != expected:
        raise ValueError("crate archive receipt differs from release topology")
    for row in rows:
        size = row["compressed_bytes"]
        if (row["status"] != "pass" or type(size) is not int or not 0 < size <= UPLOAD_LIMIT
                or row["limit_bytes"] != UPLOAD_LIMIT or row["headroom_bytes"] != UPLOAD_LIMIT - size
                or not re.fullmatch("[0-9a-f]{64}", row["sha256"])):
            raise ValueError(f"invalid compressed archive measurement for {row['name']}")


def record_subject(work, target, subject, head, staging):
    name, version = subject["name"], subject["version"]
    manifest = work / subject["package_path"] / "Cargo.toml"
    archive = target / "package" / f"{name}-{version}.crate"
    row = measure(archive, name, version, head, subject["package_path"], manifest)
    if staging and row["status"] == "pass":
        dest = staging / "package" / archive.name
        dest.parent.mkdir(parents=True, exist_ok=True)
        with dest.open("xb") as output, archive.open("rb") as data:
            shutil.copyfileobj(data, output)
    return row


def package(root, target, names):
    # Cargo may update its lockfile after the manifest-only transformation. Seed its
    # private lock from the exact candidate and keep the publisher's lock pristine.
    lock = target / "Cargo.lock"
    shutil.copyfile(root / "Cargo.lock", lock)
    command = ["cargo", "package", "--no-verify", "--allow-dirty", "--target-dir",
               str(target), "--config", f"resolver.lockfile-path={json.dumps(str(lock))}"]
    for name in names:
        command.extend(["-p", name])
    subprocess.run(command, cwd=root, check=True)


def prepare(args):
    root = Path.cwd().resolve()
    if args.receipt.exists():
        if subprocess.run(["git", "ls-files", "--error-unmatch", "--", str(args.receipt.resolve())],
                          capture_output=True).returncode == 0:
            raise ValueError("receipt path belongs to the candidate source")
        if not args.receipt.is_file() or args.receipt.is_symlink():
            raise ValueError("receipt output must be a regular file")
        old = json.loads(args.receipt.read_bytes())
        if not isinstance(old, dict) or old.get("schema_version") != 1 or "crates" not in old or "source_sha" not in old:
            raise ValueError("output already contains a different document")
        args.receipt.unlink()
    head = git_head(root)
    if args.expected_sha is not None and args.expected_sha != head:
        raise ValueError("checkout differs from expected candidate SHA")
    subprocess.run(["git", "diff", "--quiet", "HEAD", "--"], check=True)
    if subprocess.check_output(["git", "ls-files", "--others", "--exclude-standard"]):
        raise ValueError("untracked candidate inputs; commit or isolate the release checkout")
    with tempfile.TemporaryDirectory(prefix="crate-rehearsal-") as directory:
        work = Path(directory) / "source"
        subprocess.run(["git", "clone", "--quiet", "--shared", "--no-checkout", str(root), str(work)], check=True)
        subprocess.run(["git", "checkout", "--quiet", "--detach", head], cwd=work, check=True)
        cargo = subprocess.check_output(["cargo", "--version"], cwd=work, text=True).strip()
        pin = tomllib.loads((work / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
        if cargo.split()[1] != pin:
            raise ValueError(f"packaging requires the candidate pin {pin}, got {cargo}")
        lock_sha = hashlib.sha256((work / "Cargo.lock").read_bytes()).hexdigest()
        metadata = cargo_metadata(work)
        order = json.loads(subprocess.check_output(
            [sys.executable, "scripts/publish-topo.py"], cwd=work, input=json.dumps(metadata).encode()))
        paths = {p["name"]: Path(p["manifest_path"]) for p in metadata["packages"]
                 if p["id"] in metadata["workspace_members"]}
        subjects = [r | {"package_path": paths[r["name"]].parent.relative_to(work).as_posix()} for r in order]
        # Cargo stages selected siblings in its own temporary registry, including their
        # real checksums in each downstream lockfile. A patch.path rehearsal changes
        # Cargo.lock inside the archive and cannot establish the publisher's identity.
        dependencies = {r["name"]: r["internal_dependencies"] for r in derive_crates(metadata, work)}
        for subject in subjects:
            name = subject["name"]
            if check_package(name, root / subject["package_path"] / "Cargo.toml", root, candidate_root=work):
                raise ValueError(f"unexpected package contents for {name}")
            strip_dev_dependencies(paths[name])
        rows = []
        # Select one subject per invocation in publish order. Cargo may sort multiple
        # -p arguments differently after the dev-only ordering edges disappear.
        # Include only its already-selected siblings to populate Cargo's staging registry.
        staging_sets = {}
        measured_siblings = {}
        producer_exit = 0
        for subject in subjects:
            name = subject["name"]
            siblings = {name}
            for dependency in dependencies[name]:
                siblings.update(staging_sets[dependency])
            staging_sets[name] = siblings
            try:
                with tempfile.TemporaryDirectory(dir=directory) as output:
                    package_target = Path(output)
                    package(work, package_target, sorted(siblings))
                    for sibling in siblings - {name}:
                        filename, digest = measured_siblings[sibling]
                        product = package_target / "package" / filename
                        with product.open("rb") as data:
                            if hashlib.file_digest(data, "sha256").hexdigest() != digest:
                                raise ValueError(f"staged dependency differs from reviewed {sibling}")
                    row = record_subject(work, package_target, subject, head, args.archive_dir)
                    measured_siblings[name] = (f"{name}-{subject['version']}.crate", row["sha256"])
            except (ValueError, OSError, KeyError, tarfile.TarError, subprocess.CalledProcessError) as error:
                producer_exit = 1
                row = subject | {"status": "not_proven", "reason": str(error)}
            rows.append(row)
    receipt = {"schema_version": 1, "source_sha": head, "cargo": cargo, "lock_sha256": lock_sha,
               "producer_exit": producer_exit, "crates": rows}
    raw = (json.dumps(receipt, indent=2) + "\n").encode()
    for row in sorted((r for r in rows if "compressed_bytes" in r),
                      key=lambda r: r["compressed_bytes"], reverse=True)[:5]:
        print(f"{row['name']}@{row['version']}: {row['compressed_bytes']} bytes, "
              f"{row['headroom_bytes']} bytes remaining")
    for row in rows:
        if row["status"] != "pass":
            print(f"{row['name']}@{row['version']}: {row['status']} {row.get('reason', '')}", file=sys.stderr)
    if args.reviewed_sha256 is not None and hashlib.sha256(raw).hexdigest() != args.reviewed_sha256:
        raise ValueError("fresh archive inventory differs from the reviewed candidate receipt")
    args.receipt.parent.mkdir(parents=True, exist_ok=True)
    args.receipt.write_bytes(raw)
    if producer_exit or any(r["status"] != "pass" for r in rows):
        raise ValueError(f"archive inventory failed; see {args.receipt}")


def verify_publish_input(args):
    root = Path.cwd().resolve()
    receipt = json.loads(args.receipt.read_bytes())
    head = git_head(root)
    if receipt["source_sha"] != head:
        raise ValueError("reviewed receipt is for a different candidate")
    (row,) = [r for r in receipt["crates"] if r["name"] == args.name and r["version"] == args.version]
    relative = Path(row["package_path"]) / "Cargo.toml"
    subprocess.run(["git", "diff", "--quiet", "HEAD", "--", ".", ":(exclude)" + relative.as_posix()], check=True)
    manifest = root / relative
    original = subprocess.check_output(["git", "show", f"HEAD:{relative.as_posix()}"])
    with tempfile.TemporaryDirectory(prefix="publish-input-") as directory:
        target = Path(directory)
        transformed = target / "Cargo.toml"
        transformed.write_bytes(original)
        strip_dev_dependencies(transformed)
        if transformed.read_bytes() != manifest.read_bytes():
            raise ValueError(f"live publisher transform differs for {args.name}")
        # Measure the literal live source (Git's eol filters can hide a byte change).
        package(root, target, [args.name])
        archive = target / "package" / f"{args.name}-{args.version}.crate"
        current = measure(archive, args.name, args.version, head, row["package_path"], manifest)
        if current["status"] != "pass" or current != row:
            raise ValueError(f"{args.name}@{args.version} differs from reviewed archive bytes")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    prod = sub.add_parser("prepare")
    prod.add_argument("--expected-sha")
    prod.add_argument("--receipt", type=Path, default=Path("target/receipts/crate-archives.json"))
    prod.add_argument("--reviewed-sha256", help="digest of the approved archive receipt")
    prod.add_argument("--archive-dir", type=Path, help="stage measured archives for offline install checks")
    strip = sub.add_parser("strip")
    strip.add_argument("manifest", type=Path)
    verify = sub.add_parser("verify-publish-input")
    verify.add_argument("name")
    verify.add_argument("version")
    verify.add_argument("--receipt", required=True, type=Path)
    args = parser.parse_args()
    try:
        if args.command == "prepare":
            prepare(args)
        elif args.command == "strip":
            strip_dev_dependencies(args.manifest)
        else:
            verify_publish_input(args)
    except (OSError, ValueError, RuntimeError, KeyError, tarfile.TarError, subprocess.CalledProcessError) as error:
        sys.exit(f"crate archive verification failed: {error}")


if __name__ == "__main__":
    main()
