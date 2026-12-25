#!/usr/bin/env python3
"""Build release-shaped perl-lsp binaries with exact embedded identity.

This adapter owns one narrow transition:

    validated release-build identity
    -> perllsp + perl-dap build
    -> post-build canonical packet verification

It does not claim that an executable can attest its own final digest. The
receipt records externally measured build-output bytes; archive/install and
publication consumers bind the later packaged bytes independently.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Mapping, Sequence

if __package__:
    from .release_topology_json import load_topology_json, load_unique_json
else:
    from release_topology_json import load_topology_json, load_unique_json

INPUT_SCHEMA = "perl_lsp.release_build_identity.v1"
RECEIPT_SCHEMA = "perl_lsp.release_build_identity_receipt.v1"
PACKET_SCHEMA = "perl_lsp.binary_identity.v1"
ALLOWED_REPOSITORIES = {
    "EffortlessMetrics/perl-lsp",
    "EffortlessMetrics/perl-lsp-swarm",
}
ALLOWED_ARTIFACT_ROLES = {"archive", "managed", "package_install"}
ALLOWED_RUNNERS = {"cargo", "cross"}
# Closed compile-time identity inputs. Cross withholds host env unless these
# names are enrolled in scripts/release/Cross.toml build.env.passthrough.
IDENTITY_ENV_KEYS = (
    "PERL_LSP_BUILD_REVISION",
    "PERL_LSP_SOURCE_TREE_DIGEST",
    "PERL_LSP_TARGET_TRIPLE",
    "PERL_LSP_BUILD_PROFILE",
    "PERL_LSP_CANDIDATE_ID",
    "PERL_LSP_ARTIFACT_ROLE",
)
CROSS_CONFIG_RELATIVE = Path("scripts") / "release" / "Cross.toml"
# Cross derives `ghcr.io/cross-rs/<target>:<tag>` when a target declares no
# image, and that tag is mutable (the crate version for a registry build, the
# rolling `main` tag for a git build). A mutable tag cannot support an exact
# release identity, so every cross target must pin one immutable digest.
CROSS_IMAGE_REGISTRY = "ghcr.io/cross-rs"
CROSS_IMAGE_PIN = re.compile(
    r"^(?P<repository>[a-z0-9]+(?:[._/-][a-z0-9]+)*)"
    r"@sha256:(?P<digest>[0-9a-f]{64})$"
)
HEX40 = re.compile(r"^[0-9a-f]{40}$")
HEX64 = re.compile(r"^[0-9a-f]{64}$")
VERSION = re.compile(
    r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)
TOKEN = re.compile(r"^[0-9A-Za-z][0-9A-Za-z_.:@+-]{0,127}$")
TARGET = re.compile(r"^[0-9A-Za-z][0-9A-Za-z_.-]{2,127}$")
EXPECTED_KEYS = {
    "schema_version",
    "repository",
    "release_version",
    "source_revision",
    "source_tree_digest",
    "target",
    "profile",
    "candidate_identity",
    "artifact_role",
    "product_identity_contract_digest",
    "release_topology_digest",
    "toolchain_digest",
}


class BuildIdentityError(ValueError):
    """A release-build identity or verification invariant was not proven."""


@dataclass(frozen=True)
class ReleaseBuildIdentity:
    schema_version: str
    repository: str
    release_version: str
    source_revision: str
    source_tree_digest: str
    target: str
    profile: str
    candidate_identity: str
    artifact_role: str
    product_identity_contract_digest: str
    release_topology_digest: str
    toolchain_digest: str

    @classmethod
    def from_mapping(cls, value: Mapping[str, Any]) -> "ReleaseBuildIdentity":
        unknown = sorted(set(value) - EXPECTED_KEYS)
        missing = sorted(EXPECTED_KEYS - set(value))
        if unknown:
            raise BuildIdentityError(
                f"unknown release-build identity fields: {unknown}"
            )
        if missing:
            raise BuildIdentityError(
                f"missing release-build identity fields: {missing}"
            )
        if not all(isinstance(value[key], str) for key in EXPECTED_KEYS):
            raise BuildIdentityError(
                "every release-build identity field must be a string"
            )

        identity = cls(**{key: value[key] for key in EXPECTED_KEYS})
        identity.validate()
        return identity

    def validate(self) -> None:
        if self.schema_version != INPUT_SCHEMA:
            raise BuildIdentityError(
                f"unsupported release-build identity schema: {self.schema_version!r}"
            )
        if self.repository not in ALLOWED_REPOSITORIES:
            raise BuildIdentityError(
                f"unsupported repository identity: {self.repository!r}"
            )
        if not VERSION.fullmatch(self.release_version):
            raise BuildIdentityError(
                f"invalid release version: {self.release_version!r}"
            )
        if not HEX40.fullmatch(self.source_revision):
            raise BuildIdentityError(
                "source_revision must be a lowercase 40-hex commit"
            )
        if not HEX64.fullmatch(self.source_tree_digest):
            raise BuildIdentityError(
                "source_tree_digest must be a lowercase SHA-256"
            )
        if not TARGET.fullmatch(self.target) or "-" not in self.target:
            raise BuildIdentityError(f"invalid target triple: {self.target!r}")
        if self.profile != "release":
            raise BuildIdentityError(
                "release-shaped builds require profile='release'"
            )
        if not TOKEN.fullmatch(self.candidate_identity):
            raise BuildIdentityError(
                "invalid or oversized candidate identity: "
                f"{self.candidate_identity!r}"
            )
        if self.artifact_role not in ALLOWED_ARTIFACT_ROLES:
            raise BuildIdentityError(
                f"unsupported release artifact role: {self.artifact_role!r}"
            )
        for field_name in (
            "product_identity_contract_digest",
            "release_topology_digest",
            "toolchain_digest",
        ):
            if not HEX64.fullmatch(getattr(self, field_name)):
                raise BuildIdentityError(
                    f"{field_name} must be a lowercase SHA-256"
                )

    def as_dict(self) -> dict[str, str]:
        return {
            "schema_version": self.schema_version,
            "repository": self.repository,
            "release_version": self.release_version,
            "source_revision": self.source_revision,
            "source_tree_digest": self.source_tree_digest,
            "target": self.target,
            "profile": self.profile,
            "candidate_identity": self.candidate_identity,
            "artifact_role": self.artifact_role,
            "product_identity_contract_digest": (
                self.product_identity_contract_digest
            ),
            "release_topology_digest": self.release_topology_digest,
            "toolchain_digest": self.toolchain_digest,
        }


def canonical_json_bytes(value: Any) -> bytes:
    return (
        json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n"
    ).encode("utf-8")


def sha256_bytes(value: bytes) -> str:
    return hashlib.sha256(value).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def run(
    args: Sequence[str],
    *,
    cwd: Path,
    env: Mapping[str, str] | None = None,
    capture: bool = True,
    timeout: int = 120,
) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        list(args),
        cwd=cwd,
        env=None if env is None else dict(env),
        check=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
        timeout=timeout,
    )


def command_text(result: subprocess.CompletedProcess[bytes], label: str) -> str:
    try:
        text = result.stdout.decode("utf-8", errors="strict")
    except UnicodeDecodeError as error:
        raise BuildIdentityError(f"{label} emitted non-UTF-8 output") from error
    return text.strip()


def require_regular_file(path: Path, label: str) -> Path:
    try:
        resolved = path.resolve(strict=True)
    except OSError as error:
        raise BuildIdentityError(f"{label} is unavailable: {path}") from error
    if not resolved.is_file():
        raise BuildIdentityError(f"{label} is not a regular file: {path}")
    return resolved


def require_within(root: Path, path: Path, label: str) -> Path:
    root_resolved = root.resolve(strict=True)
    resolved = require_regular_file(path, label)
    try:
        resolved.relative_to(root_resolved)
    except ValueError as error:
        raise BuildIdentityError(
            f"{label} escapes the workspace: {path}"
        ) from error
    return resolved


def current_revision(root: Path) -> str:
    value = command_text(
        run(["git", "rev-parse", "HEAD"], cwd=root), "git rev-parse"
    )
    if not HEX40.fullmatch(value):
        raise BuildIdentityError(
            f"git HEAD is not an exact lowercase commit: {value!r}"
        )
    return value


def tracked_tree_is_clean(root: Path) -> None:
    result = run(
        ["git", "status", "--porcelain=v1", "--untracked-files=no"],
        cwd=root,
    )
    if result.stdout:
        raise BuildIdentityError(
            "tracked checkout is dirty; release identity is not exact"
        )


def canonical_tree_digest(root: Path, revision: str) -> str:
    result = run(
        ["git", "ls-tree", "-r", "-z", "--full-tree", revision],
        cwd=root,
    )
    if not result.stdout:
        raise BuildIdentityError("git tree inventory is empty")
    return sha256_bytes(result.stdout)


def cross_config_path(root: Path) -> Path:
    return require_within(
        root, root / CROSS_CONFIG_RELATIVE, "release Cross config"
    )


def load_cross_toml(path: Path) -> dict[str, Any]:
    try:
        value = tomllib.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as error:
        raise BuildIdentityError(
            f"release Cross config is invalid: {path}"
        ) from error
    return value


def cross_passthrough_from_config(value: Mapping[str, Any]) -> list[str]:
    build = value.get("build")
    if not isinstance(build, dict):
        raise BuildIdentityError(
            "release Cross config requires a [build] table"
        )
    env = build.get("env")
    if not isinstance(env, dict):
        raise BuildIdentityError(
            "release Cross config requires a [build.env] table"
        )
    passthrough = env.get("passthrough")
    if not isinstance(passthrough, list) or not all(
        isinstance(item, str) for item in passthrough
    ):
        raise BuildIdentityError(
            "release Cross config build.env.passthrough must be a string list"
        )
    return list(passthrough)


def cross_image_from_config(value: Mapping[str, Any], target: str) -> str:
    targets = value.get("target")
    row = targets.get(target) if isinstance(targets, dict) else None
    if not isinstance(row, dict):
        raise BuildIdentityError(
            "release Cross config does not pin a container image for cross "
            f"target: {target}"
        )
    image = row.get("image")
    if not isinstance(image, str):
        raise BuildIdentityError(
            f"release Cross config target.{target}.image must be a string"
        )
    return image


def load_cross_passthrough(path: Path) -> list[str]:
    return cross_passthrough_from_config(load_cross_toml(path))


def load_cross_image(path: Path, target: str) -> str:
    """Return the reviewed container image pinned for one cross target."""
    return cross_image_from_config(load_cross_toml(path), target)


def validate_cross_image(image: str, target: str) -> str:
    """Prove one cross target selects an immutable, target-matched image."""
    match = CROSS_IMAGE_PIN.fullmatch(image)
    if match is None:
        raise BuildIdentityError(
            f"cross target {target} must pin an immutable "
            "'<repository>@sha256:<64-hex>' image; a mutable tag cannot bind "
            f"the container toolchain: {image!r}"
        )
    expected = f"{CROSS_IMAGE_REGISTRY}/{target}"
    repository = match.group("repository")
    if repository != expected:
        raise BuildIdentityError(
            f"cross target {target} pins another target's image repository: "
            f"expected={expected!r}, observed={repository!r}"
        )
    return image


def validate_identity_passthrough(passthrough: Sequence[str]) -> None:
    expected = list(IDENTITY_ENV_KEYS)
    if passthrough == expected:
        return
    missing = [key for key in expected if key not in passthrough]
    extra = [key for key in passthrough if key not in expected]
    details: list[str] = []
    if missing:
        details.append(f"missing={missing}")
    if extra:
        details.append(f"extra={extra}")
    if not details:
        details.append("order differs from IDENTITY_ENV_KEYS")
    raise BuildIdentityError(
        "release Cross config must enroll exact identity passthrough: "
        + "; ".join(details)
    )


def validate_cross_config(path: Path, target: str) -> str:
    """Prove the closed identity env enrollment and image pin are exact."""
    value = load_cross_toml(path)
    validate_identity_passthrough(cross_passthrough_from_config(value))
    return validate_cross_image(cross_image_from_config(value, target), target)


def reviewed_cross_pin(root: Path, target: str) -> tuple[Path, str]:
    """Return the reviewed Cross.toml path and its validated image pin."""
    config = cross_config_path(root)
    return config, validate_cross_config(config, target)


# The one cross variable this adapter sets itself. `prepare` writes it to
# GITHUB_ENV so the workflow's own build step and the later `verify` see the
# reviewed config; both overwrite whatever was ambient, so it stays allowed.
CROSS_AMBIENT_ALLOWED = frozenset({"CROSS_CONFIG"})
# Cross also reads a few container controls that carry no CROSS_ prefix.
CROSS_AMBIENT_EXTRA = ("DOCKER_OPTS", "QEMU_STRACE")
# Named container-selecting config keys, kept as error-message and regression
# subjects. Not the enforcement boundary, so this never has to stay exhaustive.
CROSS_CONTAINER_KEYS = (
    "IMAGE",
    "DOCKERFILE",
    "DOCKERFILE_CONTEXT",
    "DOCKERFILE_BUILD_ARGS",
    "PRE_BUILD",
)


def cross_ambient_overrides(
    target: str, env: Mapping[str, str] | None = None
) -> list[str]:
    """Return ambient cross configuration that would apply to this build.

    Cross takes configuration from the environment through two mechanisms,
    and both can change what actually compiles:

    1. the `Config`/`Environment` layer, spelled `CROSS_TARGET_<TARGET>_<KEY>`
       and `CROSS_BUILD_<KEY>`, which is resolved BEFORE `Cross.toml` (0.2.5
       `src/config.rs::string_from_config` returns the env value and never
       consults the TOML). `IMAGE` replaces the pin; `DOCKERFILE` (with
       `DOCKERFILE_CONTEXT` / `DOCKERFILE_BUILD_ARGS`) builds a local image
       instead; `PRE_BUILD` derives a new image `FROM` the pin and runs
       arbitrary script content in it.
    2. direct `env::var` reads in the docker layer, which no prefix covers —
       `CROSS_CONTAINER_OPTS` and `DOCKER_OPTS` append raw options to the
       container invocation, `CROSS_CONTAINER_ENGINE` picks a different
       engine, `CROSS_REMOTE*` runs the build on another machine's engine,
       and `CROSS_CONTAINER_UID`/`GID`/`USER_NAMESPACE` change who it runs as.

    Four bypasses were found by enumerating individual names, so the boundary
    is derived from cross's whole surface instead: every `CROSS_*` variable is
    refused unless explicitly allowed, plus the non-prefixed container
    controls. A variable cross adds later is refused by default rather than
    silently producing a digest that describes a container the build did not
    run in.

    An override naming a *different* target cannot affect this build and is
    left alone, so one matrix job does not fail on a sibling's configuration.
    """
    source = os.environ if env is None else env
    slug = target.upper().replace("-", "_")
    mine = f"CROSS_TARGET_{slug}_"
    present: list[str] = []
    for name in source:
        # Presence, not truthiness: cross reads an empty value as a selection.
        if name in CROSS_AMBIENT_EXTRA:
            present.append(name)
            continue
        if not name.startswith("CROSS_") or name in CROSS_AMBIENT_ALLOWED:
            continue
        if name.startswith("CROSS_TARGET_") and not name.startswith(mine):
            continue  # another matrix target's configuration
        present.append(name)
    return sorted(present)


def reject_cross_ambient_overrides(
    target: str, env: Mapping[str, str] | None = None
) -> None:
    """Fail closed when ambient cross configuration could bypass the pin."""
    present = cross_ambient_overrides(target, env)
    if present:
        raise BuildIdentityError(
            "ambient cross configuration would apply to this build without "
            f"changing toolchain_digest, so the container running the "
            f"compiler for {target} could differ from the reviewed pin: "
            f"{present}"
        )


def toolchain_digest(
    root: Path,
    runner: str,
    target: str,
    env: Mapping[str, str] | None = None,
) -> str:
    rustc = run(["rustc", "--version", "--verbose"], cwd=root).stdout
    runner_version = run([runner, "--version"], cwd=root).stdout
    payload = b"rustc\0" + rustc + b"\0runner\0" + runner_version
    if runner == "cross":
        reject_cross_ambient_overrides(target, env)
        config, image = reviewed_cross_pin(root, target)
        # Bind the pinned image structurally, not only through config bytes:
        # the digest must move when the selected container moves, and must not
        # depend on unrelated edits elsewhere in the reviewed config being the
        # only thing that carries it.
        payload += (
            b"\0cross_config\0"
            + config.read_bytes()
            + b"\0cross_image\0"
            + image.encode("utf-8")
        )
    return sha256_bytes(payload)


def load_json_object(path: Path, label: str) -> dict[str, Any]:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise BuildIdentityError(
            f"{label} is not valid UTF-8 JSON: {path}"
        ) from error
    if not isinstance(value, dict):
        raise BuildIdentityError(f"{label} must be a JSON object")
    return value


def validate_product_contract(path: Path, repository: str) -> str:
    try:
        raw = path.read_bytes()
        value = tomllib.loads(raw.decode("utf-8"))
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as error:
        raise BuildIdentityError(
            f"product identity contract is invalid: {path}"
        ) from error
    if value.get("schema_version") != 1:
        raise BuildIdentityError(
            "product identity contract schema_version must be 1"
        )
    product = value.get("product")
    if not isinstance(product, dict):
        raise BuildIdentityError(
            "product identity contract has no [product] table"
        )
    if product.get("name") != "perl-lsp":
        raise BuildIdentityError(
            "product identity contract names another product"
        )
    repositories = {
        product.get("public_repository"),
        product.get("development_repository"),
    }
    if repository not in repositories:
        raise BuildIdentityError(
            "release-build repository is not authorized by product identity "
            "contract"
        )
    return sha256_bytes(raw)


def validate_topology(
    topology: Mapping[str, Any],
    *,
    release_version: str,
    source_revision: str,
    target: str,
    allow_mapped_rc: bool = False,
) -> None:
    version = topology.get("schema")
    if type(version) not in (int, float) or version not in ((1, 2, 4) if allow_mapped_rc else (1, 2)):
        allowed = "1 or 2 or 4" if allow_mapped_rc else "1 or 2"
        raise BuildIdentityError(f"release topology schema must be {allowed}")
    if version == 4:
        if __package__:
            from .release_vsix_mapping import mapped_vsix_identity, mapping_from_topology
            from .generate_release_topology import schema_validate, TopologyError
        else:
            from release_vsix_mapping import mapped_vsix_identity, mapping_from_topology
            from generate_release_topology import schema_validate, TopologyError
        try:
            schema_validate(dict(topology), Path(__file__).resolve().parents[1])
            if topology.get("prepared_swarm_sha") == topology.get("frozen_product_sha"):
                raise ValueError("mapped topology requires a distinct prepared source")
            expected = mapped_vsix_identity(mapping_from_topology(dict(topology)), topology.get("vsix", {}), release_version, source_revision)
        except (ValueError, TopologyError) as error:
            raise BuildIdentityError(str(error)) from error
        if any(topology["vsix"].get(key) != value for key, value in expected.items()):
            raise BuildIdentityError("mapped topology VSIX identity is inconsistent")
    if topology.get("release") != release_version:
        raise BuildIdentityError(
            "release topology version differs from build identity"
        )
    frozen = topology.get("frozen_product_sha")
    prepared = topology.get("prepared_swarm_sha")
    applicable = prepared if prepared is not None else frozen
    if applicable != source_revision:
        raise BuildIdentityError(
            "release topology does not identify the exact build source revision"
        )
    targets = topology.get("binary_targets")
    if not isinstance(targets, list):
        raise BuildIdentityError(
            "release topology has no binary target inventory"
        )
    rows = [
        row
        for row in targets
        if isinstance(row, dict) and row.get("target") == target
    ]
    if len(rows) != 1:
        raise BuildIdentityError(
            f"release target must occur exactly once in topology: {target}"
        )
    required = rows[0].get("required_members")
    if not isinstance(required, list):
        raise BuildIdentityError(
            "release topology target has no required member list"
        )
    suffix = ".exe" if "windows" in target else ""
    for member in (f"perllsp{suffix}", f"perl-dap{suffix}"):
        if member not in required:
            raise BuildIdentityError(
                "release topology target does not ship required binary: "
                f"{member}"
            )


def mapped_preparation_requested(args: argparse.Namespace) -> bool:
    inputs = (
        args.vsix_mapping, args.frozen_root,
        args.frozen_topology, args.frozen_topology_sha256,
    )
    if all(value is None for value in inputs):
        return False
    if any(value is None for value in inputs):
        raise BuildIdentityError(
            "mapped preparation requires --vsix-mapping, --frozen-root, "
            "--frozen-topology and --frozen-topology-sha256 together"
        )
    if args.github_env is not None:
        raise BuildIdentityError("offline mapped preparation forbids --github-env")
    return True


def validate_mapped_inputs(
    args: argparse.Namespace, root: Path, topology: dict[str, Any]
) -> dict[Path, str]:
    """Check the independent mapping and both trusted checkouts before building."""
    if __package__:
        from .generate_release_topology import validate_manifest
    else:
        from generate_release_topology import validate_manifest

    if args.candidate_identity != topology["vsix"]["candidate_id"]:
        raise BuildIdentityError("candidate identity differs from mapped topology")
    frozen_root = args.frozen_root.resolve(strict=True)
    tracked_tree_is_clean(frozen_root)
    frozen_path = require_regular_file(args.frozen_topology, "frozen topology")
    mapping_path = require_regular_file(args.vsix_mapping, "VSIX mapping")
    frozen_raw = frozen_path.read_bytes()
    mapping_raw = mapping_path.read_bytes()
    if sha256_bytes(frozen_raw) != args.frozen_topology_sha256:
        raise BuildIdentityError("frozen topology digest differs from --frozen-topology-sha256")
    try:
        # The paired validator also reopens the v3 bytes with the exact schema
        # loader. Reject ambiguous fields here without altering legacy readers.
        frozen = load_unique_json(frozen_raw.decode("utf-8"))
        mapping = load_unique_json(mapping_raw.decode("utf-8"))
        if not isinstance(frozen, dict) or not isinstance(mapping, dict):
            raise ValueError("frozen topology and VSIX mapping must be JSON objects")
        validate_manifest(
            topology, root,
            expected_sha=current_revision(frozen_root),
            expected_prepared_sha=args.source_revision,
            frozen_topology=frozen,
            frozen_topology_digest=args.frozen_topology_sha256,
            frozen_topology_path=frozen_path,
            frozen_root=frozen_root,
            vsix_mapping=mapping,
        )
    except ValueError as error:
        raise BuildIdentityError(f"invalid mapped build inputs: {error}") from error
    inputs = {frozen_path: args.frozen_topology_sha256, mapping_path: sha256_bytes(mapping_raw)}
    # The transition compares both copies of each schema and the mapping
    # helper, even though only one side inventories each of those paths.
    # Each checkout's own hashes take precedence for versioned inputs.
    for checkout, inventory in (
        (frozen_root, topology["sources"] | frozen["sources"]),
        (root, frozen["sources"] | topology["sources"]),
    ):
        for name, source in inventory.items():
            inputs[checkout / name] = source["sha256"]
    return inputs


def prepare_identity(args: argparse.Namespace) -> ReleaseBuildIdentity:
    mapped = mapped_preparation_requested(args)
    root = args.workspace_root.resolve(strict=True)
    product_path = require_within(
        root, args.product_identity, "product identity contract"
    )
    topology_path = require_within(
        root, args.release_topology, "release topology"
    )
    tracked_tree_is_clean(root)

    observed_revision = current_revision(root)
    if observed_revision != args.source_revision:
        raise BuildIdentityError(
            "declared source revision differs from the exact checkout"
        )
    tree_digest = canonical_tree_digest(root, observed_revision)
    try:
        raw = topology_path.read_bytes()
        topology = load_topology_json(
            raw.decode("utf-8"), supported_versions=(4,) if mapped else (1, 2)
        )
    except (OSError, ValueError) as error:
        raise BuildIdentityError(f"release topology schema or JSON is invalid: {error}") from error
    validate_topology(
        topology,
        release_version=args.release_version,
        source_revision=observed_revision,
        target=args.target,
        allow_mapped_rc=mapped,
    )
    product_digest = validate_product_contract(product_path, args.repository)
    topology_digest = sha256_bytes(raw)
    inputs = validate_mapped_inputs(args, root, topology) if mapped else {}
    runner = args.runner
    if runner not in ALLOWED_RUNNERS:
        raise BuildIdentityError(f"unsupported build runner: {runner!r}")
    if mapped and runner == "cross":
        config = cross_config_path(root)
        inputs[config] = sha256_file(config)

    identity = ReleaseBuildIdentity(
        schema_version=INPUT_SCHEMA,
        repository=args.repository,
        release_version=args.release_version,
        source_revision=observed_revision,
        source_tree_digest=tree_digest,
        target=args.target,
        profile="release",
        candidate_identity=args.candidate_identity,
        artifact_role=args.artifact_role,
        product_identity_contract_digest=product_digest,
        release_topology_digest=topology_digest,
        toolchain_digest=toolchain_digest(root, runner, args.target),
    )
    identity.validate()
    if mapped:
        inputs.update({product_path: product_digest, topology_path: topology_digest})
        output_exists = args.output.exists()
        for path, digest in inputs.items():
            if output_exists and path.samefile(args.output):
                raise BuildIdentityError(f"output would overwrite a mapped input: {path}")
            if sha256_file(path) != digest:
                raise BuildIdentityError(f"mapped input changed during preparation: {path}")
    write_atomic(args.output, canonical_json_bytes(identity.as_dict()))
    if args.github_env is not None:
        append_github_env(
            args.github_env, identity, runner=runner, root=root
        )
    return identity


def load_identity(path: Path) -> ReleaseBuildIdentity:
    return ReleaseBuildIdentity.from_mapping(
        load_json_object(path, "release-build identity")
    )


def verify_checkout(root: Path, identity: ReleaseBuildIdentity) -> None:
    tracked_tree_is_clean(root)
    if current_revision(root) != identity.source_revision:
        raise BuildIdentityError(
            "release-build identity is stale for this checkout"
        )
    if (
        canonical_tree_digest(root, identity.source_revision)
        != identity.source_tree_digest
    ):
        raise BuildIdentityError(
            "release-build source-tree digest is stale"
        )


def identity_environment(identity: ReleaseBuildIdentity) -> dict[str, str]:
    values = {
        "PERL_LSP_BUILD_REVISION": identity.source_revision,
        "PERL_LSP_SOURCE_TREE_DIGEST": identity.source_tree_digest,
        "PERL_LSP_TARGET_TRIPLE": identity.target,
        "PERL_LSP_BUILD_PROFILE": identity.profile,
        "PERL_LSP_CANDIDATE_ID": identity.candidate_identity,
        "PERL_LSP_ARTIFACT_ROLE": identity.artifact_role,
    }
    if tuple(values) != IDENTITY_ENV_KEYS:
        raise BuildIdentityError(
            "identity environment keys drifted from IDENTITY_ENV_KEYS"
        )
    return values


def build_environment(
    identity: ReleaseBuildIdentity,
    *,
    root: Path | None = None,
    runner: str | None = None,
) -> dict[str, str]:
    env = dict(os.environ)
    env.update(identity_environment(identity))
    if runner == "cross":
        if root is None:
            raise BuildIdentityError(
                "cross builds require workspace root for CROSS_CONFIG"
            )
        reject_cross_ambient_overrides(identity.target, env)
        config = reviewed_cross_pin(root, identity.target)[0]
        env["CROSS_CONFIG"] = str(config)
        # Defence in depth for the subprocesses this adapter spawns. The
        # workflow's own `$BUILD_CMD build` step does not pass through here,
        # so `prepare` failing closed above is what protects that one.
        for name in cross_ambient_overrides(identity.target, env):
            env.pop(name, None)
    return env


def append_github_env(
    path: Path,
    identity: ReleaseBuildIdentity,
    *,
    runner: str | None = None,
    root: Path | None = None,
) -> None:
    """Append validated single-line build inputs for later workflow steps."""
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8", newline="\n") as handle:
        for key, value in identity_environment(identity).items():
            handle.write(f"{key}={value}\n")
        if runner == "cross":
            if root is None:
                raise BuildIdentityError(
                    "cross builds require workspace root for CROSS_CONFIG"
                )
            config = reviewed_cross_pin(root, identity.target)[0]
            handle.write(f"CROSS_CONFIG={config}\n")


def binary_path(root: Path, identity: ReleaseBuildIdentity, executable: str) -> Path:
    suffix = ".exe" if "windows" in identity.target else ""
    return root / "target" / identity.target / identity.profile / f"{executable}{suffix}"


def build_command(
    runner: str,
    identity: ReleaseBuildIdentity,
    package: str,
    binary: str,
) -> list[str]:
    return [
        runner,
        "build",
        "--locked",
        "--release",
        "--target",
        identity.target,
        "-p",
        package,
        "--bin",
        binary,
    ]


def identity_command(
    runner: str,
    identity: ReleaseBuildIdentity,
    package: str,
    binary: str,
    path: Path,
) -> list[str]:
    if runner == "cross":
        return [
            runner,
            "run",
            "--locked",
            "--release",
            "--target",
            identity.target,
            "-p",
            package,
            "--bin",
            binary,
            "--",
            "--identity-json",
        ]
    return [str(path), "--identity-json"]


def parse_packet(raw: bytes, label: str) -> dict[str, Any]:
    if len(raw) > 256 * 1024:
        raise BuildIdentityError(f"{label} identity output exceeds 256 KiB")
    try:
        value = json.loads(raw.decode("utf-8", errors="strict"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise BuildIdentityError(f"{label} emitted invalid identity JSON") from error
    if not isinstance(value, dict):
        raise BuildIdentityError(f"{label} identity packet must be an object")
    return value


def expect_object(
    parent: Mapping[str, Any], key: str, label: str
) -> Mapping[str, Any]:
    value = parent.get(key)
    if not isinstance(value, dict):
        raise BuildIdentityError(f"{label}.{key} must be an object")
    return value


def validate_packet(
    packet: Mapping[str, Any],
    *,
    identity: ReleaseBuildIdentity,
    executable: str,
    package: str,
    role: str,
) -> None:
    allowed = {
        "schema_version",
        "product",
        "binary",
        "build",
        "artifact",
        "compatibility",
        "limitations",
    }
    unknown = sorted(set(packet) - allowed)
    if unknown:
        raise BuildIdentityError(
            f"{executable} packet contains unknown v1 fields: {unknown}"
        )
    if packet.get("schema_version") != PACKET_SCHEMA:
        raise BuildIdentityError(
            f"{executable} emitted an incompatible packet schema"
        )

    product = expect_object(packet, "product", executable)
    if product != {
        "name": "perl-lsp",
        "public_repository": "EffortlessMetrics/perl-lsp",
        "development_repository": "EffortlessMetrics/perl-lsp-swarm",
    }:
        raise BuildIdentityError(
            f"{executable} product identity disagrees with authority"
        )

    binary = expect_object(packet, "binary", executable)
    expected_binary = {
        "executable": executable,
        "cargo_package": package,
        "role": role,
        "version": identity.release_version,
    }
    if binary != expected_binary:
        raise BuildIdentityError(
            f"{executable} binary identity mismatch: "
            f"expected={expected_binary}, observed={binary}"
        )

    build = expect_object(packet, "build", executable)
    expected_build = {
        "source_revision": identity.source_revision,
        "source_tree_digest": identity.source_tree_digest,
        "target": identity.target,
        "profile": identity.profile,
        "identity_state": "exact",
    }
    if build != expected_build:
        raise BuildIdentityError(
            f"{executable} build identity mismatch: "
            f"expected={expected_build}, observed={build}"
        )

    artifact = expect_object(packet, "artifact", executable)
    if artifact.get("role") != identity.artifact_role:
        raise BuildIdentityError(
            f"{executable} artifact role mismatch"
        )
    if artifact.get("candidate_identity") != identity.candidate_identity:
        raise BuildIdentityError(
            f"{executable} candidate identity mismatch"
        )
    if artifact.get("digest") is not None:
        raise BuildIdentityError(
            f"{executable} must not self-attest its final executable digest"
        )
    if set(artifact) - {"role", "digest", "candidate_identity"}:
        raise BuildIdentityError(
            f"{executable} artifact packet contains unknown fields"
        )

    compatibility = expect_object(packet, "compatibility", executable)
    if compatibility != {
        "expected_product_identity_version": 1,
        "dap_posture": "preview",
    }:
        raise BuildIdentityError(
            f"{executable} compatibility identity mismatch"
        )

    limitations = packet.get("limitations")
    if limitations != ["artifact_digest_not_externally_bound"]:
        raise BuildIdentityError(
            f"{executable} exact release packet retained limitations: "
            f"{limitations}"
        )


def execute_identity(
    root: Path,
    *,
    runner: str,
    identity: ReleaseBuildIdentity,
    package: str,
    binary: str,
    role: str,
    env: Mapping[str, str],
) -> dict[str, Any]:
    path = binary_path(root, identity, binary)
    path = require_within(root, path, f"{binary} build output")
    digest_before = sha256_file(path)
    result = run(
        identity_command(runner, identity, package, binary, path),
        cwd=root,
        env=env,
        timeout=120,
    )
    if result.stderr and len(result.stderr) > 256 * 1024:
        raise BuildIdentityError(
            f"{binary} identity stderr exceeds 256 KiB"
        )
    packet = parse_packet(result.stdout, binary)
    digest_after = sha256_file(path)
    if digest_before != digest_after:
        raise BuildIdentityError(
            f"{binary} changed while its identity was observed"
        )
    validate_packet(
        packet,
        identity=identity,
        executable=binary,
        package=package,
        role=role,
    )
    return {
        "role": role,
        "executable": binary,
        "path_role": path.relative_to(root).as_posix(),
        "file_sha256": digest_after,
        "packet_sha256": sha256_bytes(canonical_json_bytes(packet)),
        "packet": packet,
    }


def verify_binaries(
    args: argparse.Namespace,
    *,
    build_execution: str,
) -> dict[str, Any]:
    root = args.workspace_root.resolve(strict=True)
    input_path = require_within(
        root, args.input, "release-build identity"
    )
    identity = load_identity(input_path)
    verify_checkout(root, identity)
    if args.runner not in ALLOWED_RUNNERS:
        raise BuildIdentityError(f"unsupported build runner: {args.runner!r}")
    if (
        toolchain_digest(root, args.runner, identity.target)
        != identity.toolchain_digest
    ):
        raise BuildIdentityError(
            "toolchain identity changed after build input generation"
        )

    env = build_environment(identity, root=root, runner=args.runner)
    commands = [
        build_command(args.runner, identity, "perllsp", "perllsp"),
        build_command(args.runner, identity, "perl-dap", "perl-dap"),
    ]
    binaries = [
        execute_identity(
            root,
            runner=args.runner,
            identity=identity,
            package="perllsp",
            binary="perllsp",
            role="server",
            env=env,
        ),
        execute_identity(
            root,
            runner=args.runner,
            identity=identity,
            package="perl-dap",
            binary="perl-dap",
            role="dap",
            env=env,
        ),
    ]
    receipt = {
        "schema_version": RECEIPT_SCHEMA,
        "status": "pass",
        "input_sha256": sha256_bytes(
            canonical_json_bytes(identity.as_dict())
        ),
        "input": identity.as_dict(),
        "runner": args.runner,
        "build_execution": build_execution,
        "build_commands": commands,
        "binaries": binaries,
        "claim_boundary": (
            "Embedded source/candidate identity and observed build-output "
            "bytes; packaged artifact identity remains externally bound "
            "after packaging."
        ),
    }
    write_atomic(args.receipt, canonical_json_bytes(receipt))
    return receipt


def build_and_verify(args: argparse.Namespace) -> dict[str, Any]:
    root = args.workspace_root.resolve(strict=True)
    input_path = require_within(
        root, args.input, "release-build identity"
    )
    identity = load_identity(input_path)
    verify_checkout(root, identity)
    if args.runner not in ALLOWED_RUNNERS:
        raise BuildIdentityError(f"unsupported build runner: {args.runner!r}")
    if (
        toolchain_digest(root, args.runner, identity.target)
        != identity.toolchain_digest
    ):
        raise BuildIdentityError(
            "toolchain identity changed after build input generation"
        )
    env = build_environment(identity, root=root, runner=args.runner)
    for package, binary in (
        ("perllsp", "perllsp"),
        ("perl-dap", "perl-dap"),
    ):
        run(
            build_command(args.runner, identity, package, binary),
            cwd=root,
            env=env,
            capture=False,
            timeout=1800,
        )
    return verify_binaries(args, build_execution="adapter")


def write_atomic(path: Path, content: bytes) -> None:
    parent = path.parent
    parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(
        dir=parent,
        prefix=f".{path.name}.",
        delete=False,
    ) as handle:
        temporary = Path(handle.name)
        handle.write(content)
        handle.flush()
        os.fsync(handle.fileno())
    try:
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def parser() -> argparse.ArgumentParser:
    result = argparse.ArgumentParser(description=__doc__)
    subparsers = result.add_subparsers(dest="command", required=True)

    prepare = subparsers.add_parser(
        "prepare", help="create an exact release-build identity"
    )
    prepare.add_argument(
        "--workspace-root", type=Path, default=Path(".")
    )
    prepare.add_argument("--repository", required=True)
    prepare.add_argument("--release-version", required=True)
    prepare.add_argument("--source-revision", required=True)
    prepare.add_argument("--target", required=True)
    prepare.add_argument("--candidate-identity", required=True)
    prepare.add_argument(
        "--artifact-role",
        required=True,
        choices=sorted(ALLOWED_ARTIFACT_ROLES),
    )
    prepare.add_argument(
        "--release-topology", type=Path, required=True
    )
    mapped = prepare.add_argument_group(
        "offline mapped RC preparation",
        "Supply all four inputs for prepared topology v4. Use trusted checkouts "
        "only: validation runs Cargo metadata and the checkout's publish graph helper. "
        "This mode cannot write --github-env.",
    )
    mapped.add_argument("--vsix-mapping", type=Path, help="explicit RC extension mapping")
    mapped.add_argument("--frozen-root", type=Path, help="exact frozen checkout")
    mapped.add_argument("--frozen-topology", type=Path, help="reviewed frozen v3 JSON")
    mapped.add_argument("--frozen-topology-sha256", help="SHA-256 of the frozen JSON bytes")
    prepare.add_argument(
        "--product-identity", type=Path, required=True
    )
    prepare.add_argument(
        "--runner", required=True, choices=sorted(ALLOWED_RUNNERS)
    )
    prepare.add_argument("--output", type=Path, required=True)
    prepare.add_argument(
        "--github-env",
        type=Path,
        help="append validated build inputs for later GitHub Actions steps",
    )

    build = subparsers.add_parser(
        "build", help="build and verify both product binaries"
    )
    build.add_argument(
        "--workspace-root", type=Path, default=Path(".")
    )
    build.add_argument("--input", type=Path, required=True)
    build.add_argument(
        "--runner", required=True, choices=sorted(ALLOWED_RUNNERS)
    )
    build.add_argument("--receipt", type=Path, required=True)

    verify = subparsers.add_parser(
        "verify", help="verify binaries built by the release workflow"
    )
    verify.add_argument(
        "--workspace-root", type=Path, default=Path(".")
    )
    verify.add_argument("--input", type=Path, required=True)
    verify.add_argument(
        "--runner", required=True, choices=sorted(ALLOWED_RUNNERS)
    )
    verify.add_argument("--receipt", type=Path, required=True)
    return result


def main(argv: Sequence[str] | None = None) -> int:
    args = parser().parse_args(argv)
    try:
        if args.command == "prepare":
            identity = prepare_identity(args)
            print(
                "release-build-identity: PASS: "
                f"{args.output} "
                f"({identity.source_revision}/{identity.target})"
            )
        elif args.command == "build":
            receipt = build_and_verify(args)
            print(
                "release-build-identity: PASS: "
                f"{args.receipt} ({len(receipt['binaries'])} binaries)"
            )
        else:
            receipt = verify_binaries(
                args, build_execution="external_release_workflow"
            )
            print(
                "release-build-identity: PASS: "
                f"{args.receipt} ({len(receipt['binaries'])} binaries)"
            )
    except (
        BuildIdentityError,
        OSError,
        subprocess.CalledProcessError,
        subprocess.TimeoutExpired,
    ) as error:
        print(
            f"release-build-identity: NOT_PROVEN: {error}",
            file=sys.stderr,
        )
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
