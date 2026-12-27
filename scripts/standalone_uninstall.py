#!/usr/bin/env python3
"""POSIX standalone owned-state uninstall helper for scripts/install.sh (#8372).

``record`` runs after a promotion and writes INSTALL_DIR/.perl-lsp/owned_state.v1.json.
``uninstall`` checks every recorded row against the disk before it changes
anything, then removes exactly those rows and the installer's PATH selectors.

A candidate directory is installer-owned only when its bytes prove it: its name
must equal the product-unit identity that scripts/install.sh derives from the
member hashes in product_unit.v1, and it must hold those members and nothing
else. Anything unproven is never recorded, never removed, and always reported.

Does not mutate profile/registry PATH persistence (#7832), Windows state
(#11531), or foreign/package-manager installations. It does not detect running
processes, take a lock against a concurrent install, or prove fresh-process
absence (#10746).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import stat
import sys
from pathlib import Path
from typing import Any

SCHEMA_VERSION = "standalone_owned_state.v1"
MANIFEST_FILENAME = "owned_state.v1.json"
BIN_NAMES = ("perllsp", "perl-dap")
SELECTORS = ("current", "previous")
UNIT_FILENAME = "product_unit.v1"
UNIT_DOMAIN = "perl-lsp-swarm:standalone-product-unit.v1"
UNIT_KEYS = ("schema", "disposition", "candidate_id", "server_sha256", "dap_sha256")
UNIT_DISPOSITIONS = (
    "archive_pair_required",
    "advanced_source_server_only",
    "historical_server_only",
)
SHA256_RE = re.compile(r"[0-9a-f]{64}")
CANDIDATE_RE = re.compile(r"candidates/([0-9a-f]{64})")
RETENTION = {
    "owned_required": "retain_required",
    "owned_retained_for_rollback": "retain_for_rollback",
    "owned_removable": "removable",
}
CLAIM_BOUNDARY = (
    "Records one first-party standalone install for bounded uninstall (#8372). "
    "The release version and archive digest are not observed here: version is "
    "'unrecorded' and artifact_sha256 is the installed perllsp digest. "
    "Does not activate lifecycle claims or prove fresh-process absence (#10746)."
)


class Refusal(Exception):
    """A check failed before any mutation, so nothing was changed."""

    def __init__(self, result: str, reason: str, message: str) -> None:
        super().__init__(message)
        self.result = result
        self.reason = reason
        self.message = message


def sha256_text(text: str) -> str:
    return hashlib.sha256(os.fsencode(text)).hexdigest()


def sha256_file(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            hasher.update(chunk)
    return hasher.hexdigest()


def is_real_dir(path: Path) -> bool:
    return os.path.lexists(path) and stat.S_ISDIR(path.lstat().st_mode)


def is_real_file(path: Path) -> bool:
    return os.path.lexists(path) and stat.S_ISREG(path.lstat().st_mode)


def store_path(install_dir: Path) -> Path:
    # Resolve the install directory only. A symlinked store must stay visible
    # as a symlink so it can be refused.
    return install_dir.resolve() / ".perl-lsp"


def owned_path_selectors(install_dir: Path) -> list[Path]:
    """PATH names holding exactly the link text the installer writes."""
    return [
        install_dir / name
        for name in BIN_NAMES
        if (install_dir / name).is_symlink()
        and os.readlink(install_dir / name) == f".perl-lsp/current/{name}"
    ]


# ── Candidate identity ────────────────────────────────────────────────────────


def read_unit_members(candidate: Path) -> dict[str, str] | None:
    """Member hashes declared by a unit whose identity matches its directory name."""
    unit_file = candidate / UNIT_FILENAME
    if not is_real_file(unit_file):
        return None
    lines = unit_file.read_bytes().decode("utf-8", "replace").splitlines()
    pairs = [line.partition("=") for line in lines]
    if tuple(key for key, _, _ in pairs) != UNIT_KEYS:
        return None
    unit = {key: value for key, _, value in pairs}
    server, dap = unit["server_sha256"], unit["dap_sha256"]
    # Same derivation as product_unit_candidate_id() in scripts/install.sh.
    fields = (UNIT_DOMAIN, unit["disposition"], server, dap)
    identity = sha256_text("".join(f"{field}\0" for field in fields))
    if (
        unit["schema"] != "standalone_product_unit.v1"
        or unit["disposition"] not in UNIT_DISPOSITIONS
        or unit["candidate_id"] != identity
        or candidate.name != identity
        or not SHA256_RE.fullmatch(server)
    ):
        return None
    members = {UNIT_FILENAME: sha256_file(unit_file), "perllsp": server}
    if dap != "-":
        members["perl-dap"] = dap
    return members


def members_digest(members: dict[str, str]) -> str:
    return sha256_text("".join(f"{name}\0{digest}\0" for name, digest in sorted(members.items())))


def candidate_members(candidate: Path, *, allow_missing: bool) -> dict[str, str] | None:
    """Return a proven candidate's members, or None if any byte is unaccounted for.

    ``allow_missing`` accepts a candidate that an interrupted uninstall already
    emptied in part. Every object still present must be a declared member.
    """
    if not is_real_dir(candidate):
        return None
    members = read_unit_members(candidate)
    if members is None:
        return None
    present = set(os.listdir(candidate))
    if present - set(members) or (not allow_missing and set(members) - present):
        return None
    for name in present:
        path = candidate / name
        if not is_real_file(path) or sha256_file(path) != members[name]:
            return None
    return members


# ── Record ────────────────────────────────────────────────────────────────────


def entry_row(role: str, relative_path: str, ownership: str, kind: str, digest: str) -> dict[str, Any]:
    return {
        "role": role,
        "relative_path": relative_path,
        "observed": "present",
        "ownership_class": ownership,
        "identity": {"kind": kind, "sha256": digest},
        "process_refs": [],
        "user_modified": False,
        "retention": RETENTION[ownership],
    }


def candidate_identity(candidate_id: str, members: dict[str, str], *, rollback: bool) -> dict[str, Any]:
    return {
        "candidate_id": candidate_id,
        "version": "unrecorded",
        "artifact_sha256": members["perllsp"],
        "selection_receipt_path": f"candidates/{candidate_id}/{UNIT_FILENAME}",
        "retained_for_rollback": rollback,
    }


def observe_manifest(store: Path) -> dict[str, Any]:
    if not is_real_dir(store) or not is_real_dir(store / "candidates"):
        raise SystemExit("record refused: the install store is absent or is a symlink")

    owned: dict[str, dict[str, str]] = {}
    for candidate in sorted((store / "candidates").iterdir()):
        members = candidate_members(candidate, allow_missing=False)
        if members is not None:
            owned[candidate.name] = members

    entries: list[dict[str, Any]] = []
    selected: dict[str, str] = {}
    for name in SELECTORS:
        link = store / name
        if not link.is_symlink():
            continue
        target = os.readlink(link)
        match = CANDIDATE_RE.fullmatch(target)
        if match is None or match.group(1) not in owned:
            continue
        selected[name] = match.group(1)
        ownership = "owned_required" if name == "current" else "owned_retained_for_rollback"
        entries.append(entry_row("selection_marker", name, ownership, "sha256_content", sha256_text(target)))
    current_id = selected.get("current")
    if current_id is None:
        raise SystemExit("record refused: the current selection is not a proven product unit")

    previous: list[dict[str, Any]] = []
    for candidate_id, members in owned.items():
        ownership = "owned_removable"
        if candidate_id == current_id:
            ownership = "owned_required"
        else:
            rollback = candidate_id == selected.get("previous")
            if rollback:
                ownership = "owned_retained_for_rollback"
            previous.append(candidate_identity(candidate_id, members, rollback=rollback))
        entries.append(
            entry_row(
                "immutable_candidate_dir",
                f"candidates/{candidate_id}",
                ownership,
                "directory_tree_digest",
                members_digest(members),
            )
        )

    return {
        "schema_version": SCHEMA_VERSION,
        "claim_boundary": CLAIM_BOUNDARY,
        "install_root": {
            "absolute_path": str(store),
            "identity_digest_sha256": sha256_text(str(store)),
            "link_policy": "resolved_physical",
        },
        "installer": {"kind": "posix_installer", "schema_version": "posix_installer.v1"},
        "current_selection": candidate_identity(current_id, owned[current_id], rollback=False),
        "previous_candidates": previous,
        "other_roots_observed": [],
        "entries": entries,
        "transactions": [],
        "enumeration": {
            "complete": True,
            "instrument": (
                "scripts/standalone_uninstall.py record: every selector and proven product "
                "unit; other objects in the store are not claimed"
            ),
        },
        "redaction": {"policy": "none", "redacted_fields": []},
    }


def write_manifest(install_dir: Path) -> None:
    store = store_path(install_dir)
    manifest = observe_manifest(store)
    # Replace by rename: an interrupted record must not leave a torn manifest,
    # and a symlink at the manifest path must not be written through.
    temporary = store / f"{MANIFEST_FILENAME}.tmp"
    temporary.unlink(missing_ok=True)
    with temporary.open("x", encoding="utf-8") as handle:
        handle.write(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    os.replace(temporary, store / MANIFEST_FILENAME)


# ── Uninstall ─────────────────────────────────────────────────────────────────


def load_recorded_rows(store: Path) -> dict[str, str]:
    """Admit only a manifest this helper could have written for this store.

    Returns relative_path -> recorded digest.
    """

    def mismatch(reason: str, detail: str) -> Refusal:
        return Refusal(
            "root_or_manifest_mismatch",
            reason,
            f"The install record in {store / MANIFEST_FILENAME} {detail}.",
        )

    try:
        manifest = json.loads((store / MANIFEST_FILENAME).read_text(encoding="utf-8"))
    except ValueError as exc:
        raise mismatch("unreadable_manifest", "is not valid JSON") from exc
    if not isinstance(manifest, dict) or manifest.get("schema_version") != SCHEMA_VERSION:
        raise mismatch("unsupported_schema_version", "has an unsupported format")
    if manifest.get("install_root") != {
        "absolute_path": str(store),
        "identity_digest_sha256": sha256_text(str(store)),
        "link_policy": "resolved_physical",
    }:
        raise mismatch("install_root_mismatch", "describes a different install directory")
    installer = manifest.get("installer")
    if not isinstance(installer, dict) or installer.get("kind") != "posix_installer":
        raise mismatch("installer_mismatch", "was written by a different installer")
    enumeration = manifest.get("enumeration")
    if not isinstance(enumeration, dict) or enumeration.get("complete") is not True:
        raise mismatch("incomplete_enumeration", "is marked incomplete")
    entries = manifest.get("entries")
    if not isinstance(entries, list):
        raise mismatch("malformed_entries", "has no list of installed items")

    rows: dict[str, str] = {}
    for index, entry in enumerate(entries):
        path = entry.get("relative_path") if isinstance(entry, dict) else None
        if not isinstance(path, str):
            raise mismatch(f"malformed_row:{index}", f"has a malformed item (number {index})")
        if path.startswith("/") or ".." in path.split("/"):
            raise mismatch(f"manifest_path_escape:{index}", f"names a path outside the install (item {index})")
        if path in SELECTORS:
            role, kind = "selection_marker", "sha256_content"
        elif CANDIDATE_RE.fullmatch(path):
            role, kind = "immutable_candidate_dir", "directory_tree_digest"
        else:
            raise mismatch(f"unsupported_row:{index}", f"names something the installer never creates (item {index})")
        identity = entry.get("identity")
        digest = identity.get("sha256") if isinstance(identity, dict) else None
        ownership = entry.get("ownership_class")
        if (
            path in rows
            or not isinstance(digest, str)
            or not SHA256_RE.fullmatch(digest)
            or not isinstance(ownership, str)
            or ownership not in RETENTION
            or entry != entry_row(role, path, ownership, kind, digest)
        ):
            raise mismatch(f"unsupported_row:{index}", f"does not authorize removing {path}")
        rows[path] = digest
    if "current" not in rows:
        raise mismatch("missing_current_row", "does not name an installed version")
    return rows


def verify_row(store: Path, relative_path: str, digest: str) -> None:
    """Raise unless the row is already absent or still exactly what was recorded."""
    path = store / relative_path
    if not os.path.lexists(path):
        return
    if relative_path in SELECTORS:
        intact = path.is_symlink() and sha256_text(os.readlink(path)) == digest
    else:
        members = candidate_members(path, allow_missing=True)
        intact = members is not None and members_digest(members) == digest
        # An interrupted uninstall can stop between the last unlink and rmdir.
        intact = intact or (is_real_dir(path) and not os.listdir(path))
    if not intact:
        advice = (
            "Run the installer again to refresh the install record, then retry."
            if relative_path in SELECTORS
            else "Undo the change, or move that directory somewhere else to keep it, then retry."
        )
        raise Refusal(
            "root_or_manifest_mismatch",
            f"identity_drift:{relative_path}",
            f"{path} changed after it was installed. {advice}",
        )


def verify_writable(install_dir: Path, store: Path, rows: dict[str, str]) -> None:
    """Catch the common missing-sudo case before the first removal."""
    parents = [store, store / "candidates", *(store / row for row in rows if row not in SELECTORS)]
    if owned_path_selectors(install_dir):
        parents.insert(0, install_dir)
    for parent in parents:
        if is_real_dir(parent) and not os.access(parent, os.W_OK | os.X_OK):
            raise Refusal(
                "not_proven",
                "missing_write_permission",
                f"You do not have permission to change {parent}. Retry as the user who installed "
                "Perl LSP, or with sudo if you installed it with sudo.",
            )


def preflight(install_dir: Path, store: Path) -> dict[str, str] | None:
    """Complete every check. Returns the rows to remove, or None if already absent."""
    if not os.path.lexists(store):
        present = [name for name in BIN_NAMES if os.path.lexists(install_dir / name)]
        if not present:
            return None
        raise Refusal(
            "not_proven",
            "commands_without_install_store",
            f"{install_dir} contains {' and '.join(present)}, but no record that this installer put "
            "it there. If another tool installed it, uninstall it with that tool.",
        )
    if not is_real_dir(store):
        raise Refusal("not_proven", "install_store_is_not_a_directory", f"{store} is not a real directory.")
    if not is_real_file(store / MANIFEST_FILENAME):
        raise Refusal(
            "not_proven",
            "install_store_without_record",
            f"{store} has no install record. If Perl LSP is still installed here, run the installer "
            "again to create one, then retry. Otherwise review the directory and delete it yourself.",
        )
    if os.path.lexists(store / "candidates") and not is_real_dir(store / "candidates"):
        raise Refusal(
            "root_or_manifest_mismatch",
            "candidates_is_not_a_directory",
            f"{store / 'candidates'} is not a real directory.",
        )
    rows = load_recorded_rows(store)
    for relative_path, digest in rows.items():
        verify_row(store, relative_path, digest)
    verify_writable(install_dir, store, rows)
    return rows


def remove_candidate(candidate: Path) -> None:
    # Named members only, never a recursive delete. The unit file goes last so
    # an interrupted removal can still be proven and resumed.
    for name in (*BIN_NAMES, UNIT_FILENAME):
        (candidate / name).unlink(missing_ok=True)
    candidate.rmdir()


def remove_rows(install_dir: Path, store: Path, rows: dict[str, str]) -> int:
    """Remove verified rows, PATH names first and the manifest last."""
    removed = 0
    for link in owned_path_selectors(install_dir):
        link.unlink()
        removed += 1
    for relative_path in sorted(rows, key=lambda path: (path not in SELECTORS, path)):
        path = store / relative_path
        if not os.path.lexists(path):
            continue
        if relative_path in SELECTORS:
            path.unlink()
        else:
            remove_candidate(path)
        removed += 1
    # The installer creates these three containers itself. Each goes only when
    # empty; no other directory is ever considered.
    for container in (store / "candidates", store / "attempts"):
        if is_real_dir(container) and not os.listdir(container):
            container.rmdir()
    (store / MANIFEST_FILENAME).unlink()
    if not os.listdir(store):
        store.rmdir()
    return removed + 1


def preserved_objects(install_dir: Path, store: Path) -> list[Path]:
    """What is left behind, for the user to judge."""
    left = [install_dir / name for name in BIN_NAMES if os.path.lexists(install_dir / name)]
    if is_real_dir(store):
        for child in sorted(store.iterdir()):
            if child.name in ("candidates", "attempts") and is_real_dir(child):
                left.extend(sorted(child.iterdir()))
            else:
                left.append(child)
    return left


def emit_receipt(**parts: str) -> None:
    body = " ".join(f"{key}={value}" for key, value in parts.items())
    print(f"standalone_uninstall_receipt {body} route=posix_installer")


def execute_uninstall(install_dir: Path) -> int:
    install_dir = install_dir.resolve()
    store = store_path(install_dir)
    try:
        rows = preflight(install_dir, store)
    except Refusal as refusal:
        print(f"Nothing was removed. {refusal.message}")
        emit_receipt(
            result=refusal.result,
            reason=refusal.reason,
            next_action="manual_owned_state_resolution"
            if refusal.result == "not_proven"
            else "reobserve_and_replan",
        )
        return 2
    except OSError as exc:
        print(f"Nothing was removed. Could not check the installation: {exc}")
        emit_receipt(result="instrument_failure", next_action="retry_uninstall")
        return 1
    if rows is None:
        print(f"Perl LSP is not installed in {install_dir}.")
        emit_receipt(result="already_absent_owned_state", complete_evidence="true")
        return 0

    try:
        removed = remove_rows(install_dir, store, rows)
    except OSError as exc:
        print(f"Uninstall stopped partway: {exc}")
        print("Fix the problem and run the same command again to finish.")
        emit_receipt(result="partial_failure", retryable="true", next_action="retry_uninstall")
        return 1

    preserved = preserved_objects(install_dir, store)
    print(f"Removed Perl LSP from {install_dir}. Restart any editor that is still running it.")
    if preserved:
        print("Left in place because the installer did not record them:")
        for path in preserved:
            print(f"  {path}")
    emit_receipt(
        result="removed",
        removed_count=str(removed),
        preserved_unrecorded=str(len(preserved)),
        fresh_process_proof="not_established",
        running_process_check="not_performed",
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    for name, text in (
        ("record", "observe the store and write owned_state.v1.json"),
        ("uninstall", "remove installer-owned state for the install directory"),
    ):
        sub.add_parser(name, help=text).add_argument("--install-dir", required=True, type=Path)
    args = parser.parse_args(argv)
    if args.command == "uninstall":
        return execute_uninstall(args.install_dir)
    try:
        write_manifest(args.install_dir)
    except OSError as exc:
        raise SystemExit(f"record failed: {exc}") from exc
    emit_receipt(result="manifest_recorded")
    return 0


if __name__ == "__main__":
    sys.exit(main())
