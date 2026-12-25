#!/usr/bin/env python3
"""Validate declared build evidence and observe exact post-strip archive bytes.

Receipt consistency and byte observations do not authenticate the builder or
prove that stripping produced the packaged bytes. The terminal manifest and
publication admission retain their separate obligations.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import tarfile
import zipfile
from pathlib import Path
from typing import Any

from release_archive_members import ArchiveMemberError, selected_member_digest
from release_build_identity import BuildIdentityError, ReleaseBuildIdentity
from release_terminal_manifest import ManifestError, validate_receipt

SCHEMA = "perl_lsp.release_package_evidence.v1"
HEX40 = __import__("re").compile(r"^[0-9a-f]{40}$")


class PackageEvidenceError(ValueError):
    """Package lineage could not be proven."""


def digest(path: Path) -> str:
    # Stream in bounded chunks: release archives and build outputs can be far
    # larger than a whole-file read wants to hold in memory.
    hasher = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            hasher.update(chunk)
    return hasher.hexdigest()


def canonical(value: object) -> bytes:
    return (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode("utf-8")


def load(path: Path, label: str) -> dict[str, Any]:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise PackageEvidenceError(f"{label} is not valid JSON: {path}") from error
    if not isinstance(value, dict):
        raise PackageEvidenceError(f"{label} must be an object")
    return value


def archive_member_digest(archive: Path, name: str) -> str:
    try:
        return selected_member_digest(archive, name)
    except ArchiveMemberError as error:
        raise PackageEvidenceError(str(error)) from error


# Spelled out because PureWindowsPath.is_reserved is deprecated since Python 3.13.
WINDOWS_RESERVED_NAME = re.compile(
    r"(?:CON|PRN|AUX|NUL|COM[0-9]|LPT[0-9])(?:\..*)?", re.IGNORECASE
)


def validate_windows_inventory(archive: Path, package_name: str) -> None:
    # Workflow package names, binaries, checksum and license files use ASCII.
    # Validate components before interpreting directories or folding case.
    entries: set[str] = set()
    prefixes: dict[str, tuple[str, bool]] = {}
    with zipfile.ZipFile(archive) as bundle:
        for info in bundle.infolist():
            raw = info.orig_filename
            parts = raw.removesuffix("/").split("/")
            if parts[0] != package_name or (len(parts) == 1 and not info.is_dir()):
                raise PackageEvidenceError("archive member outside expected package directory")
            for depth, part in enumerate(parts, 1):
                if (not re.fullmatch(r"[A-Za-z0-9_.-]+", part) or part.endswith(".")
                        or WINDOWS_RESERVED_NAME.fullmatch(part)):
                    raise PackageEvidenceError("noncanonical Windows package member")
                prefix = "/".join(parts[:depth])
                key = prefix.lower()
                directory = depth < len(parts) or raw.endswith("/")
                identity = (prefix, directory)
                if prefixes.setdefault(key, identity) != identity:
                    raise PackageEvidenceError("ambiguous Windows package member")
            if key in entries:
                raise PackageEvidenceError("archive has duplicate members")
            entries.add(key)


def build(
    receipt_path: Path,
    package_dir: Path,
    archive: Path,
    source_sha: str,
    version: str,
    target: str,
) -> dict[str, Any]:
    if not HEX40.fullmatch(source_sha):
        raise PackageEvidenceError("source SHA must be lowercase 40-hex")
    receipt = load(receipt_path, "build receipt")
    identity = receipt.get("input")
    if receipt.get("status") != "pass" or not isinstance(identity, dict):
        raise PackageEvidenceError("build receipt is not passing")
    if identity.get("source_revision") != source_sha or identity.get("release_version") != version or identity.get("target") != target:
        raise PackageEvidenceError("build receipt names another package subject")
    try:
        validated_identity = ReleaseBuildIdentity.from_mapping(identity)
        if validated_identity.artifact_role != "archive":
            raise PackageEvidenceError("build receipt identity is not archive-shaped")
        # Reuse the terminal consumer's receipt/packet contract. Both existing
        # producer routes remain supported here; final release admission may
        # require the narrower external-workflow execution class.
        if not isinstance(receipt.get("runner"), str) or not isinstance(receipt.get("build_execution"), str):
            raise PackageEvidenceError("build receipt execution fields must be strings")
        validate_receipt(
            receipt,
            validated_identity.as_dict(),
            allowed_build_executions={"adapter", "external_release_workflow"},
        )
    except (BuildIdentityError, ManifestError) as error:
        raise PackageEvidenceError(f"build receipt is invalid: {error}") from error
    rows = receipt.get("binaries")
    if not isinstance(rows, list) or len(rows) != 2:
        raise PackageEvidenceError("build receipt requires two binary records")

    workspace = Path.cwd().resolve(strict=True)
    package_dir = package_dir.resolve(strict=True)
    archive = archive.resolve(strict=True)
    for path, label in ((package_dir, "package directory"), (archive, "archive")):
        try:
            path.relative_to(workspace)
        except ValueError as error:
            raise PackageEvidenceError(f"{label} escapes workspace") from error
    expected_extension = ".zip" if "windows" in target else ".tar.gz"
    package_name = f"perllsp-{version}-{target}"
    if package_dir.name != package_name:
        raise PackageEvidenceError(f"package directory is not canonical: expected {package_name}")
    expected_archive = f"{package_name}{expected_extension}"
    if archive.name != expected_archive:
        raise PackageEvidenceError(
            f"archive name is not canonical: expected {expected_archive}, got {archive.name}"
        )
    if expected_extension == ".zip":
        validate_windows_inventory(archive, package_name)
    evidence: list[dict[str, str]] = []
    observed: set[str] = set()
    for row in rows:
        if not isinstance(row, dict):
            raise PackageEvidenceError("build receipt binary record is malformed")
        executable = row.get("executable")
        pre_strip = row.get("file_sha256")
        path_role = row.get("path_role")
        if not isinstance(executable, str) or executable in observed:
            raise PackageEvidenceError("build receipt binary identity is invalid")
        if not isinstance(pre_strip, str) or not isinstance(path_role, str):
            raise PackageEvidenceError("build receipt binary digest/path is missing")
        observed.add(executable)
        file_name = executable + (".exe" if "windows" in target else "")
        expected_path_role = f"target/{target}/release/{file_name}"
        if path_role != expected_path_role:
            raise PackageEvidenceError(f"build receipt path is not canonical: {path_role}")
        build_output = workspace / path_role
        if digest(build_output) != pre_strip:
            raise PackageEvidenceError(f"pre-strip build output digest mismatch: {executable}")
        packaged = package_dir / file_name
        post_strip = digest(packaged)
        member_path = f"{package_name}/{file_name}"
        if archive_member_digest(archive, member_path) != post_strip:
            raise PackageEvidenceError(f"archive member differs from packaged bytes: {member_path}")
        evidence.append(
            {
                "executable": executable,
                "member_path": member_path,
                "pre_strip_sha256": pre_strip,
                "post_strip_sha256": post_strip,
            }
        )
    if observed != {"perllsp", "perl-dap"}:
        raise PackageEvidenceError("package evidence requires perllsp and perl-dap")
    return {
        "schema_version": SCHEMA,
        "status": "pass",
        "source_revision": source_sha,
        "release_version": version,
        "target": target,
        "archive": {"name": archive.name, "sha256": digest(archive)},
        "binaries": evidence,
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--receipt", type=Path, required=True)
    parser.add_argument("--package-dir", type=Path, required=True)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        value = build(args.receipt, args.package_dir, args.archive, args.source_sha, args.version, args.target)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_bytes(canonical(value))
    except (OSError, PackageEvidenceError, tarfile.TarError, zipfile.BadZipFile) as error:
        print(f"release package evidence: NOT_PROVEN: {error}", file=sys.stderr)
        return 1
    print(f"release package evidence: PASS: {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
