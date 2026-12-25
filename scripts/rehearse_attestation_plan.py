#!/usr/bin/env python3
"""Print a checked local attestation subject plan for a staged rehearsal candidate."""

import argparse
import sys
import tarfile
import zipfile
from pathlib import Path

from release_terminal_manifest import ManifestError, checked_inventory


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, type=Path)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--tag", required=True)
    args = parser.parse_args()
    try:
        plan = checked_inventory(args.candidate, args.source_sha, args.tag)
    except (ManifestError, OSError, tarfile.TarError, zipfile.BadZipFile) as error:
        print(f"attestation plan: NOT_PROVEN: {error}", file=sys.stderr)
        return 1
    sys.stdout.buffer.write(plan)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
