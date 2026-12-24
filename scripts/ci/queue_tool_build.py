"""Build just the event observers from a trusted source and lock file.

Callers project the original xtask sources into a fresh runner directory outside
the workspace. Cargo may prune unused packages, never introduce a new source,
checksum or version. No Rust product, workspace cache or generated verdict is
shared with qualification.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tomllib


def versions(lock: Path) -> set[tuple]:
    packages = tomllib.loads(lock.read_text(encoding="utf-8"))["package"]
    return {(p["name"], p["version"], p.get("source"), p.get("checksum")) for p in packages}


def build_tools(base: Path, work: Path, *, dependencies, binaries: dict[str, str]) -> Path:
    """Build projected sources in work/src against a subset of base/Cargo.lock."""
    original = versions(base / "Cargo.lock")
    manifest = [
        "[workspace]", "[package]", 'name = "queue-policy"', 'version = "0.0.0"',
        'edition = "2024"', "publish = false", "autobins = false", "[lib]", 'name = "xtask"',
    ]
    for name, source in binaries.items():
        manifest.extend(["[[bin]]", f"name = {json.dumps(name)}", f"path = {json.dumps(source)}"])
    manifest.append("[dependencies]")
    for name in dependencies:
        version, = [v for n, v, _, _ in original if n == name]
        features = ["derive"] if name in ("serde", "clap") else []
        manifest.append(f'{name} = {{ version = "={version}", features = {json.dumps(features)} }}')
    (work / "Cargo.toml").write_text("\n".join(manifest) + "\n", encoding="utf-8")
    (work / "Cargo.lock").write_bytes((base / "Cargo.lock").read_bytes())
    toolchain = tomllib.loads((base / "rust-toolchain.toml").read_text(encoding="utf-8"))
    pin = toolchain["toolchain"]["channel"]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", pin):
        raise ValueError("event tools require an exact stable toolchain pin")
    env = {k: v for k, v in os.environ.items() if k not in (
        "GH_TOKEN", "GITHUB_TOKEN", "CARGO_BUILD_BUILD_DIR", "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_TARGET", "RUSTUP_TOOLCHAIN",
        "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER")}
    subprocess.run(["rustup", "toolchain", "install", pin, "--profile", "minimal", "--no-self-update"],
                   cwd=work, env=env, check=True, stdout=subprocess.DEVNULL)
    cargo = ["cargo", f"+{pin}"]
    subprocess.run([*cargo, "metadata", "--format-version=1"], cwd=work, env=env,
                   stdout=subprocess.DEVNULL, check=True)
    extra = versions(work / "Cargo.lock") - original
    if extra != {("queue-policy", "0.0.0", None, None)}:
        raise ValueError(f"untrusted dependency in tool projection: {extra}")
    subprocess.run([*cargo, "build", "--locked", "--bins", "--quiet"],
                   cwd=work, env=env, check=True)
    return work / "target/debug"


def main() -> None:
    parser = argparse.ArgumentParser(description="Build the exact push-event observer")
    parser.add_argument("--bin", choices=["main-history-event"], required=True)
    parser.add_argument("--work", type=Path, required=True)
    args = parser.parse_args()
    base = Path.cwd()
    src = args.work / "src"
    src.mkdir(parents=True)
    modules = ("git_environment", "git_ancestry", "main_history_event")
    for module in modules:
        source = base / f"xtask/src/{module}.rs"
        (src / source.name).write_bytes(source.read_bytes())
    (src / "lib.rs").write_text("".join(f"pub mod {module};\n" for module in modules))
    (src / "main.rs").write_bytes((base / f"xtask/src/bin/{args.bin}.rs").read_bytes())
    build_tools(base, args.work, dependencies=("clap", "duct", "serde", "serde_json"),
                binaries={args.bin: "src/main.rs"})


if __name__ == "__main__":
    main()
