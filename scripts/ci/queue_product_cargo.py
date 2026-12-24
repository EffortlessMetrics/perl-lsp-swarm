"""Permit only the pinned offline xtask lint fixtures during prepared test runs."""

from __future__ import annotations

import hashlib
import os
from pathlib import Path
import re
import sys


# xtask/src/tasks/check_lint_policy/tests constructs these throwaway workspaces.
# Review new source bytes (including the lock-derived parking_lot version) or
# argument combinations before changing the allowlist. No glob or path args.
PREFIX = ("clippy", "--offline", "--quiet", "--lib", "--no-deps", "--message-format=json", "--")
LOCK_PAIR = "--force-warn let_underscore_lock --force-warn clippy::let_underscore_lock"
PROBES = {
    # config/disallowed_fields.rs
    "f3bb6fde7bc139dde87c06c02378ffcbd0f46e2f000feb8c13cd6b0fff5c8e78": {"-D warnings"},
    # path_overwrite.rs
    "d73fcaf692f7d928b4f026d3ed81cbaf09d32c8921f48a19166612822918e06e": {
        "-A clippy::path_buf_push_overwrite --force-warn clippy::join_absolute_paths",
        "-A clippy::join_absolute_paths --force-warn clippy::path_buf_push_overwrite",
    },
    # lock_partition.rs
    "ba577ef3ed85b59da5285d3057f46e6672d3462798a27c1a266a2dfda88c8524": {
        "-A let_underscore_lock --force-warn clippy::let_underscore_lock",
        "-A clippy::let_underscore_lock --force-warn let_underscore_lock",
        "-A let_underscore_lock -A clippy::let_underscore_lock --force-warn clippy::let_underscore_must_use",
        LOCK_PAIR,
        LOCK_PAIR + " -W clippy::all -W clippy::pedantic -W clippy::nursery -W clippy::restriction",
    },
}


def permitted(private, cwd, env, args):
    fixtures = private / "xtask-temp"
    if (
        env.get("CARGO_PKG_NAME") != "xtask"
        or env.get("TMPDIR") != str(fixtures)
        or cwd.parent != fixtures
        or not re.fullmatch(r"\.tmp[a-zA-Z0-9]{6}", cwd.name)
        or cwd.resolve() != cwd
        or env.get("CARGO_TARGET_DIR") != str(cwd / "target")
        or tuple(args[: len(PREFIX)]) != PREFIX
        or any((directory / ".cargo").exists() for directory in (fixtures, private, private.parent))
    ):
        return False
    files = ["Cargo.toml", "src/lib.rs"]
    if (cwd / "clippy.toml").exists():
        files.insert(1, "clippy.toml")
    if (
        {p.name for p in cwd.iterdir()} != {"src", *files[:-1]}
        or (cwd / "src").is_symlink()
        or list((cwd / "src").iterdir()) != [cwd / "src/lib.rs"]
    ):
        return False
    digest = hashlib.sha256()
    for name in files:
        path = cwd / name
        if path.is_symlink() or not path.is_file() or path.stat().st_size > 65536:
            return False
        digest.update(name.encode() + b"\0" + path.read_bytes() + b"\0")
    return any(args[len(PREFIX) :] == shape.split() for shape in PROBES.get(digest.hexdigest(), ()))


def main():
    directory, cargo, *args = sys.argv[1:]
    private = Path(directory)
    cwd = Path.cwd()
    try:
        if permitted(private, cwd, os.environ, args):
            # Keep the entire operation, including Cargo's intermediate files,
            # away from the selected products and the worker's shared target.
            env = dict(
                os.environ,
                CARGO=cargo,
                CARGO_BUILD_BUILD_DIR=str(cwd / "build"),
                CARGO_BUILD_JOBS="1",
                CARGO_NET_OFFLINE="true",
            )
            os.execve(cargo, [cargo, *args], env)
    except OSError:
        pass
    (private / "cargo-attempt").touch()
    return 96


if __name__ == "__main__":
    raise SystemExit(main())
