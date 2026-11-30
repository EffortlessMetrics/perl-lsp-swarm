#!/usr/bin/env python3
"""Generate and validate the exact-SHA v0.18 release topology inventory.

This is an inventory generator, not a release-readiness or publication command.
It deliberately refuses to write a manifest when the structured release
authorities disagree (for example, when the workflow builds a target that the
downstream archive contract does not enumerate).
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import json
import re
import subprocess
import sys
import tomllib
from copy import deepcopy
from pathlib import Path
from typing import Any

if __package__:
    from .release_vsix_mapping import mapped_vsix_identity, mapping_from_topology
    from .release_topology_json import load_topology_json, load_unique_json
    from .release_subject_projection import topology_subject_projection
else:
    from release_vsix_mapping import mapped_vsix_identity, mapping_from_topology
    from release_topology_json import load_topology_json, load_unique_json
    from release_subject_projection import topology_subject_projection


SCHEMA = 1
SCHEMA_RELATIVE_PATH = "schemas/release_topology.v1.schema.json"
SCHEMA_PATH = Path(__file__).resolve().parents[1] / "schemas/release_topology.v1.schema.json"
PRIMARY_CHANNELS = ["github_release", "crates_io", "vscode_marketplace", "open_vsx"]
VERSION_DERIVED_SOURCE_PATHS = {
    "Cargo.toml",
    "Cargo.lock",
    "vscode-extension/package.json",
}
PRODUCT_TOPOLOGY = "policy/product-topology.toml"
DOWNSTREAM_ARCHIVES = "docs/reference/downstream-dap-integrations.json"
SOURCE_PATHS = [
    "Cargo.toml",
    "Cargo.lock",
    SCHEMA_RELATIVE_PATH,
    ".github/workflows/release.yml",
    "vscode-extension/package.json",
    PRODUCT_TOPOLOGY,
    DOWNSTREAM_ARCHIVES,
    "vscode-extension/src/downloader.ts",
    "scripts/inject-sha-assets.sh",
    "scripts/publish-topo.py",
]


class TopologyError(ValueError):
    """A release topology input is missing, stale, or inconsistent."""


def publish_dependency_graph(
    packages: list[dict[str, Any]], root: Path | None = None
) -> dict[str, set[str]]:
    """Use the shared publication graph policy rather than a second SCC implementation."""
    helper_path = (
        root or Path(__file__).resolve().parents[1]
    ) / "scripts" / "publish-topo.py"
    try:
        source = helper_path.read_bytes()
    except OSError as error:
        raise TopologyError(f"cannot read publish graph helper: {helper_path}: {error}") from error
    try:
        code = compile(source, str(helper_path), "exec")
    except (SyntaxError, UnicodeError) as error:
        raise TopologyError(f"cannot compile publish graph helper: {helper_path}: {error}") from error
    namespace: dict[str, Any] = {"__name__": "publish_topo", "__file__": str(helper_path)}
    exec(code, namespace)
    builder = namespace.get("build_publish_dependency_graph")
    if not callable(builder):
        raise TopologyError(f"publish graph helper has no callable builder: {helper_path}")
    return builder(packages)


def topology_schema_version(value: Any) -> int:
    # JSON Schema accepts integral numbers such as 1.0. Preserve that v1
    # behavior, while refusing Python's bool/int equality and unknown versions.
    if type(value) not in (int, float) or value not in (1, 2, 3, 4):
        raise TopologyError("release topology schema must be 1, 2, 3 or 4")
    return int(value)


def schema_relative_path(version: Any) -> str:
    return f"schemas/release_topology.v{topology_schema_version(version)}.schema.json"


def schema_validate(manifest: dict[str, Any], root: Path | None = None) -> None:
    """Validate the complete manifest against the checked-in JSON schema.

    The release and rolling-observation workflows install the pinned validator
    requirements before invoking this script.  Keeping the dependency
    explicit avoids silently falling back to a partial hand-written validator.
    """
    relative = schema_relative_path(manifest.get("schema"))
    try:
        import jsonschema
    except ImportError as error:
        raise TopologyError(
            "JSON-schema validation requires the pinned release requirements; "
            "install scripts/requirements-release.txt"
        ) from error
    try:
        schema_path = (root or SCHEMA_PATH.parents[1]) / relative
        schema_bytes = schema_path.read_bytes()
        schema = json.loads(schema_bytes.decode("utf-8"))
        validator_type = jsonschema.validators.validator_for(schema)
        validator_type.check_schema(schema)
        validator = validator_type(schema)
    except (OSError, UnicodeError, json.JSONDecodeError, jsonschema.SchemaError) as error:
        raise TopologyError(f"release topology schema is invalid: {error}") from error
    errors = sorted(
        validator.iter_errors(manifest),
        key=lambda error: (tuple(str(part) for part in error.absolute_path), error.message),
    )
    if errors:
        details = "; ".join(
            f"{'.'.join(str(part) for part in error.absolute_path) or '<root>'}: {error.message}"
            for error in errors
        )
        raise TopologyError(f"manifest schema validation failed: {details}")
    if root is not None:
        sources = manifest.get("sources")
        source = (
            sources.get(relative, {})
            if isinstance(sources, dict)
            else {}
        )
        if not isinstance(source, dict) or source.get("path") != relative or source.get("sha256") != hashlib.sha256(schema_bytes).hexdigest():
            raise TopologyError("schema source hash is stale")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def git_head(root: Path) -> str:
    result = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )
    value = result.stdout.strip()
    if not re.fullmatch(r"[0-9a-f]{40}", value):
        raise TopologyError(f"git HEAD is not a full commit SHA: {value!r}")
    return value


def cargo_metadata(root: Path) -> dict[str, Any]:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    )
    try:
        value = json.loads(result.stdout)
    except json.JSONDecodeError as error:
        raise TopologyError(f"cargo metadata returned invalid JSON: {error}") from error
    if not isinstance(value, dict):
        raise TopologyError("cargo metadata did not return an object")
    return value


def derive_crates(metadata: dict[str, Any], root: Path | None = None) -> list[dict[str, Any]]:
    packages = {package["id"]: package for package in metadata.get("packages", [])}
    member_ids = metadata.get("workspace_members", [])
    members = [packages[member_id] for member_id in member_ids if member_id in packages]
    publish_metadata = metadata.get("metadata", {}).get("publish", {})
    allowlist = publish_metadata.get("allow")
    if not isinstance(allowlist, list) or not all(
        isinstance(name, str) for name in allowlist
    ):
        raise TopologyError(
            "workspace metadata publish.allow must be an array of crate names"
        )
    allowed = set(allowlist)
    by_name = {package["name"]: package for package in members}
    missing = sorted(allowed - set(by_name))
    if missing:
        raise TopologyError(
            f"publish allowlist names missing from workspace: {missing}"
        )
    publishable = {
        package["name"]
        for package in members
        if package.get("publish") is None or package.get("publish")
    }
    if publishable != allowed:
        raise TopologyError(
            "publish allowlist drift: "
            f"missing={sorted(publishable - allowed)}, extra={sorted(allowed - publishable)}"
        )

    dependencies = publish_dependency_graph(list(by_name.values()), root)
    dependencies = {
        name: deps & allowed for name, deps in dependencies.items() if name in allowed
    }
    publish_dependencies = {name: set(deps) for name, deps in dependencies.items()}
    ready = sorted(name for name, deps in dependencies.items() if not deps)
    order: list[str] = []
    while ready:
        name = ready.pop(0)
        order.append(name)
        for dependent in sorted(dependencies):
            if name in dependencies[dependent]:
                dependencies[dependent].remove(name)
                if not dependencies[dependent]:
                    ready.append(dependent)
        ready.sort()
    if len(order) != len(allowed):
        remaining = sorted(name for name, deps in dependencies.items() if deps)
        raise TopologyError(
            f"publish dependency cycle or unresolved dependency: {remaining}"
        )
    publish_order = {name: index for index, name in enumerate(order, start=1)}

    entries: list[dict[str, Any]] = []
    for name in order:
        package = by_name[name]
        manifest_path = Path(package["manifest_path"])
        package_path = manifest_path.parent.as_posix()
        entries.append(
            {
                "name": name,
                "package_path": package_path,
                "version": package["version"],
                "publish_order": publish_order[name],
                "internal_dependencies": sorted(publish_dependencies[name]),
            }
        )
    return entries


def product_executables(root: Path) -> list[tuple[str, str]]:
    """Consume the staged policy's public executable unit at every MCP stage."""
    try:
        policy = tomllib.loads((root / PRODUCT_TOPOLOGY).read_text(encoding="utf-8"))
        if (
            type(policy["schema_version"]) is not int or policy["schema_version"] != 1
            or policy["contract"] != "product_topology.v1"
            or policy["mcp_stage"] not in ("absent", "admitted", "required")
        ):
            raise TopologyError("unsupported staged product topology")
        executables = [
            (policy["packages"]["product"], policy["targets"]["product_binary"]),
            (policy["packages"]["dap"], policy["targets"]["dap_binary"]),
        ]
        forbidden = policy["executables"]
        names = forbidden["forbidden_names"]
        prefixes = forbidden["forbidden_prefixes"]
        tokens = forbidden["forbidden_tokens"]
    except (KeyError, TypeError, tomllib.TOMLDecodeError) as error:
        raise TopologyError(f"invalid {PRODUCT_TOPOLOGY}: {error}") from error
    if not all(isinstance(item, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]*", item)
               for pair in executables for item in pair):
        raise TopologyError("product topology requires package and executable basenames")
    if not all(isinstance(group, list) and all(isinstance(s, str) and s for s in group)
               for group in (names, prefixes, tokens)):
        raise TopologyError("invalid product topology executable exclusions")
    if len({binary.casefold() for _, binary in executables}) != len(executables):
        raise TopologyError("product topology must declare distinct executable identities")
    for _, binary in executables:
        if (binary in names or binary.startswith(tuple(prefixes))
                or any(token in tokens for token in re.split("[-_]", binary))):
            raise TopologyError(f"product topology forbids its declared executable {binary}")
    return executables


