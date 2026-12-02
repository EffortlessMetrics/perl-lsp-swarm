from __future__ import annotations

import hashlib
import os
import shutil
from pathlib import Path
from typing import Callable, Iterable

AUTO = "auto"
DAP_EXECUTABLE = "perl-dap.exe" if os.name == "nt" else "perl-dap"


class DapPathError(RuntimeError):
    pass


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def _contains_path_separator(value: str) -> bool:
    return "/" in value or "\\" in value


def _resolve_explicit(
    configured: str,
    which: Callable[[str], str | None],
) -> Path:
    expanded = os.path.expandvars(os.path.expanduser(configured))
    candidate = Path(expanded)
    if candidate.is_absolute():
        resolved = candidate
    elif _contains_path_separator(expanded):
        raise DapPathError(
            "LSP-perllsp dap_path must be an absolute path or a bare executable name "
            "resolved through PATH."
        )
    else:
        found = which(expanded)
        if not found:
            raise DapPathError(f"Configured perl-dap executable was not found on PATH: {configured}")
        resolved = Path(found)

    if not resolved.is_file():
        raise DapPathError(f"Configured perl-dap executable was not found: {resolved}")
    if not os.access(resolved, os.X_OK):
        raise DapPathError(f"Configured perl-dap file is not executable: {resolved}")
    return resolved.resolve()


def resolve_dap_path(
    configured: str,
    *,
    which: Callable[[str], str | None] = shutil.which,
) -> Path:
    if not isinstance(configured, str) or not configured or configured == AUTO:
        raise DapPathError("An explicit external perl-dap executable is required.")
    return _resolve_explicit(configured, which)


def dap_command(path: Path, trusted_root: Path | None = None) -> list[str]:
    if not path.is_file():
        raise DapPathError(f"perl-dap executable is missing: {path}")
    command = [str(path.resolve()), "--stdio"]
    if trusted_root is not None:
        if not trusted_root.is_dir():
            raise DapPathError(f"perl-dap trusted root is missing: {trusted_root}")
        command.extend(["--trusted-root", str(trusted_root.resolve())])
    return command


def editor_workspace_root(folders: Iterable[str]) -> Path | None:
    """First existing editor-owned workspace folder, if any.

    The startup trusted root must come from editor-owned workspace state,
    never from project-controlled launch data (`cwd`): a launch.json `cwd`
    can name an ancestor or unrelated directory and would otherwise widen
    authority, while an omitted `cwd` must fail closed instead of starting
    the server without authority. `cwd` remains the debuggee working
    directory only.
    """
    for folder in folders:
        candidate = Path(folder)
        if candidate.is_dir():
            return candidate
    return None
