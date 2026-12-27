"""Check the repo's rendered x64 Scoop manifest against its local release ZIP."""

import argparse
import hashlib
import json
import ntpath
from pathlib import Path
import re
import sys
from urllib.parse import urlsplit
from zipfile import BadZipFile, ZipFile

from release_archive_members import selected_member_digest


def effective_targets(manifest):
    architectures = manifest["architecture"]
    if not isinstance(architectures, dict) or set(architectures) != {"64bit"}:
        raise ValueError("expected only the supported 64bit architecture")
    # Scoop arch_specific uses a truthy architecture property, then the global one.
    bins = architectures["64bit"].get("bin")
    if not bins or (isinstance(bins, list) and len(bins) == 1 and not bins[0]):
        bins = manifest.get("bin")
    if isinstance(bins, str):
        bins = [bins]
    if not isinstance(bins, list):
        raise ValueError("missing effective 64bit bin")
    pairs = []
    for entry in bins:
        if entry is None:
            continue
        if isinstance(entry, str):
            target, alias = entry, None
        elif isinstance(entry, list) and entry:
            if not all(isinstance(value, str) for value in entry):
                raise ValueError("Scoop bin tuple must contain only strings")
            # shim_def preserves the remaining strings as arguments.
            target = entry[0]
            alias = entry[1] if len(entry) > 1 else None
        else:
            raise ValueError("invalid Scoop bin definition")
        # Scoop shim_def/shim derive the name from the filename if omitted.
        name = alias or ntpath.splitext(ntpath.basename(target))[0]
        pairs.append((target.lower(), name.lower()))
    if sorted(pairs) != [("perl-dap.exe", "perl-dap"), ("perllsp.exe", "perllsp")]:
        raise ValueError("expected perllsp and perl-dap shims for their respective executables")
    return [target for target, name in pairs]


def windows_key(name):
    # Compare names as Windows paths, including slash, case and trailing dots/spaces.
    parts = [part if part in (".", "..") else part.rstrip(" .")
             for part in name.replace("\\", "/").split("/")]
    return ntpath.normcase(ntpath.normpath("/".join(parts)))


def check_archive(manifest, archive_path, targets):
    version = manifest["version"]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?", version):
        raise ValueError("expected concrete release version")
    arch = manifest["architecture"]["64bit"]
    directory = f"perllsp-{version}-x86_64-pc-windows-msvc"
    filename = directory + ".zip"
    url = urlsplit(arch["url"])
    if archive_path.name != filename or not url.path.endswith(f"/releases/download/v{version}/{filename}"):
        raise ValueError("release URL or archive filename disagrees with the manifest version")
    if arch["extract_dir"] != directory:
        raise ValueError("stale or incorrect extract_dir")
    with archive_path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != arch["hash"].lower():
            raise ValueError("archive SHA-256 mismatch")
    with ZipFile(archive_path) as archive:
        names = archive.namelist()
    for target in targets:
        member = f"{directory}/{target}"
        matches = [name for name in names if windows_key(name) == windows_key(member)]
        if len(matches) != 1:
            raise ValueError(f"expected exactly one Windows ZIP member for {member}, found {len(matches)}")
        digest = selected_member_digest(archive_path, matches[0])
        if digest == hashlib.sha256(b"").hexdigest():
            raise ValueError(f"empty ZIP member: {member}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("archive", type=Path, nargs="?")
    args = parser.parse_args()
    try:
        manifest = json.loads(args.manifest.read_bytes())
        targets = effective_targets(manifest)
        if args.archive is not None:
            check_archive(manifest, args.archive, targets)
            print("PASS  Scoop archive hash and both effective shim targets")
    except (OSError, ValueError, KeyError, TypeError, AttributeError, BadZipFile, RuntimeError) as error:
        sys.exit(f"Scoop validation failed: {error}")