def downstream_platforms(root: Path, product: str) -> tuple[dict[str, str], dict[str, Any]]:
    try:
        contract = load_unique_json((root / DOWNSTREAM_ARCHIVES).read_text(encoding="utf-8"))
        if contract["archive_name_pattern"] != f"{product}-{{version}}-{{triple}}{{ext}}":
            raise TopologyError("downstream archive naming pattern differs from package producer")
        targets = contract["targets"]
        platforms = contract["platforms"]
        if not isinstance(targets, list) or not isinstance(platforms, dict):
            raise TopologyError("downstream archive contract requires targets and platforms")
        by_target = {}
        for entry in targets:
            target, platform = entry["triple"], entry["platform"]
            if not isinstance(target, str) or not isinstance(platform, str):
                raise TopologyError("downstream archive target and platform must be strings")
            if target in by_target:
                raise TopologyError(f"duplicate downstream archive target: {target}")
            by_target[target] = platform
        return by_target, platforms
    except (KeyError, TypeError, ValueError) as error:
        raise TopologyError(f"invalid {DOWNSTREAM_ARCHIVES}: {error}") from error


def classified_build_steps(steps: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    # Package binaries archives an entire directory. A new sibling producer can
    # pre-populate it even when the reviewed package commands are unchanged.
    roles = {
        "Checkout": "actions/checkout",
        "Setup Python": "actions/setup-python",
        "Install pinned release topology validator": "run",
        "Reject an occupied release tag": "run",
        "Setup Rust": "dtolnay/rust-toolchain",
        "Install cross": "run",
        "Cache cargo dependencies": "Swatinem/rust-cache",
        "Prepare exact release build identity": "run",
        "Build binaries": "run",
        "Verify exact release build identity": "run",
        "Package binaries": "run",
        "Bind post-strip package members to validated build evidence": "run",
        "Upload artifact": "actions/upload-artifact",
        "Retain release build identity evidence": "actions/upload-artifact",
    }
    classified = {}
    for step in steps:
        name = step.get("name")
        if not isinstance(name, str) or name not in roles or name in classified:
            raise TopologyError(f"release build has unknown or duplicate step {name!r}")
        role = roles[name]
        if role == "run":
            valid = "uses" not in step and isinstance(step.get("run"), str)
        else:
            uses = step.get("uses")
            action, _, revision = uses.partition("@") if isinstance(uses, str) else ("", "", "")
            valid = "run" not in step and action == role and bool(revision)
        if not valid:
            raise TopologyError(f"release build step {name!r} requires {role!r}")
        classified[name] = step
    missing = roles.keys() - classified.keys()
    if missing:
        raise TopologyError(f"release build is missing steps: {sorted(missing)}")
    return classified


def release_build_matrix(
    workflow: str, executables: list[tuple[str, str]]
) -> list[dict[str, Any]]:
    """Recognize the reviewed build job's matrix and two inventory-producing steps."""
    try:
        import yaml
    except ImportError as error:
        raise TopologyError("release build requires scripts/requirements-release.txt") from error

    class WorkflowLoader(yaml.SafeLoader):
        def construct_mapping(self, node, deep=False):
            mapping = super().construct_mapping(node, deep=deep)
            if len(mapping) != len(node.value):
                raise TopologyError("release build workflow has duplicate mapping keys")
            return mapping

    try:
        document = yaml.load(workflow, Loader=WorkflowLoader)
        build = document["jobs"]["build"]
        strategy = build["strategy"]
        matrix = strategy["matrix"]
        rows = matrix["include"]
        steps = build["steps"]
    except (yaml.YAMLError, KeyError, TypeError) as error:
        raise TopologyError(f"invalid release build job: {error}") from error
    if (
        not isinstance(build, dict)
        or set(build) - {"name", "needs", "runs-on", "timeout-minutes", "strategy", "steps"}
        or build.get("needs") != "release-metadata"
        or build.get("runs-on") != "${{ matrix.os }}"
        or set(strategy) - {"fail-fast", "matrix"}
        or set(matrix) != {"include"}
        or not isinstance(rows, list)
        or not rows
        or not isinstance(steps, list)
        or not all(isinstance(step, dict) for step in steps)
    ):
        raise TopologyError("unsupported release build job or matrix")
    for row in rows:
        if (
            not isinstance(row, dict)
            or set(row) != {"target", "os", "use_cross"}
            or not all(isinstance(row[k], str) and re.fullmatch(r"[A-Za-z0-9_.-]+", row[k])
                       for k in ("target", "os"))
            or type(row["use_cross"]) is not bool
        ):
            raise TopologyError("release build matrix requires literal target, runner and use_cross")

    # The policy provides package and --bin identities independently.
    build_commands = ["set -euo pipefail"] + [
        f'$BUILD_CMD build --locked --release --target "$TARGET" -p {package} --bin {binary}'
        for package, binary in executables
    ]
    target_env = {"TARGET": "${{ matrix.target }}"}
    package_env = {
        **target_env,
        "VERSION": "${{ needs.release-metadata.outputs.version }}",
        "USE_CROSS": "${{ matrix.use_cross }}",
    }
    product, dap = [binary for _, binary in executables]
    producers = (
        ("Build binaries", target_env, build_commands),
        ("Package binaries", package_env, package_commands(product, dap)),
    )
    classified = classified_build_steps(steps)
    producer_names = [name for name, _, _ in producers]
    if [name for name in classified if name in producer_names] != producer_names:
        raise TopologyError("release build requires Build binaries before Package binaries")
    for name, env, commands in producers:
        step = classified[name]
        if (
            set(step) != {"name", "run", "shell", "env"}
            or step["shell"] != "bash"
            or step["env"] != env
            or not isinstance(step["run"], str)
        ):
            raise TopologyError(f"release build step {name!r} has unsupported execution context")
        # Bash tokenizes ASCII spaces and tabs. For example a trailing NBSP
        # in a DAP_BIN assignment becomes part of the executable filename.
        lines = (line.strip(" \t") for line in step["run"].split("\n"))
        actual = [line for line in lines if line and not line.startswith("#")]
        if actual != commands:
            raise TopologyError(f"release build step {name!r} has unrecognized executable producer")
    return rows


def package_commands(product: str, dap: str) -> list[str]:
    """Closed command shape of release.yml's Windows/Unix package producers.

    Each command in these two branches affects what is staged, checksummed or
    archived. Recognize complete lines without interpreting or executing Bash.
    """
    body = r'''set -euo pipefail
NAME="@PRODUCT@"
if [[ "$TARGET" == *"windows"* ]]; then
  BIN="${NAME}.exe"
  DAP_BIN="@DAP@.exe"
  EXT=".zip"
else
  BIN="${NAME}"
  DAP_BIN="@DAP@"
  EXT=".tar.gz"
fi
PKG_NAME="${NAME}-${VERSION}-${TARGET}"
mkdir -p "$PKG_NAME"
cp "target/${TARGET}/release/${BIN}" "$PKG_NAME/"
cp "target/${TARGET}/release/${DAP_BIN}" "$PKG_NAME/"
if [[ "$TARGET" != *"windows"* ]] && [ "$USE_CROSS" != "true" ]; then
  strip "${PKG_NAME}/${BIN}" 2>/dev/null || true
  strip "${PKG_NAME}/${DAP_BIN}" 2>/dev/null || true
fi
cp README.md LICENSE-APACHE LICENSE-MIT "$PKG_NAME/" 2>/dev/null || true
cd "$PKG_NAME"
if command -v sha256sum >/dev/null; then
  sha256sum "$BIN" "$DAP_BIN" > SHA256SUMS.txt
else
  shasum -a 256 "$BIN" "$DAP_BIN" > SHA256SUMS.txt
fi
cd ..
if [ "$EXT" = ".zip" ]; then
  7z a "${PKG_NAME}${EXT}" "${PKG_NAME}"/*
else
  tar czf "${PKG_NAME}${EXT}" "$PKG_NAME"
fi
printf 'ASSET=%s%s\n' "$PKG_NAME" "$EXT" >> "$GITHUB_ENV"
printf 'PKG_NAME=%s\n' "$PKG_NAME" >> "$GITHUB_ENV"'''
    return [line.strip() for line in body.replace("@PRODUCT@", product).replace("@DAP@", dap).splitlines()]


def target_identity(target: str, runner: str) -> dict[str, Any]:
    if target.startswith("aarch64"):
        architecture = "aarch64"
    elif target.startswith("x86_64"):
        architecture = "x86_64"
    else:
        raise TopologyError(f"unsupported release target architecture: {target}")
    if "windows" in target:
        os_name = "windows"
    elif "apple-darwin" in target:
        os_name = "macos"
    elif "linux" in target:
        os_name = "linux"
    else:
        raise TopologyError(f"unsupported release target OS: {target}")
    libc = "gnu" if "-gnu" in target else "musl" if "-musl" in target else None
    return {
        "target": target,
        "os": os_name,
        "architecture": architecture,
        "libc": libc,
        "runner": runner,
    }


def derive_targets(release_text: str, release: str, root: Path) -> list[dict[str, Any]]:
    executables = product_executables(root)
    product = executables[0][1]
    by_target, platforms = downstream_platforms(root, product)
    targets: list[dict[str, Any]] = []
    seen: set[str] = set()
    for row in release_build_matrix(release_text, executables):
        target = row["target"]
        if target in seen:
            raise TopologyError(f"duplicate release target: {target}")
        seen.add(target)
        identity = target_identity(target, row["os"])
        platform = "windows" if identity["os"] == "windows" else "unix"
        if by_target.get(target) != platform:
            raise TopologyError(f"{target}: downstream archive must select platform {platform!r}")
        suffix = ".exe" if platform == "windows" else ""
        members = [binary + suffix for _, binary in executables]
        spec = platforms.get(platform)
        extension = ".zip" if platform == "windows" else ".tar.gz"
        if (not isinstance(spec, dict) or spec.get("ext") != extension
                or spec.get("require_executable_bit") is not (platform == "unix")):
            raise TopologyError(f"{target}: downstream {platform} archive extension or executable mode disagrees")
        identity["archive_name"] = f"{product}-{release}-{target}{extension}"
        required = spec.get("required_binaries")
        if not isinstance(required, list) or len(required) != len(members) or not all(
            name in required for name in members
        ):
            raise TopologyError(f"{target}: downstream required_binaries must contain exactly {members}")
        identity["required_members"] = [
            *members,
            "README.md",
            "LICENSE-APACHE",
            "LICENSE-MIT",
            "SHA256SUMS.txt",
        ]
        targets.append(identity)
    extra = by_target.keys() - seen
    if extra:
        raise TopologyError(f"downstream archive targets absent from release workflow: {sorted(extra)}")
    return targets


def checksum_candidate_steps(release_text: str) -> list[str]:
    """Bind the recognized producer to its supported GitHub job environment.

    This intentionally recognizes the checked-in mapping layout, not general
    YAML, inherited run configuration, or conditional workflow execution.
    """
    lines = release_text.splitlines()
    top_keys = [line.split(":", 1)[0] for line in lines if line and not line[0].isspace() and not line.startswith("#")]
    if (
        any(key not in {"name", "on", "concurrency", "permissions", "env", "jobs"} for key in top_keys)
        or len(top_keys) != len(set(top_keys))
        or lines.count("jobs:") != 1
    ):
        raise TopologyError("checksum producer has unsupported workflow execution context")
    if "env" in top_keys:
        if "env:" not in lines:
            raise TopologyError("checksum producer has unsupported workflow environment")
        env_start = lines.index("env:") + 1
        env_end = next((index for index in range(env_start, len(lines)) if lines[index] and not lines[index][0].isspace() and not lines[index].startswith("#")), len(lines))
        environment = [line for line in lines[env_start:env_end] if line.strip() and not line.lstrip().startswith("#")]
        if sorted(environment) != ["  CARGO_TERM_COLOR: always", "  RUST_BACKTRACE: 1"]:
            raise TopologyError("checksum producer has unsupported workflow environment")
    jobs_start = lines.index("jobs:")
    jobs_end = next((index for index in range(jobs_start + 1, len(lines)) if lines[index] and not lines[index][0].isspace() and not lines[index].startswith("#")), len(lines))
    jobs = lines[jobs_start + 1:jobs_end]
    starts = [index for index, line in enumerate(jobs) if line == "  candidate:"]
    if len(starts) != 1:
        raise TopologyError("checksum producer requires exactly one candidate job")
    start = starts[0]
    end = next((index for index in range(start + 1, len(jobs)) if jobs[index].strip() and len(jobs[index]) - len(jobs[index].lstrip()) <= 2), len(jobs))
    candidate = jobs[start + 1:end]
    fields = [line for line in candidate if line.strip() and not line.lstrip().startswith("#") and len(line) - len(line.lstrip()) == 4]
    keys = [line.strip().split(":", 1)[0] for line in fields]
    allowed = {"name", "needs", "runs-on", "timeout-minutes", "permissions", "steps"}
    if len(keys) != len(set(keys)) or any(key not in allowed for key in keys):
        raise TopologyError("checksum producer has unsupported candidate execution context")
    if "    needs: [build, release-metadata]" not in fields or "    runs-on: ubuntu-24.04" not in fields or "    steps:" not in fields:
        raise TopologyError("checksum producer requires candidate build dependencies, Linux runner and steps")
    step_start = candidate.index("    steps:") + 1
    step_end = next((index for index in range(step_start, len(candidate)) if candidate[index].strip() and len(candidate[index]) - len(candidate[index].lstrip()) <= 4), len(candidate))
    steps = candidate[step_start:step_end]
    producer_starts = [index for index, line in enumerate(steps) if line == "      - name: Generate consolidated SHA256SUMS"]
    if len(producer_starts) != 1:
        raise TopologyError("checksum producer requires exactly one candidate step")
    # This complete ordered prelude owns the producer's inputs and environment.
    # Any extra or changed command must be reviewed before v2 can describe it.
    expected_prefix = '''      - name: Checkout
        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          persist-credentials: false

      - name: Setup Rust
        uses: dtolnay/rust-toolchain@683b588c487a69d01f6c6ddf40f036ff682cc2c8 # stable (master)
        with:
          toolchain: stable

      - name: Download release archive artifacts
        uses: actions/download-artifact@3e5f45b2cfb9172054b4087a40e8e0b5a5461e7c # v8.0.1
        with:
          pattern: perllsp-*
          path: artifacts

      - name: Download exact build identity evidence
        uses: actions/download-artifact@3e5f45b2cfb9172054b4087a40e8e0b5a5461e7c # v8.0.1
        with:
          pattern: release-build-identity-*
          path: candidate/evidence

      - name: Display structure of downloaded files
        run: ls -R artifacts

'''
    if [line for line in steps[:producer_starts[0]] if line.strip()] != [
        line for line in expected_prefix.splitlines() if line.strip()
    ]:
        raise TopologyError("checksum producer candidate prefix is not recognized")
    return steps


def consolidated_checksum_producer(release_text: str) -> str:
    """Recognize the bounded archive-copy/checksum producer, without executing it.

    This is a closed source-shape contract, not a Bash interpreter. A changed
    producer must be reviewed with its execution oracle before v2 can project it.
    The duplicate-name guard, destination, coverage and hash pipeline all matter.
    """
    if sum(line.strip() == "- name: Generate consolidated SHA256SUMS" for line in release_text.splitlines()) != 1:
        raise TopologyError("release workflow must contain exactly one consolidated checksum producer")
    lines = checksum_candidate_steps(release_text)
    starts = [
        index for index, line in enumerate(lines)
        if line == "      - name: Generate consolidated SHA256SUMS"
    ]
    if len(starts) != 1:
        raise TopologyError("release workflow must contain exactly one consolidated checksum producer")
    start = starts[0]
    indent = len(lines[start]) - len(lines[start].lstrip())
    step = []
    for line in lines[start + 1:]:
        if line.strip() and len(line) - len(line.lstrip()) <= indent:
            break
        if line.strip():
            step.append(line)
    if (
        not step or step[0] != " " * (indent + 2) + "run: |"
        or any(not line.startswith(" " * (indent + 4)) for line in step[1:])
    ):
        raise TopologyError("consolidated checksum producer has an unsupported step shape")
    body = "\n".join(line[indent + 4:] for line in step[1:]) + "\n"
    expected = r'''set -euo pipefail
mkdir -p candidate/dist
declare -A ARCHIVE_NAMES=()
while IFS= read -r -d '' archive; do
  name=$(basename "$archive")
  if [ -n "${ARCHIVE_NAMES[$name]:-}" ]; then
    printf '::error::Duplicate archive filename: %s\n' "$name"
    exit 1
  fi
  ARCHIVE_NAMES[$name]=1
  cp "$archive" candidate/dist/
done < <(find artifacts -type f \( -name '*.tar.gz' -o -name '*.zip' \) -print0)
cd candidate/dist
find . -maxdepth 1 -type f \( -name '*.tar.gz' -o -name '*.zip' \) -print0 | \
  sort -z | \
  xargs -0 sha256sum | sed 's|  \./|  |' > SHA256SUMS
cat SHA256SUMS
'''
    # Shell indentation carries no meaning here; compare every command,
    # including loop bodies, rather than checking isolated token presence.
    if [line.strip() for line in body.splitlines()] != [
        line.strip() for line in expected.splitlines()
    ]:
        raise TopologyError("consolidated checksum producer command shape is not recognized")
    return body


def derive_checksum_assets(
    release_text: str, targets: list[dict[str, Any]]
) -> list[dict[str, Any]]:
    consolidated_checksum_producer(release_text)
    return [{
        "asset_name": "SHA256SUMS",
        "algorithm": "sha256",
        "channel": "github_release",
        "archive_targets": sorted(target["target"] for target in targets),
    }]


def normalized_producer_ast(value: Any) -> Any:
    """Keep semantic AST fields stable across Python's empty type-parameter addition."""
    if isinstance(value, ast.AST):
        return [type(value).__name__, {
            name: normalized_producer_ast(field)
            for name, field in ast.iter_fields(value)
            if not (name == "type_params" and field == [])
        }]
    if isinstance(value, list):
        return [normalized_producer_ast(item) for item in value]
    if isinstance(value, bytes):
        return {"bytes": value.hex()}
    if value is Ellipsis:
        return {"ellipsis": True}
    if value is None or isinstance(value, (str, int, float, bool)):
        return value
    raise TopologyError(f"unsupported producer AST value: {type(value).__name__}")


def validate_sbom_release_selection(release_text: str) -> None:
    """Admit the source asset-selection edge, not publisher execution or authority."""
    lines = release_text.splitlines()
    if lines.count("jobs:") != 1:
        raise TopologyError("subject producer requires one top-level jobs mapping")
    jobs_start = lines.index("jobs:") + 1
    jobs_end = next((index for index in range(jobs_start, len(lines))
                     if lines[index] and not lines[index][0].isspace()
                     and not lines[index].startswith("#")), len(lines))
    lines = lines[jobs_start:jobs_end]
    if lines.count("  publish-release:") != 1:
        raise TopologyError("subject producer requires one publish-release job")
    start = lines.index("  publish-release:") + 1
    end = next((index for index in range(start, len(lines))
                if lines[index].strip() and not lines[index].lstrip().startswith("#")
                and len(lines[index]) - len(lines[index].lstrip()) <= 2), len(lines))
    job = lines[start:end]
    marker = "      - name: Create GitHub Release from terminal candidate"
    if job.count("    steps:") != 1 or lines.count(marker) != 1 or marker not in job:
        raise TopologyError("subject producer requires one GitHub release selection step")
    steps_start = job.index("    steps:") + 1
    steps_end = next((index for index in range(steps_start, len(job))
                      if job[index].strip() and not job[index].lstrip().startswith("#")
                      and len(job[index]) - len(job[index].lstrip()) <= 4), len(job))
    job = job[steps_start:steps_end]
    if marker not in job:
        raise TopologyError("subject producer release selection must be in the steps list")
    step_start = job.index(marker)
    step_end = next((index for index in range(step_start + 1, len(job))
                     if job[index].strip() and not job[index].lstrip().startswith("#")
                     and len(job[index]) - len(job[index].lstrip()) <= 6), len(job))
    expected = '''      - name: Create GitHub Release from terminal candidate
        uses: softprops/action-gh-release@efb35369e0ad2afab669f228072c1b0d510eae64 # v3.0.3
        with:
          files: candidate/dist/*
          body_path: candidate/release_notes.md
          draft: false
          prerelease: ${{ needs.release-metadata.outputs.prerelease == 'true' }}
          tag_name: ${{ needs.release-metadata.outputs.tag }}
          target_commitish: ${{ github.sha }}
          generate_release_notes: false
          fail_on_unmatched_files: true
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
'''
    actual = [line for line in job[step_start:step_end] if line.strip() and not line.lstrip().startswith("#")]
    if actual != expected.splitlines():
        raise TopologyError("subject producer GitHub release asset selection is not recognized")


def derive_subject_projection(release_text: str, root: Path) -> dict[str, Any]:
    """Admit the reviewed producer shape without executing producer code.

    The AST identities cover the shared projection and terminal producer module,
    not its transitive imports. Unsupported semantic
    producer changes require review before this selected schema can describe them.
    """
    expected_identities = {
        "release_subject_projection.py": "30d16c63d6ee4e9778c55bbd31a796749d32035cb089711aca8b813e7163952c",
        "release_terminal_manifest.py": "88c0b127ffd227e8a2d44c2bc12c83fb5162006a53c31d0486f37ba126c250d5",
    }
    for name, expected_identity in expected_identities.items():
        for directory in (root / "scripts", Path(__file__).resolve().parent):
            try:
                tree = ast.parse((directory / name).read_text(encoding="utf-8"))
            except (OSError, UnicodeDecodeError, SyntaxError) as error:
                raise TopologyError(f"cannot inspect subject producer {name}: {error}") from error
            identity = hashlib.sha256(json.dumps(normalized_producer_ast(tree), sort_keys=True).encode()).hexdigest()
            if identity != expected_identity:
                raise TopologyError(f"unsupported subject producer AST: {name}")
    steps = checksum_candidate_steps(release_text)
    start = next((index for index, line in enumerate(steps)
                  if line == "      - name: Verify release archives ship the DAP binary"), None)
    expected = r'''      - name: Verify release archives ship the DAP binary
        env:
          VERSION: ${{ needs.release-metadata.outputs.version }}
        run: |
          set -euo pipefail
          cargo xtask release artifact-check \
            --dist candidate/dist \
            --version "$VERSION"

      - name: Verify curated release notes exist
        id: release_notes_preflight
        env:
          TAG: ${{ needs.release-metadata.outputs.tag }}
        run: |
          set -euo pipefail
          NOTE_FILE="docs/releases/${TAG}.md"
          if [ ! -f "$NOTE_FILE" ]; then
            printf '::error file=%s::Curated release notes missing for %s. See RELEASE.md "Release History Updates" — every release must ship docs/releases/%s.md before tagging.\n' "$NOTE_FILE" "$TAG" "$TAG"
            exit 1
          fi
          printf 'note_file=%s\n' "$NOTE_FILE" >> "$GITHUB_OUTPUT"
          printf 'Found curated release notes: %s\n' "$NOTE_FILE"

      - name: Generate release notes from docs/releases/<tag>.md
        id: release_notes
        env:
          TAG: ${{ needs.release-metadata.outputs.tag }}
        run: |
          set -euo pipefail
          cargo xtask release-notes --tag "$TAG" --output release_notes.md
          echo "--- release_notes.md ---"
          cat release_notes.md
          echo "--- /release_notes.md ---"

      - name: Install cargo-sbom (preflight)
        run: |
          set -euo pipefail
          cargo install cargo-sbom --version 0.9.1 --locked

      - name: Generate and validate nonempty SPDX SBOM
        run: |
          set -euo pipefail
          cargo sbom --output-format spdx_json_2_3 > candidate/dist/sbom-spdx.json
          test -s candidate/dist/sbom-spdx.json

      - name: Build terminal artifact manifest
        env:
          SOURCE_SHA: ${{ github.sha }}
          TAG: ${{ needs.release-metadata.outputs.tag }}
        run: |
          set -euo pipefail
          cp release_notes.md candidate/release_notes.md
          python3 scripts/release_terminal_manifest.py \
            --candidate candidate \
            --source-sha "$SOURCE_SHA" \
            --tag "$TAG"
          python3 scripts/release_terminal_manifest.py \
            --candidate candidate \
            --source-sha "$SOURCE_SHA" \
            --tag "$TAG" \
            --check

      - name: Attest exact terminal candidate subjects
        uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6 # v4.2.2
        with:
          subject-checksums: candidate/attestation-subjects.sha256

      - name: Upload terminal candidate
        uses: actions/upload-artifact@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a # v7.0.1
        with:
          name: release-terminal-candidate
          path: candidate
          if-no-files-found: error
          retention-days: 7
'''
    meaningful = lambda lines: [line for line in lines if line.strip() and not line.lstrip().startswith("#")]
    if start is None or meaningful(steps[start:]) != meaningful(expected.splitlines()):
        raise TopologyError("subject producer candidate suffix is not recognized")
    checksum_start = steps.index("      - name: Generate consolidated SHA256SUMS")
    intervening_steps = [line for line in steps[checksum_start:start] if line.startswith("      - ")]
    if intervening_steps != ["      - name: Generate consolidated SHA256SUMS"]:
        raise TopologyError("subject producer has unexpected intervening steps")
    consolidated_checksum_producer(release_text)
    validate_sbom_release_selection(release_text)
    return topology_subject_projection()


def workspace_member_manifest_paths(
    metadata: dict[str, Any], root: Path
) -> list[str]:
    packages = {
        package["id"]: package
        for package in metadata.get("packages", [])
        if isinstance(package, dict) and isinstance(package.get("id"), str)
    }
    paths: list[str] = []
    for member_id in metadata.get("workspace_members", []):
        package = packages.get(member_id)
        if package is None or not isinstance(package.get("manifest_path"), str):
            raise TopologyError(f"workspace member metadata is incomplete: {member_id}")
        try:
            relative = (
                Path(package["manifest_path"])
                .resolve()
                .relative_to(root.resolve())
                .as_posix()
            )
        except ValueError as error:
            raise TopologyError(
                f"workspace member manifest escapes checkout: {package['manifest_path']}"
            ) from error
        if relative not in paths:
            paths.append(relative)
    return paths


def source_paths(
    crates: list[dict[str, Any]], workspace_manifests: list[str] | None = None,
    schema_version: int = SCHEMA,
) -> list[str]:
    paths = [
        schema_relative_path(schema_version) if path == SCHEMA_RELATIVE_PATH else path
        for path in SOURCE_PATHS
    ]
    if schema_version in (3, 4):
        paths.extend(["scripts/release_subject_projection.py", "scripts/release_terminal_manifest.py"])
    if schema_version == 4:
        paths.append("scripts/release_vsix_mapping.py")
    manifests = workspace_manifests
    if manifests is None:
        manifests = []
        for crate in crates:
            package_path = crate.get("package_path")
            if not isinstance(package_path, str):
                raise TopologyError("published crate package_path must be a string")
            package = Path(package_path)
            if package.is_absolute() or ".." in package.parts:
                raise TopologyError(
                    f"published crate package_path escapes checkout: {package_path}"
                )
            manifests.append((package / "Cargo.toml").as_posix())
    for manifest in manifests:
        if manifest not in paths:
            paths.append(manifest)
    return paths


def workspace_inherited_package_names(
    root: Path, workspace_manifests: list[str]
) -> dict[str, str]:
    inherited: dict[str, str] = {}
    for relative in workspace_manifests:
        try:
            value = tomllib.loads((root / relative).read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as error:
            raise TopologyError(f"cannot read workspace manifest {relative}: {error}") from error
        package = value.get("package", {})
        name = package.get("name") if isinstance(package, dict) else None
        version = package.get("version") if isinstance(package, dict) else None
        if isinstance(name, str) and isinstance(version, dict) and version == {"workspace": True}:
            inherited[name] = relative
    return inherited


def source_hashes_for_paths(root: Path, paths: list[str]) -> dict[str, str]:
    result: dict[str, str] = {}
    for relative in paths:
        path = root / relative
        if not path.is_file():
            raise TopologyError(f"topology source is missing: {relative}")
        result[relative] = sha256(path)
    return result


def ensure_committed_topology_inputs(root: Path, paths: list[str]) -> None:
    """Require every topology input to be tracked and clean in its checkout.

    Release output manifests are intentionally outside this set and may remain
    untracked.  Git performs the comparison through its configured filters, so
    a checkout with a harmless working-tree newline conversion is handled the
    same way as every other committed file.
    """
    tracked = subprocess.run(
        ["git", "ls-files", "--error-unmatch", "--", *paths],
        cwd=root,
        check=False,
        capture_output=True,
        text=True,
    )
    if tracked.returncode not in (0, 1):
        detail = tracked.stderr.strip() or "git ls-files failed"
        raise TopologyError(f"cannot inspect tracked topology inputs: {detail}")
    tracked_paths = set(tracked.stdout.splitlines())
    missing = sorted(set(paths) - tracked_paths)
    if missing:
        raise TopologyError(
            "topology inputs are not tracked: " + ", ".join(missing)
        )
    for label, extra in (("unstaged", []), ("staged", ["--cached"])):
        result = subprocess.run(
            ["git", "diff", "--quiet", *extra, "--", *paths],
            cwd=root,
            check=False,
            capture_output=True,
            text=True,
        )
        if result.returncode == 1:
            raise TopologyError(f"topology input has {label} changes")
        if result.returncode != 0:
            detail = result.stderr.strip() or "git diff failed"
            raise TopologyError(f"cannot inspect {label} topology inputs: {detail}")


def load_manifest(path: Path) -> dict[str, Any]:
    try:
        value = load_topology_json(path.read_text(encoding="utf-8"), supported_versions=(1, 2, 3, 4), require_unique_keys=True)
    except (OSError, ValueError) as error:
        raise TopologyError(f"cannot read frozen topology {path}: {error}") from error
    if not isinstance(value, dict):
        raise TopologyError("frozen topology must be a JSON object")
    return value


def load_frozen_authority(
    path: Path, expected_digest: str | None
) -> tuple[dict[str, Any], str]:
    if expected_digest is None or not re.fullmatch(r"[0-9a-f]{64}", expected_digest):
        raise TopologyError(
            "prepared validation requires a lowercase 64-hex frozen topology digest"
        )
    try:
        raw = path.read_bytes()
    except OSError as error:
        raise TopologyError(f"cannot read frozen topology {path}: {error}") from error
    actual_digest = hashlib.sha256(raw).hexdigest()
    if actual_digest != expected_digest:
        raise TopologyError(
            "frozen topology digest differs from --frozen-topology-sha256"
        )
    try:
        value = load_topology_json(raw, supported_versions=(1, 2, 3, 4), require_unique_keys=True)
    except ValueError as error:
        raise TopologyError(f"cannot parse frozen topology {path}: {error}") from error
    if not isinstance(value, dict):
        raise TopologyError("frozen topology must be a JSON object")
    return value, actual_digest


def immutable_projection(manifest: dict[str, Any]) -> dict[str, Any]:
    """Return the product-subject portion that preparation must preserve.

    Version-bearing labels are deliberately removed because preparation may
    derive new package, archive, and VSIX identities. Source hashes are
    checked separately against normalized source bytes.
    All other membership, ordering, target, install, and channel fields remain
    load-bearing.
    """
    projected = deepcopy(manifest)
    projected.pop("release", None)
    projected.pop("workspace_version", None)
    projected.pop("prepared_swarm_sha", None)
    projected["frozen_product_sha"] = "<frozen-product>"
    for crate in projected.get("published_crates", []):
        if isinstance(crate, dict):
            crate.pop("version", None)
    for target in projected.get("binary_targets", []):
        if isinstance(target, dict):
            target.pop("archive_name", None)
    vsix = projected.get("vsix")
    if isinstance(vsix, dict):
        vsix.pop("version", None)
        vsix.pop("asset_name", None)
    return projected


def version_derived_source_paths(published_paths: set[str]) -> set[str]:
    return VERSION_DERIVED_SOURCE_PATHS | published_paths


def normalized_source_value(
    root: Path,
    relative: str,
    release: str,
    published_names: set[str],
    published_paths: set[str],
    workspace_inherited_names: set[str] | None = None,
) -> Any:
    path = root / relative
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise TopologyError(f"cannot read source {relative}: {error}") from error
    if (
        relative == "Cargo.toml"
        or relative in published_paths
        or Path(relative).name == "Cargo.toml"
    ):
        try:
            value = tomllib.loads(text)
        except tomllib.TOMLDecodeError as error:
            raise TopologyError(f"cannot parse source {relative}: {error}") from error
        version_names = published_names | (workspace_inherited_names or set())
        if relative == "Cargo.toml":
            workspace = value.get("workspace", {})
            if not isinstance(workspace, dict):
                raise TopologyError("Cargo.toml [workspace] must be a table")
            package = workspace.get("package", {})
            if isinstance(package, dict) and package.get("version") == release:
                package["version"] = "<version>"
            dependencies = workspace.get("dependencies", {})
            if not isinstance(dependencies, dict):
                raise TopologyError("workspace.dependencies must be a table")
        else:
            package = value.get("package", {})
            if (
                isinstance(package, dict)
                and package.get("name") in published_names
                and package.get("version") == release
            ):
                package["version"] = "<version>"
            for section in ("dependencies", "dev-dependencies", "build-dependencies"):
                table = value.get(section, {})
                if not isinstance(table, dict):
                    raise TopologyError(f"{relative} [{section}] must be a table")
                for name, dependency in table.items():
                    if (
                        name in version_names
                        and isinstance(dependency, dict)
                        and (
                            dependency.get("path") is not None
                            or dependency.get("workspace") is True
                        )
                        and dependency.get("version") == release
                    ):
                        dependency["version"] = "<version>"
        if relative == "Cargo.toml":
            for name, dependency in dependencies.items():
                if (
                    name in version_names
                    and isinstance(dependency, dict)
                    and (
                        dependency.get("path") is not None
                        or dependency.get("workspace") is True
                    )
                    and dependency.get("version") == release
                ):
                    dependency["version"] = "<version>"
        return value
    if relative == "Cargo.lock":
        try:
            value = tomllib.loads(text)
        except tomllib.TOMLDecodeError as error:
            raise TopologyError(f"cannot parse source {relative}: {error}") from error
        lock_version_names = published_names | (workspace_inherited_names or set())
        for package in value.get("package", []):
            if (
                isinstance(package, dict)
                and package.get("name") in lock_version_names
                and package.get("source") is None
                and package.get("version") == release
            ):
                package["version"] = "<version>"
        return value
    if relative == "vscode-extension/package.json":
        value = json.loads(text)
        if isinstance(value, dict) and value.get("version") == release:
            value["version"] = "<version>"
        return value
    return text


def validate_source_transition(
    frozen: dict[str, Any],
    prepared: dict[str, Any],
    frozen_root: Path,
    prepared_root: Path,
) -> None:
    frozen_sources = frozen.get("sources")
    prepared_sources = prepared.get("sources")
    if not isinstance(frozen_sources, dict) or not isinstance(prepared_sources, dict):
        raise TopologyError("frozen/prepared source inventories must be objects")
    mapped_transition = frozen.get("schema") == 3 and prepared.get("schema") == 4
    if mapped_transition:
        # Both contracts must have landed before the product freeze. Switching
        # the inventory's selected schema is metadata, changing its bytes is not.
        for version in (3, 4):
            relative = schema_relative_path(version)
            ensure_committed_topology_inputs(frozen_root, [relative])
            ensure_committed_topology_inputs(prepared_root, [relative])
            if (frozen_root / relative).read_bytes() != (prepared_root / relative).read_bytes():
                raise TopologyError("mapped preparation changed a topology schema")
        for inventory, root, version in ((frozen_sources, frozen_root, 3), (prepared_sources, prepared_root, 4)):
            relative = schema_relative_path(version)
            if inventory.get(relative) != {"path": relative, "sha256": sha256(root / relative)}:
                raise TopologyError("mapped transition has stale selected schema identity")
        helper = "scripts/release_vsix_mapping.py"
        for root in (frozen_root, prepared_root):
            ensure_committed_topology_inputs(root, [helper])
        if (frozen_root / helper).read_bytes() != (prepared_root / helper).read_bytes():
            raise TopologyError("mapped preparation changed the mapping helper")
        if prepared_sources.get(helper) != {"path": helper, "sha256": sha256(prepared_root / helper)}:
            raise TopologyError("mapped transition has stale mapping helper identity")
        prepared_sources = {key: value for key, value in prepared_sources.items() if key != helper}
        frozen_sources = {key: value for key, value in frozen_sources.items() if key != schema_relative_path(3)}
        prepared_sources = {key: value for key, value in prepared_sources.items() if key != schema_relative_path(4)}
    if set(frozen_sources) != set(prepared_sources):
        raise TopologyError("prepared topology changes the source path set")
    if git_head(frozen_root) != frozen.get("frozen_product_sha"):
        raise TopologyError("frozen topology does not identify the supplied frozen checkout")
    published_names = {
        entry.get("name")
        for entry in frozen.get("published_crates", [])
        if isinstance(entry, dict) and isinstance(entry.get("name"), str)
    }
    published_paths = {
        (Path(entry["package_path"]) / "Cargo.toml").as_posix()
        for entry in frozen.get("published_crates", [])
        if isinstance(entry, dict) and isinstance(entry.get("package_path"), str)
    }
    ensure_committed_topology_inputs(frozen_root, sorted(frozen_sources))
    ensure_committed_topology_inputs(prepared_root, sorted(prepared_sources))
    workspace_manifests = sorted(
        relative
        for relative in frozen_sources
        if relative != "Cargo.toml" and Path(relative).name == "Cargo.toml"
    )
    frozen_inherited = workspace_inherited_package_names(
        frozen_root, workspace_manifests
    )
    prepared_inherited = workspace_inherited_package_names(
        prepared_root, workspace_manifests
    )
    if frozen_inherited != prepared_inherited:
        raise TopologyError(
            "prepared source changed workspace-inherited package membership"
        )
    version_sources = version_derived_source_paths(
        published_paths | set(workspace_manifests)
    )
    frozen_release = frozen.get("release")
    prepared_release = prepared.get("release")
    if not isinstance(frozen_release, str) or not isinstance(prepared_release, str):
        raise TopologyError("frozen/prepared release identities must be strings")
    for relative in sorted(frozen_sources):
        frozen_source = frozen_sources[relative]
        prepared_source = prepared_sources[relative]
        if not isinstance(frozen_source, dict) or not isinstance(prepared_source, dict):
            raise TopologyError(f"source inventory entry is not an object: {relative}")
        frozen_path = frozen_root / relative
        prepared_path = prepared_root / relative
        if not frozen_path.is_file() or not prepared_path.is_file():
            raise TopologyError(f"prepared source is missing: {relative}")
        if sha256(frozen_path) != frozen_source.get("sha256"):
            raise TopologyError(f"frozen source hash is stale: {relative}")
        if sha256(prepared_path) != prepared_source.get("sha256"):
            raise TopologyError(f"prepared source hash is stale: {relative}")
        if relative not in version_sources:
            if frozen_path.read_bytes() != prepared_path.read_bytes():
                raise TopologyError(
                    f"prepared source changed outside version metadata: {relative}"
                )
            continue
        if normalized_source_value(
            frozen_root,
            relative,
            frozen_release,
            published_names,
            published_paths,
            set(frozen_inherited),
        ) != normalized_source_value(
            prepared_root,
            relative,
            prepared["vsix"]["version"] if mapped_transition and relative == "vscode-extension/package.json" else prepared_release,
            published_names,
            published_paths,
            set(frozen_inherited),
        ):
            raise TopologyError(
                f"prepared source changed outside version metadata: {relative}"
            )


def validate_prepared_projection(
    frozen: dict[str, Any],
    prepared: dict[str, Any],
    frozen_digest: str,
    frozen_topology_path: Path,
    frozen_root: Path,
    prepared_root: Path,
) -> None:
    authoritative, actual_digest = load_frozen_authority(frozen_topology_path, frozen_digest)
    if authoritative != frozen or actual_digest != frozen_digest:
        raise TopologyError("frozen topology authority bytes do not match supplied baseline")
    schema_validate(frozen, frozen_root)
    schema_validate(prepared, prepared_root)
    frozen_version = topology_schema_version(frozen.get("schema"))
    prepared_version = topology_schema_version(prepared.get("schema"))
    mapped_transition = frozen_version == 3 and prepared_version == 4
    if prepared_version == 4 and not mapped_transition:
        raise TopologyError("mapped preparation requires an explicit frozen v3 topology")
    if frozen_version != prepared_version and not mapped_transition:
        raise TopologyError("frozen/prepared topology schema versions must match")
    if frozen.get("prepared_swarm_sha") is not None:
        raise TopologyError("frozen topology must not already bind prepared_swarm_sha")
    if frozen.get("frozen_product_sha") != prepared.get("frozen_product_sha"):
        raise TopologyError("prepared topology does not retain frozen_product_sha")
    frozen_subjects = deepcopy(frozen)
    prepared_subjects = deepcopy(prepared)
    frozen_subjects.pop("sources", None)
    prepared_subjects.pop("sources", None)
    if mapped_transition:
        package = json.loads((prepared_root / "vscode-extension/package.json").read_text(encoding="utf-8"))
        try:
            expected = mapped_vsix_identity(mapping_from_topology(prepared), package, prepared["release"], prepared["prepared_swarm_sha"])
        except ValueError as error:
            raise TopologyError(str(error)) from error
        if any(prepared["vsix"].get(key) != value for key, value in expected.items()):
            raise TopologyError("prepared mapped identity differs from accepted package")
        # The mapping is admitted above, not discarded as arbitrary metadata.
        # All inherited membership, target, channel and claim fields survive the
        # comparison, including native member lists and subject projection.
        prepared_subjects["schema"] = 3
        for key in ("candidate_id", "publisher", "name", "pre_release"):
            prepared_subjects["vsix"].pop(key)
    if immutable_projection(frozen_subjects) != immutable_projection(prepared_subjects):
        raise TopologyError(
            "prepared topology changes an immutable frozen product subject "
            f"(frozen digest {frozen_digest})"
        )
    validate_source_transition(frozen, prepared, frozen_root, prepared_root)


# Characters whose preceding token leaves the parser in a position where the
# next `/` must be a regex literal rather than division: assignment,
# open/close delimiters, statement separators, type annotations, the `=>`
# arrow, the unary/binary operators that do not permit division, and the
# power/bitwise operators.  The closing delimiters `)]}` ALSO permit a regex
# (the postfix-`/` shorthand is not used by the managed downloader, but we
# keep the conservative rule for symmetry with TypeScript's own lexer).
_REGEX_STARTER_CHARS = frozenset("=([,;{}?:!&|~+-*/%<>^")


def _first_identifier(needle: str) -> str | None:
    """Return the first TypeScript identifier in ``needle``, or ``None``.

    Used by ``_has_executable_substring`` to anchor the position check at a
    chunk of the needle that is not part of a string literal.  String
    literals are masked by ``_mask_typescript_non_code`` (positions of the
    quote characters and the literal body are blanked to spaces), so a
    full-string equality check would reject matches whose string literal
    appears in real code.  Verifying that the leading identifier sits in
    executable source is enough to confirm the rest of the needle lives in
    code.
    """
    i = 0
    while i < len(needle):
        ch = needle[i]
        if ch.isalpha() or ch == "_" or ch == "$":
            j = i
            while j < len(needle) and (needle[j].isalnum() or needle[j] in "_$"):
                j += 1
            return needle[i:j]
        i += 1
    return None


def _has_executable_substring(source: str, executable_source: str, needle: str) -> bool:
    """True when ``needle`` appears in ``source`` AND the leading identifier
    of the match sits in executable code (a comment or regex literal does
    not count).

    Position-aware counterpart to ``needle in source``.  The raw source is
    searched for ``needle``; for each match the leading identifier's
    position in the masked source is verified.  String literals are masked
    by ``_mask_typescript_non_code`` so the substring may not be
    byte-identical at that position; checking the leading identifier is
    sufficient because identifiers cannot appear inside comments, regex
    literals, or string literals.
    """
    if not needle:
        return False
    anchor = _first_identifier(needle)
    if not anchor:
        # Fall back to a literal check if the needle has no identifier.
        for match in re.finditer(re.escape(needle), source):
            if (
                executable_source[match.start() : match.start() + len(needle)]
                == needle
            ):
                return True
        return False
    for match in re.finditer(re.escape(needle), source):
        anchor_pos = match.start() + needle.index(anchor)
        if executable_source[anchor_pos : anchor_pos + len(anchor)] == anchor:
            return True
    return False


def _mask_typescript_non_code(
    source: str, mask_template_literal_bodies: bool = False
) -> str:
    """Blank TypeScript non-code positions while preserving line numbers.

    TypeScript has four non-code lexical forms that, if left intact, would
    let a comment or non-code string satisfy a target-derivation scan:

      1. line comments    ``// ...``
      2. block comments   ``/* ... */``
      3. string literals  ``'...'`` and ``"..."``
      4. regex literals   ``/.../[flags]``

    Template literals (``\\`...\\```) are masked only when
    ``mask_template_literal_bodies`` is True.  The default pass keeps the
    template literal body verbatim because the Linux check uses the
    production substring ``${archPrefix}-unknown-linux-${libc}`` inside the
    template literal as its authority.  When the identifier-side check
    needs to be strict (e.g. ``return WINDOWS_X64_TARGET`` must not be
    satisfied by ``\\`return WINDOWS_X64_TARGET\\```) the caller asks for a
    second pass that blanks template literal bodies too.

    Regex literals are lexically ambiguous with division (``/``), so they
    need a small character-based lexer.  ``/`` opens a regex literal only
    when the lexer is in a term position: start of input, after an operator
    or punctuation that disallows division, or after a newline.  After an
    identifier, number, string, template, or closing bracket the ``/`` is
    division and is left intact.  Unterminated literals fail closed by
    treating the rest of the line as code rather than silently admitting a
    partial match.
    """
    out: list[str] = []
    i = 0
    n = len(source)
    # True at start-of-input and after newline/operator/punctuation that
    # cannot terminate a value-producing expression.  An identifier, number,
    # closing bracket, string, or template resets it to False.
    expect_term = True

    while i < n:
        c = source[i]
        # Whitespace: pass through, newline resets expect_term so the next
        # token starts an expression position.
        if c.isspace():
            if c == "\n":
                expect_term = True
            out.append(c)
            i += 1
            continue
        # Line comment: // ... \n
        if c == "/" and i + 1 < n and source[i + 1] == "/":
            j = i
            while j < n and source[j] != "\n":
                j += 1
            out.append(" " * (j - i))
            i = j
            continue
        # Block comment: /* ... */  (preserve newlines so line numbers match)
        if c == "/" and i + 1 < n and source[i + 1] == "*":
            end = source.find("*/", i + 2)
            j = n if end == -1 else end + 2
            chunk = source[i:j]
            out.append("".join("\n" if ch == "\n" else " " for ch in chunk))
            i = j
            continue
        # String literal: '...' or "..."  MASKED so that pseudo-returns of the
        # form ``'return WINDOWS_X64_TARGET'`` or ``"return 'x86_64-pc-
        # windows-msvc'"`` cannot satisfy the Windows check below.  Windows
        # does its own ``re.finditer`` over the raw source and then re-checks
        # each match against this masked source to confirm it lives in
        # executable code; a string-literal pseudo-return is masked, so the
        # position check fails and the target is not admitted.
        if c in ("'", '"'):
            quote = c
            j = i + 1
            while j < n:
                if source[j] == "\\" and j + 1 < n:
                    j += 2
                    continue
                if source[j] == quote:
                    j += 1
                    break
                if source[j] == "\n":
                    # Unterminated string: stop at the newline (fail closed).
                    break
                j += 1
            chunk = source[i:j]
            out.append("".join("\n" if ch == "\n" else " " for ch in chunk))
            expect_term = False  # a string is a complete expression term
            i = j
            continue
        # Template literal: `...`  Two masks exist:
        #
        # * The Linux-construction substring (``${archPrefix}-unknown-linux-
        #   ${libc}``) is the production authority, so the template literal
        #   body MUST be visible in the mask returned to
        #   ``derive_downloader_targets``.  ``_has_executable_substring`` is
        #   called with this mask to confirm the template literal sits in
        #   executable code.
        # * The Windows-construction identifier check (``return
        #   WINDOWS_X64_TARGET``) must not admit a template-literal pseudo-
        #   return like `` `return WINDOWS_X64_TARGET` ``.  The mask used by
        #   that check (built by ``_mask_typescript_identifier_unsafe``)
        #   blanks template literal bodies as well.
        #
        # The default branch here is the "linux-visible" pass: append the
        # template literal verbatim.  ``_mask_typescript_identifier_unsafe``
        # replaces this branch with a blanked-body pass for callers that
        # need to verify identifiers.
        if c == "`":
            j = i + 1
            while j < n:
                if source[j] == "\\" and j + 1 < n:
                    j += 2
                    continue
                if source[j] == "`":
                    j += 1
                    break
                j += 1
            chunk = source[i:j]
            if mask_template_literal_bodies:
                out.append(
                    "".join("\n" if ch == "\n" else " " for ch in chunk)
                )
            else:
                out.append(chunk)
            expect_term = False
            i = j
            continue
        # Regex literal: /.../[flags]  (only in term position)
        if c == "/" and expect_term:
            j = i + 1
            in_class = False
            consumed_any = False
            while j < n:
                ch = source[j]
                if ch == "\\" and j + 1 < n:
                    j += 2
                    consumed_any = True
                    continue
                if ch == "[":
                    in_class = True
                elif ch == "]" and in_class:
                    in_class = False
                elif ch == "/" and not in_class:
                    j += 1
                    break
                if ch == "\n":
                    # Unterminated regex on this line; treat as a stray
                    # division operator and stop consuming.
                    j = i + 1
                    break
                consumed_any = True
                j += 1
            # Consume valid regex flags: g, i, m, s, u, y, d.
            while j < n and source[j] in "gimsuy":
                j += 1
            if consumed_any and j > i + 1:
                chunk = source[i:j]
                out.append("".join("\n" if ch == "\n" else " " for ch in chunk))
                expect_term = False
                i = j
                continue
            # Otherwise fall through: this was a stray `/` (division or junk)
        # Identifier or keyword: pass through, then no term expected next.
        if c.isalpha() or c == "_" or c == "$":
            j = i
            while j < n and (source[j].isalnum() or source[j] in "_$"):
                j += 1
            out.append(source[i:j])
            expect_term = False
            i = j
            continue
        # Number: pass through
        if c.isdigit():
            j = i
            while j < n and (source[j].isalnum() or source[j] in "._"):
                j += 1
            out.append(source[i:j])
            expect_term = False
            i = j
            continue
        # Operators / punctuation
        out.append(c)
        expect_term = c in _REGEX_STARTER_CHARS
        i += 1
    return "".join(out)


def derive_downloader_targets(source: str, workflow_targets: set[str]) -> set[str]:
    """Derive the release targets reachable through the managed downloader.

    The downloader deliberately constructs the Linux target from architecture and
    libc, so this is a small structural check of that production authority rather
    than a second hand-written release matrix.  Every workflow target must be
    represented by an explicit downloader branch or by the corresponding
    architecture/libc construction.
    """
    managed: set[str] = set()
    executable_source = _mask_typescript_non_code(source)
    # ``identifier_unsafe_source`` blanks template literal bodies in
    # addition to comments / string literals / regex literals.  The Windows
    # ``constant_return`` check matches ``return WINDOWS_X64_TARGET``; a
    # template literal like `` `return WINDOWS_X64_TARGET` `` must not
    # satisfy that check, so the search runs against the stricter mask.
    identifier_unsafe_source = _mask_typescript_non_code(
        source, mask_template_literal_bodies=True
    )

    # Darwin targets must be admitted from a position-aware check that anchors on
    # a token outside the string literal.  The downloader constructs both
    # darwin targets in a single ternary, ``return arch === 'arm64' ?
    # 'aarch64-apple-darwin' : 'x86_64-apple-darwin';``.  The first identifier
    # in that needle is ``arch`` — an unquoted identifier — so the
    # position-of-identifier check passes when the ternary is in real code
    # and fails when the ternary is in a comment or regex literal.  Commented
    # macOS target branches are therefore rejected while real darwin code is
    # accepted.
    darwin_ternary = (
        "return arch === 'arm64' ? 'aarch64-apple-darwin' : 'x86_64-apple-darwin'"
    )
    if _has_executable_substring(source, executable_source, darwin_ternary):
        managed.add("aarch64-apple-darwin")
        managed.add("x86_64-apple-darwin")
    for constant, target in (
        ("WINDOWS_X64_TARGET", "x86_64-pc-windows-msvc"),
        ("WINDOWS_ARM64_TARGET", "aarch64-pc-windows-msvc"),
    ):
        literal_return = False
        for match in re.finditer(rf"return\s+(['\"]){re.escape(target)}\1", source):
            if executable_source[match.start() : match.start() + len("return")] == "return":
                literal_return = True
                break
        constant_return = (
            re.search(rf"return\s+{constant}\b", identifier_unsafe_source) is not None
        )
        declared_target = False
        for match in re.finditer(
            rf"\b{constant}\s*=\s*(['\"]){re.escape(target)}\1", source
        ):
            if executable_source[match.start() : match.start() + len(constant)] == constant:
                declared_target = True
                break
        if literal_return or (declared_target and constant_return):
            managed.add(target)

    constructs_linux_targets = all(
        _has_executable_substring(source, executable_source, needle)
        for needle in (
            "return `${archPrefix}-unknown-linux-${libc}`",
            "archPrefix = arch === 'arm64' ? 'aarch64' : 'x86_64'",
            "value === 'gnu'",
            "value === 'musl'",
        )
    )
    if constructs_linux_targets:
        managed.update(
            target
            for target in workflow_targets
            if target.endswith("-unknown-linux-gnu")
            or target.endswith("-unknown-linux-musl")
        )

    return managed & workflow_targets


def build_manifest(
    root: Path,
    release: str,
    frozen_product_sha: str,
    prepared_swarm_sha: str | None = None,
    frozen_topology: dict[str, Any] | None = None,
    frozen_topology_digest: str | None = None,
    frozen_topology_path: Path | None = None,
    frozen_root: Path | None = None,
    *,
    schema_version: int = SCHEMA,
    vsix_mapping: dict[str, Any] | None = None,
) -> dict[str, Any]:
    schema_version = topology_schema_version(schema_version)
    if frozen_topology is not None:
        schema_validate(frozen_topology, frozen_root)
    if frozen_topology is not None and prepared_swarm_sha is None:
        raise TopologyError(
            "frozen topology authority is only valid for prepared validation"
        )
    if not re.fullmatch(r"[0-9a-f]{40}", frozen_product_sha):
        raise TopologyError("frozen_product_sha must be a full lowercase commit SHA")
    current_sha = git_head(root)
    if prepared_swarm_sha is None and current_sha != frozen_product_sha:
        raise TopologyError(
            "frozen_product_sha must identify the exact checkout being inventoried"
        )
    if prepared_swarm_sha is not None:
        if not re.fullmatch(r"[0-9a-f]{40}", prepared_swarm_sha):
            raise TopologyError(
                "prepared_swarm_sha must be a full lowercase commit SHA"
            )
        if prepared_swarm_sha == frozen_product_sha:
            raise TopologyError(
                "prepared_swarm_sha must differ from frozen_product_sha for a prepared topology"
            )
        if prepared_swarm_sha != current_sha:
            raise TopologyError(
                "prepared_swarm_sha must identify the exact prepared checkout"
            )
        if (
            frozen_topology is None
            or frozen_topology_digest is None
            or frozen_topology_path is None
            or frozen_root is None
        ):
            raise TopologyError(
                "prepared topology requires explicit frozen topology bytes, digest, and checkout"
            )
    metadata = cargo_metadata(root)
    cargo_manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    workspace_version = (
        cargo_manifest.get("workspace", {}).get("package", {}).get("version")
    )
    if not isinstance(workspace_version, str):
        raise TopologyError("workspace.package.version is missing from Cargo.toml")
    if workspace_version != release:
        raise TopologyError(
            f"workspace version {workspace_version} does not match requested release {release}"
        )
    workflow = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
    targets = derive_targets(workflow, release, root)
    workflow_targets = {entry["target"] for entry in targets}
    downloader_targets = derive_downloader_targets(
        (root / "vscode-extension/src/downloader.ts").read_text(encoding="utf-8"),
        workflow_targets,
    )
    if downloader_targets != workflow_targets:
        raise TopologyError(
            "managed downloader target contract disagrees with release workflow: "
            f"missing={sorted(workflow_targets - downloader_targets)}, "
            f"extra={sorted(downloader_targets - workflow_targets)}"
        )
    package = json.loads(
        (root / "vscode-extension/package.json").read_text(encoding="utf-8")
    )
    if schema_version == 4:
        try:
            mapped = mapped_vsix_identity(vsix_mapping, package, release, prepared_swarm_sha)
        except ValueError as error:
            raise TopologyError(str(error)) from error
    elif vsix_mapping is not None:
        raise TopologyError("VSIX mapping requires opt-in topology v4")
    elif package.get("version") != release:
        raise TopologyError(
            f"VSIX version {package.get('version')} does not match {release}"
        )
    crates = derive_crates(metadata, root)
    workspace_manifests = workspace_member_manifest_paths(metadata, root)
    for entry in crates:
        entry["package_path"] = (
            Path(entry["package_path"]).resolve().relative_to(root.resolve()).as_posix()
        )
    ensure_committed_topology_inputs(
        root, source_paths(crates, workspace_manifests, schema_version)
    )
    manifest = {
        "schema": schema_version,
        "release": release,
        "track": "public-beta",
        "frozen_product_sha": frozen_product_sha,
        "prepared_swarm_sha": prepared_swarm_sha,
        "workspace_version": workspace_version,
        "published_crates": crates,
        "crate_count": len(crates),
        "binary_targets": targets,
        "archive_count": len(targets),
        "vsix": {
            "version": package["version"],
            "asset_name": f"{package['name']}-{package['version']}.vsix",
            "package_path": "vscode-extension",
            "managed_targets": sorted(downloader_targets),
            "bundled_targets": [],
        },
        "primary_channels": PRIMARY_CHANNELS,
        "secondary_channels": {"docker": "required", "homebrew": "deferred"},
        "sources": {
            relative: {"path": relative, "sha256": digest}
            for relative, digest in source_hashes_for_paths(
                root, source_paths(crates, workspace_manifests, schema_version)
            ).items()
        },
    }
    if schema_version == 4:
        manifest["vsix"].update(mapped)
    if schema_version in (2, 3, 4):
        manifest["checksum_assets"] = derive_checksum_assets(workflow, targets)
    if schema_version in (3, 4):
        manifest["subject_projection"] = derive_subject_projection(workflow, root)
    if frozen_topology is not None:
        if frozen_topology_digest is None:
            raise TopologyError("frozen topology digest is missing")
        validate_prepared_projection(
            frozen_topology,
            manifest,
            frozen_topology_digest,
            frozen_topology_path,
            frozen_root,
            root,
        )
    return manifest


def validate_manifest(
    manifest: dict[str, Any],
    root: Path,
    expected_sha: str | None = None,
    expected_prepared_sha: str | None = None,
    frozen_topology: dict[str, Any] | None = None,
    frozen_topology_digest: str | None = None,
    frozen_topology_path: Path | None = None,
    frozen_root: Path | None = None,
    *,
    vsix_mapping: dict[str, Any] | None = None,
) -> None:
    schema_validate(manifest, root)
    if frozen_topology is not None:
        schema_validate(frozen_topology, frozen_root)
    if frozen_topology is not None and expected_prepared_sha is None:
        raise TopologyError(
            "frozen topology authority is only valid for prepared validation"
        )
    schema_version = topology_schema_version(manifest.get("schema"))
    if schema_version == 4:
        if vsix_mapping is None or mapping_from_topology(manifest) != vsix_mapping:
            raise TopologyError("mapped validation requires the exact explicit VSIX mapping")
    elif vsix_mapping is not None:
        raise TopologyError("VSIX mapping requires opt-in topology v4")
    if expected_sha is not None and manifest.get("frozen_product_sha") != expected_sha:
        raise TopologyError(
            "manifest frozen_product_sha differs from the reviewed candidate SHA"
        )
    current_sha = git_head(root)
    if expected_prepared_sha is None and expected_sha is not None and current_sha != expected_sha:
        raise TopologyError(
            "reviewed candidate SHA is not the exact checkout being validated"
        )
    prepared_swarm_sha = manifest.get("prepared_swarm_sha")
    if prepared_swarm_sha is not None:
        if not isinstance(prepared_swarm_sha, str) or not re.fullmatch(
            r"[0-9a-f]{40}", prepared_swarm_sha
        ):
            raise TopologyError(
                "prepared_swarm_sha must be a full lowercase commit SHA"
            )
        if prepared_swarm_sha == manifest.get("frozen_product_sha"):
            raise TopologyError(
                "prepared_swarm_sha must differ from frozen_product_sha"
            )
        if expected_prepared_sha is None:
            raise TopologyError(
                "prepared_swarm_sha requires an explicit prepared validation authority"
            )
        if prepared_swarm_sha != current_sha:
            raise TopologyError(
                "prepared_swarm_sha must identify the exact checkout being validated"
            )
    elif current_sha != manifest.get("frozen_product_sha"):
        raise TopologyError(
            "frozen_product_sha must identify the exact checkout being validated"
        )
    if expected_prepared_sha is not None:
        if prepared_swarm_sha != expected_prepared_sha:
            raise TopologyError(
                "manifest prepared_swarm_sha differs from the reviewed prepared SHA"
            )
        if prepared_swarm_sha == expected_sha:
            raise TopologyError(
                "prepared_swarm_sha must differ from frozen_product_sha"
            )
        if (
            frozen_topology is None
            or frozen_topology_digest is None
            or frozen_topology_path is None
            or frozen_root is None
        ):
            raise TopologyError(
                "prepared validation requires explicit frozen topology bytes, digest, and checkout"
            )
        validate_prepared_projection(
            frozen_topology,
            manifest,
            frozen_topology_digest,
            frozen_topology_path,
            frozen_root,
            root,
        )
    release = manifest.get("release")
    if not isinstance(release, str):
        raise TopologyError("manifest release is missing")
    metadata = cargo_metadata(root)
    expected_crates = derive_crates(metadata, root)
    workspace_manifests = workspace_member_manifest_paths(metadata, root)
    for entry in expected_crates:
        entry["package_path"] = (
            Path(entry["package_path"]).resolve().relative_to(root.resolve()).as_posix()
        )
    crates = manifest.get("published_crates")
    if not isinstance(crates, list) or manifest.get("crate_count") != len(crates):
        raise TopologyError("crate_count must be derived from published_crates")
    ensure_committed_topology_inputs(
        root, source_paths(crates, workspace_manifests, schema_version)
    )
    if crates != expected_crates:
        raise TopologyError("published_crates does not match current Cargo metadata")
    orders = [entry.get("publish_order") for entry in crates]
    if orders != list(range(1, len(crates) + 1)):
        raise TopologyError("publish_order must be a contiguous topological sequence")
    names = {entry.get("name") for entry in crates}
    for entry in crates:
        if not set(entry.get("internal_dependencies", [])).issubset(names):
            raise TopologyError(
                f"crate has an unlisted internal dependency: {entry.get('name')}"
            )
        order = entry["publish_order"]
        dependency_orders = {other["name"]: other["publish_order"] for other in crates}
        if any(
            dependency_orders[name] >= order for name in entry["internal_dependencies"]
        ):
            raise TopologyError(
                f"crate dependencies are not publishable before {entry['name']}"
            )
    targets = manifest.get("binary_targets")
    if not isinstance(targets, list) or manifest.get("archive_count") != len(targets):
        raise TopologyError("archive_count must be derived from binary_targets")
    target_names = [entry.get("target") for entry in targets]
    if len(target_names) != len(set(target_names)):
        raise TopologyError("binary target entries must be unique")
    archive_names = [entry.get("archive_name") for entry in targets]
    if len(archive_names) != len(set(archive_names)):
        raise TopologyError("archive names must be unique")
    workflow = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
    expected_targets = derive_targets(workflow, release, root)
    if targets != expected_targets:
        raise TopologyError("binary_targets does not match the release workflow")
    if schema_version in (2, 3, 4) and manifest.get("checksum_assets") != derive_checksum_assets(
        workflow, expected_targets
    ):
        raise TopologyError("checksum_assets does not match the public archive checksum inventory")
    if schema_version in (3, 4) and manifest.get("subject_projection") != derive_subject_projection(workflow, root):
        raise TopologyError("subject_projection does not match the terminal producer")
    downloader_targets = derive_downloader_targets(
        (root / "vscode-extension/src/downloader.ts").read_text(encoding="utf-8"),
        set(target_names),
    )
    if downloader_targets != set(target_names):
        raise TopologyError(
            "binary_targets does not match the managed downloader target contract"
        )
    package = json.loads(
        (root / "vscode-extension/package.json").read_text(encoding="utf-8")
    )
    if schema_version == 4:
        try:
            expected = mapped_vsix_identity(mapping_from_topology(manifest), package, release, prepared_swarm_sha)
        except ValueError as error:
            raise TopologyError(str(error)) from error
        if any(manifest["vsix"].get(key) != value for key, value in expected.items()):
            raise TopologyError("VSIX mapping or asset differs from prepared manifest")
    elif package.get("version") != release or manifest.get("vsix", {}).get(
        "version"
    ) != package.get("version"):
        raise TopologyError(
            "VSIX version does not match the release or current extension manifest"
        )
    expected_vsix_asset = (expected["asset_name"] if schema_version == 4 else f"{package.get('name')}-{package.get('version')}.vsix")
    if manifest.get("vsix", {}).get("asset_name") != expected_vsix_asset:
        raise TopologyError("VSIX asset name does not match the extension manifest")
    if sorted(manifest.get("vsix", {}).get("managed_targets", [])) != sorted(
        downloader_targets
    ):
        raise TopologyError(
            "VSIX managed targets do not match the release target matrix"
        )
    if manifest.get("primary_channels") != PRIMARY_CHANNELS:
        raise TopologyError("primary channel set is not the accepted v0.18 set")
    if schema_version != 4 and manifest.get("vsix", {}).get("version") != manifest.get("release"):
        raise TopologyError("VSIX version must equal release version")
    sources = manifest.get("sources")
    if not isinstance(sources, dict):
        raise TopologyError("sources must be an object")
    expected_source_paths = set(
        source_paths(expected_crates, workspace_manifests, schema_version)
    )
    manifest_source_paths = set(sources)
    if manifest_source_paths != expected_source_paths:
        raise TopologyError(
            "source hash set does not match the topology source set: "
            f"missing={sorted(expected_source_paths - manifest_source_paths)}, "
            f"extra={sorted(manifest_source_paths - expected_source_paths)}"
        )
    for relative, source in sources.items():
        if not isinstance(source, dict):
            raise TopologyError(f"source hash entry is not an object: {relative}")
        if source.get("path") != relative:
            raise TopologyError(
                f"source path key disagrees with its path field: {relative}"
            )
        path = root / relative
        if not path.is_file() or sha256(path) != source.get("sha256"):
            raise TopologyError(f"source hash is stale: {relative}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--schema-version", type=int, choices=(1, 2, 3, 4), default=SCHEMA,
        help="topology contract to generate or check (default: 1; checksums require 2)",
    )
    parser.add_argument(
        "--release", required=True, help="candidate version, e.g. 0.18.0"
    )
    parser.add_argument("--frozen-product-sha", required=True)
    parser.add_argument("--prepared-swarm-sha")
    parser.add_argument("--vsix-mapping", type=Path, help="explicit prepared RC mapping; topology v4 only")
    parser.add_argument(
        "--frozen-topology",
        type=Path,
        help="exact reviewed frozen topology JSON (required for prepared validation)",
    )
    parser.add_argument(
        "--frozen-topology-sha256",
        help="SHA-256 digest of --frozen-topology (required for prepared validation)",
    )
    parser.add_argument(
        "--frozen-root",
        type=Path,
        help="exact frozen checkout F (required for prepared validation)",
    )
    parser.add_argument(
        "--root",
        type=Path,
        help="checkout to inventory (defaults to the script's repository)",
    )
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--check", action="store_true", help="validate an existing output"
    )
    args = parser.parse_args()
    root = (args.root or Path(__file__).resolve().parents[1]).resolve()
    try:
        vsix_mapping = None
        if args.vsix_mapping:
            try:
                vsix_mapping = load_unique_json(args.vsix_mapping.read_bytes().decode("utf-8"))
            except (UnicodeError, ValueError) as error:
                raise TopologyError(f"invalid VSIX mapping: {error}") from error
        if (args.schema_version == 4) != (vsix_mapping is not None):
            raise TopologyError("topology v4 requires --vsix-mapping; legacy schemas forbid it")
        if args.frozen_topology is None and (
            args.frozen_topology_sha256 is not None or args.frozen_root is not None
        ):
            raise TopologyError(
                "frozen topology auxiliary arguments require --frozen-topology"
            )
        if args.check:
            manifest = load_manifest(args.output)
            schema_validate(manifest, root)
            if topology_schema_version(manifest.get("schema")) != args.schema_version:
                raise TopologyError("manifest schema differs from --schema-version")
            frozen_topology = None
            frozen_digest = None
            if args.frozen_topology is not None:
                frozen_topology, frozen_digest = load_frozen_authority(
                    args.frozen_topology, args.frozen_topology_sha256
                )
                schema_validate(frozen_topology, args.frozen_root or root)
            if args.schema_version == 4 and mapping_from_topology(manifest) != vsix_mapping:
                raise TopologyError("manifest differs from supplied VSIX mapping")
            if manifest.get("release") != args.release:
                raise TopologyError("manifest release differs from --release")
            validate_manifest(
                manifest,
                root,
                args.frozen_product_sha,
                args.prepared_swarm_sha,
                frozen_topology,
                frozen_digest,
                args.frozen_topology,
                args.frozen_root,
                vsix_mapping=vsix_mapping,
            )
        else:
            frozen_topology = None
            frozen_digest = None
            if args.frozen_topology is not None:
                frozen_topology, frozen_digest = load_frozen_authority(
                    args.frozen_topology, args.frozen_topology_sha256
                )
                schema_validate(frozen_topology, args.frozen_root or root)
            manifest = build_manifest(
                root,
                args.release,
                args.frozen_product_sha,
                args.prepared_swarm_sha,
                frozen_topology,
                frozen_digest,
                args.frozen_topology,
                args.frozen_root,
                schema_version=args.schema_version,
                vsix_mapping=vsix_mapping,
            )
            validate_manifest(
                manifest,
                root,
                args.frozen_product_sha,
                args.prepared_swarm_sha,
                frozen_topology,
                frozen_digest,
                args.frozen_topology,
                args.frozen_root,
                vsix_mapping=vsix_mapping,
            )
            args.output.write_text(
                json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
            )
    except (
        OSError,
        json.JSONDecodeError,
        subprocess.CalledProcessError,
        TopologyError,
    ) as error:
        print(f"release-topology: NOT_PROVEN: {error}", file=sys.stderr)
        return 2
    print(f"release-topology: PASS: {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
