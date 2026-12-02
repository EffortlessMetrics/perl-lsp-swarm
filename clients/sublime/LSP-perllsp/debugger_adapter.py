from __future__ import annotations

from pathlib import Path
from typing import Any

import sublime

from .release import ManifestError, UnsupportedPlatform, install_dap
from .dap_support import DapPathError, dap_command, editor_workspace_root, resolve_dap_path

_REGISTERED_CLASS: type | None = None
_IMPORT_FAILURE_REPORTED = False
_FOREIGN_OWNER_REPORTED = False


def _settings() -> sublime.Settings:
    # Package/user settings are intentionally separate from project-merged
    # Debugger configuration. A repository may provide launch arguments, but it
    # cannot select the adapter executable.
    return sublime.load_settings("LSP-perllsp.sublime-settings")


async def resolve_configured_dap_path():
    settings = _settings()
    configured = settings.get("dap_path", "auto")
    if not isinstance(configured, str) or not configured:
        raise DapPathError("LSP-perllsp dap_path must be a non-empty string.")
    if configured != "auto":
        return resolve_dap_path(configured)
    from Debugger.modules import core
    from .plugin import PerllspPlugin

    return await core.run_in_executor(install_dap)(
        Path(PerllspPlugin.plugin_storage_path), sublime.platform(), sublime.arch()
    )


def _registry(AdapterBase: type) -> dict[str, Any] | None:
    registered = getattr(AdapterBase, "registered_types", None)
    if isinstance(registered, dict):
        return registered
    try:
        from Debugger.modules.dap.adapter import AdapterConfigurationRegistery
    except ImportError:
        return None
    registered = getattr(AdapterConfigurationRegistery, "registered_types", None)
    return registered if isinstance(registered, dict) else None


def _is_our_adapter(adapter: Any) -> bool:
    adapter_type = adapter if isinstance(adapter, type) else type(adapter)
    return adapter_type.__module__.endswith("debugger_adapter")


def register_debugger_adapter() -> bool:
    global _FOREIGN_OWNER_REPORTED, _IMPORT_FAILURE_REPORTED, _REGISTERED_CLASS

    try:
        from Debugger.modules import dap
    except ImportError as error:
        if not _IMPORT_FAILURE_REPORTED:
            print(
                "[LSP-perllsp] Sublime Debugger is not loaded; "
                "the Perl DAP adapter will register when Debugger becomes available: "
                f"{error}"
            )
            _IMPORT_FAILURE_REPORTED = True
        return False

    AdapterBase = getattr(dap, "AdapterConfiguration", None) or getattr(dap, "Adapter", None)
    StdioTransport = getattr(dap, "StdioTransport", None)
    if not isinstance(AdapterBase, type) or StdioTransport is None:
        print("[LSP-perllsp] Unsupported Sublime Debugger adapter API; Perl DAP was not registered.")
        return False

    registered = _registry(AdapterBase)
    if registered is not None and "perl" in registered:
        existing = registered["perl"]
        if _is_our_adapter(existing):
            _REGISTERED_CLASS = type(existing) if not isinstance(existing, type) else existing
            return True
        if not _FOREIGN_OWNER_REPORTED:
            print(
                "[LSP-perllsp] A different Sublime Debugger adapter already owns type 'perl'; "
                "LSP-perllsp will not replace it."
            )
            _FOREIGN_OWNER_REPORTED = True
        return False

    class PerlDapAdapter(AdapterBase):
        type = "perl"
        docs = (
            "https://github.com/EffortlessMetrics/perl-lsp/blob/main/"
            "docs/tutorials/DAP_USER_GUIDE.md"
        )

        @property
        def configuration_snippets(self) -> list[dict[str, Any]]:
            return [
                {
                    "label": "Perl: Debug current file",
                    "body": {
                        "name": "Perl: Debug current file",
                        "type": "perl",
                        "request": "launch",
                        "program": r"\${file}",
                        "cwd": r"\${workspaceFolder}",
                        "perlPath": "perl",
                        "args": [],
                        "includePaths": [r"\${workspaceFolder}/lib"],
                        "env": {},
                    },
                }
            ]

        @property
        def configuration_schema(self) -> dict[str, Any]:
            return {
                "type": "object",
                "required": ["program"],
                "properties": {
                    "program": {
                        "type": "string",
                        "description": "Absolute path to the Perl program to debug.",
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory for the debuggee.",
                    },
                    "perlPath": {
                        "type": "string",
                        "default": "perl",
                        "description": "Perl interpreter used by perl-dap.",
                    },
                    "args": {
                        "type": "array",
                        "items": {"type": "string"},
                        "default": [],
                    },
                    "includePaths": {
                        "type": "array",
                        "items": {"type": "string"},
                        "default": [],
                    },
                    "env": {
                        "type": "object",
                        "additionalProperties": {"type": "string"},
                        "default": {},
                    },
                    "stopOnEntry": {
                        "type": "boolean",
                        "default": False,
                    },
                },
            }

        async def start(self, log: Any, configuration: Any):
            try:
                binary = await resolve_configured_dap_path()
            except (DapPathError, ManifestError, UnsupportedPlatform, OSError) as error:
                core_error = getattr(dap, "Error", RuntimeError)
                raise core_error(str(error)) from error

            cwd = configuration.get("cwd") if hasattr(configuration, "get") else None
            # Startup authority comes from editor-owned workspace folders,
            # never from project-controlled launch data: `cwd` only selects
            # the debuggee working directory. Without an editor workspace
            # the server starts without authority and refuses launches
            # fail-closed rather than inheriting an unrelated directory.
            try:
                window = sublime.active_window()
                folders = window.folders() if window is not None else []
            except Exception:
                folders = []
            trusted_root = editor_workspace_root(folders)
            command = dap_command(binary, trusted_root)
            if hasattr(log, "info"):
                log.info(f"Using perl-dap `{binary}` over stdio")
            return StdioTransport(command=command, cwd=cwd)

    _REGISTERED_CLASS = PerlDapAdapter
    _IMPORT_FAILURE_REPORTED = False
    _FOREIGN_OWNER_REPORTED = False

    registered = _registry(AdapterBase)
    if registered is not None and "perl" not in registered:
        print("[LSP-perllsp] Perl DAP adapter class loaded but Debugger did not register type 'perl'.")
        return False
    print("[LSP-perllsp] Registered Sublime Debugger adapter type 'perl'.")
    return True


def registered_adapter_class() -> type | None:
    return _REGISTERED_CLASS
