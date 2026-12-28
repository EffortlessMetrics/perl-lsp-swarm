"""Single-worker execution of the exact Cargo and libtest obligations in a queue plan."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

if __package__:
    from .queue_product_plan import SMOKE_CASES, enabled_features
else:
    from queue_product_plan import SMOKE_CASES, enabled_features


class Rejected(RuntimeError):
    """A selected process actually returned a failure."""


def execute(argv, *, env, cwd, deadline, fd=None):
    """Keep candidate output out of Actions commands and cap diagnostic replay."""
    timeout = min(1500, deadline - time.monotonic())
    if timeout <= 0:
        raise TimeoutError("worker deadline expired")
    binding = {} if fd is None else {"executable": f"/proc/self/fd/{fd}", "pass_fds": (fd,)}
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        with subprocess.Popen(
            argv, env=env, cwd=cwd, stdout=out, stderr=err, start_new_session=True, **binding
        ) as child:
            try:
                code = child.wait(timeout=timeout)
            except BaseException:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                raise
        if code:
            for stream in (out, err):
                stream.seek(max(0, stream.tell() - 16384))
                for line in stream.read(16384).decode("utf-8", "replace").splitlines():
                    print(f"  | {line}", file=sys.stderr)
            raise Rejected(f"exit {code} from {Path(argv[0]).name}")
        if out.tell() > (64 << 20):
            raise ValueError("producer output exceeds receipt parser bound")
        out.seek(0)
        return out.read().decode("utf-8")


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def fingerprint(path):
    info = path.lstat()
    if not path.is_file() or not os.access(path, os.X_OK) or path.resolve() != path:
        raise ValueError(f"not a regular unaliased executable: {path}")
    return (info.st_dev, info.st_ino, info.st_ctime_ns, info.st_size)


@dataclass(frozen=True)
class Executable:
    path: Path
    identity: tuple
    sha256: str

    @classmethod
    def bind(cls, path: Path):
        binary = cls(path, fingerprint(path), digest(path))
        binary.verify()
        return binary

    def verify(self):
        if self.identity != fingerprint(self.path):
            raise ValueError(f"executable changed after preparation: {self.path.name}")


@contextmanager
def expose_products(products, target):
    """Handle both runtime overrides and option_env!("CARGO_BIN_EXE_perllsp").

    Cargo may replace its dev executable with an instrumented edition during
    test preparation. Keep the original Cargo output and restore it before
    any further Cargo command, without modifying a linked artifact in place.
    """
    backups = {}
    active = []
    try:
        for name, product in products.items():
            product.verify()
            conventional = target / "debug" / name
            existing = Executable.bind(conventional)
            if existing.sha256 != product.sha256:
                backup = product.path.with_name(f"{name}.cargo")
                conventional.rename(backup)
                backups[conventional] = backup
                shutil.copy2(product.path, conventional)
                existing = Executable.bind(conventional)
                if existing.sha256 != product.sha256:
                    raise ValueError(f"wrong installed {name} bytes")
            active.extend((existing, product))
        yield active
        for binary in active:
            binary.verify()
    finally:
        for path, backup in backups.items():
            backup.replace(path)


def case_names(output):
    return [line.removesuffix(": test") for line in output.splitlines() if line.endswith(": test")]


def listed(output, filters=()):
    names = [name for name in case_names(output) if not filters or name.startswith(tuple(filters))]
    if len(set(names)) != len(names) or any(not name for name in names):
        raise ValueError("duplicate or empty test identity")
    return set(names)


SUMMARY = re.compile(
    r"^test result: ok\. (\d+) passed; 0 failed; (\d+) ignored; 0 measured; (\d+) filtered out;",
    re.M,
)


def case_digest(cases):
    return hashlib.sha256(json.dumps(sorted(cases)).encode()).hexdigest()


def evidence(expected, ignored, records, output, filtered=0):
    # Child processes may write their own libtest reports to stdout. Only the
    # outer harness owns this file and the final summary.
    passed = re.findall(r"^ok (.+)$", records, re.M)
    skipped = re.findall(r"^ignored(?:: [^\n]*)? (\S+)$", records, re.M)
    summary = output.rstrip().rpartition("\n")[2]
    required = expected - ignored
    if (
        not required
        or not ignored <= expected
        or sorted(passed) != sorted(required)
        or sorted(skipped) != sorted(ignored)
        or len(records.splitlines()) != len(expected)
        or SUMMARY.findall(summary) != [(str(len(required)), str(len(ignored)), str(filtered))]
    ):
        raise ValueError("libtest census did not match complete nonempty execution")
    return {
        "expected_cases": len(required),
        "passed_cases": len(passed),
        "ignored_cases": len(ignored),
        "case_sha256": case_digest(passed),
        "expected_names": sorted(required),
        "passed_names": sorted(passed),
        "ignored_names": sorted(ignored),
        "ignored_sha256": case_digest(ignored),
    }


def verify_census(record, mandatory=()):
    """Recheck the exact runnable and ignored names, including the libtest denominator."""
    expected = record["expected_names"]
    passed = record["passed_names"]
    ignored = record["ignored_names"]
    for names, field in ((expected, "expected_cases"), (passed, "passed_cases"), (ignored, "ignored_cases")):
        if (
            type(record[field]) is not int
            or not isinstance(names, list)
            or not all(isinstance(name, str) and name for name in names)
            or len(set(names)) != len(names)
            or len(names) != record[field]
        ):
            raise ValueError("missing or duplicated case identities")
    if (
        not expected
        or expected != passed
        or not set(expected).isdisjoint(ignored)
        or not set(mandatory) <= set(expected)
        or case_digest(passed) != record["case_sha256"]
        or case_digest(ignored) != record["ignored_sha256"]
    ):
        raise ValueError("execution differs from the named case census")


def require_cases(suite, runnable):
    missing = set(suite.get("required_cases", ())) - runnable
    if missing:
        raise ValueError(f"missing mandatory runtime cases in {suite['name']}: {sorted(missing)}")


def require_suite_cases(pkg, suite, runnable, ignored):
    """Use the same selection contract before execution and during receipt verification."""
    require_cases(suite, runnable)
    if suite.get("include_ignored") and (ignored or suite["required_case"] not in runnable):
        raise ValueError("missing or unexpected strict Changie case")
    filters = tuple(suite.get("module_filters", ()))
    if filters and any(not case.startswith(filters) for case in runnable | ignored):
        raise ValueError("unrelated case outside selected module filters")
    for module in suite.get("required_modules", filters):
        if not any(name.startswith(module) for name in runnable):
            raise ValueError(f"missing runnable module {module} in {pkg}:{suite['name']}")
    if pkg == "perl-lsp-rs" and suite["kind"] == "lib":
        scorecard = [name for name in runnable if "references_tier_scorecard_tests::" in name]
        if len(scorecard) < 18:
            raise ValueError("incomplete references scorecard")
    if (pkg, suite["name"]) == ("perllsp", "lsp_critic_native_only_process") and len(runnable) < 8:
        raise ValueError("incomplete public LSP real-process proof")


def verify_test_path(relative, pkg, name):
    """Require the Linux layout emitted by the pinned Cargo with a split build dir."""
    parts = Path(relative).parts
    if (
        len(parts) != 7
        or parts[:4] != ("build", "debug", "build", pkg)
        or not re.fullmatch("[a-f0-9]{16}", parts[4])
        or parts[5] != "out"
        or parts[6] != name.replace("-", "_") + "-" + parts[4]
    ):
        raise ValueError(f"wrong prepared executable for {pkg}:{name}")


# Deep-nesting fixtures in these harnesses overflow the default libtest thread
# stack in the unoptimized worker build (#9159, #19799). Name each exactly.
DEEP_STACK = {
    *(
        (package, "lib", package.replace("-", "_"))
        for package in (
            "perl-lsp-rs-core",
            "perl-parser",
            "perl-parser-core",
            "perl-ripr-facts",
            "perl-tree-sitter-compat",
            "perl-workspace",
            "perl-workspace-core",
        )
    ),
    *(
        (package, "test", name)
        for package, names in {
            "perl-lsp-perltidy": ("native_formatter_parse_gate_tests",),
            "perl-parser": (
                "corpus_gap_tests",
                "corpus_nodekind_coverage_test",
                "extreme_input_edge_cases",
                "facade_pattern_edge_cases",
                "hang_risk_deep_nesting_tests",
                "lsp_protocol_robustness_tests",
                "parser_boundary_validation_tests",
                "parser_depth_limit_test",
                "parser_hardening_tests",
                "parser_memory_pressure_tests",
                "parser_panic_free_invariant",
                "parser_performance_boundary_tests",
                "parser_resource_exhaustion_tests",
                "performance_stress_edge_cases",
                "prop_invariants",
                "red_tdd_panic_on_user_input",
            ),
            "perl-parser-comparison": ("corpus_differential",),
            "perl-parser-core": (
                "fix_when_modifier_in_given_1356",
                "guard_bypass_regression",
                "hash_list_resources",
                "parse_stop_cause_tests",
                "retained_regex_session_tests",
            ),
            "perl-ripr-facts": ("limitation_honesty",),
            "perl-semantic-analyzer": ("callable_semantic_summary",),
            "perl-tree-sitter-compat": ("adapter",),
            "tree-sitter-perl-rs": ("behavior_spec_tests", "parse_failure_taxonomy"),
        }.items()
        for name in names
    ),
}


def suite_env(pkg, suite, env):
    """Apply per-harness limits without changing the shared product environment."""
    if (pkg, suite["kind"], suite["name"]) in DEEP_STACK:
        return dict(env, RUST_MIN_STACK=str(16 << 20))
    if pkg != "perl-lsp-rs":
        return env
    smoke = suite["kind"] == "test" and suite["name"] in SMOKE_CASES
    result = dict(env, RUST_TEST_THREADS="1" if smoke else "2")
    if (suite["kind"], suite["name"]) in {
        ("lib", "perl_lsp"),
        ("test", "lsp_behavioral_tests"),
    }:
        # Unoptimized fatal-parse diagnostics overflow the default libtest stack
        # in these two harnesses. Leave other server processes unchanged.
        result["RUST_MIN_STACK"] = str(16 << 20)
    return result


def run_suite(binary, suite, pkg, cwd, env, active, deadline, tripwire):
    env = suite_env(pkg, suite, env)

    def run(*args):
        for artifact in [binary, *active]:
            artifact.verify()
        output = execute(
            [str(binary.path), *args], env=env, cwd=cwd, deadline=deadline, fd=stream.fileno()
        )
        if tripwire.exists():
            raise ValueError("nested Cargo build attempted from a prepared runtime")
        for artifact in [binary, *active]:
            artifact.verify()
        return output

    if (pkg, suite["kind"], suite["name"]) == ("xtask", "bin", "xtask"):
        fixtures = tripwire.parent / "xtask-temp"
        fixtures.mkdir(mode=0o700)
        env = dict(env, TMPDIR=str(fixtures))
    with binary.path.open("rb") as stream:
        info = os.fstat(stream.fileno())
        if (info.st_dev, info.st_ino) != binary.identity[:2]:
            raise ValueError("different test executable opened")
        extra = []
        if suite.get("include_ignored"):
            archive = Path(env.get("CHANGIE_ARCHIVE", ""))
            if not archive.is_absolute() or not archive.is_file():
                raise ValueError("strict Changie test requires CHANGIE_ARCHIVE")
            extra.append("--include-ignored")
        filters = suite.get("module_filters", ())
        listing = run(*extra, "--list", "--format", "terse")
        cases = listed(listing, filters)
        ignored = listed(run("--list", "--ignored", "--format", "terse"), filters)
        filtered = len(case_names(listing)) - len(cases)
        if extra:
            if ignored != {suite["required_case"]} or not ignored <= cases:
                raise ValueError("missing or unexpected strict Changie case")
            ignored = set()
        if not cases - ignored:
            raise ValueError(f"{pkg}:{suite['name']} has no runnable cases")
        require_suite_cases(pkg, suite, cases - ignored, ignored)
        if filters:
            # libtest's default filter matches arbitrary substrings. Bind the
            # selected module roots to exact names from this same executable.
            extra.extend(["--exact", *sorted(cases)])
        with tempfile.NamedTemporaryFile(dir=tripwire.parent) as log:
            output = run(
                *extra,
                "--logfile",
                log.name,
                "--format",
                "pretty",
                "--color",
                "never",
                "--test-threads=" + env["RUST_TEST_THREADS"],
            )
            if os.fstat(log.fileno()).st_size > (64 << 20):
                raise ValueError("libtest case log too large")
            records = log.read().decode("utf-8")
        return {**suite, "sha256": binary.sha256, **evidence(cases, ignored, records, output, filtered)}


def artifacts(output):
    messages = [json.loads(line) for line in output.splitlines()]
    built = [m for m in messages if m["reason"] == "compiler-artifact"]
    final = {"reason": "build-finished", "success": True}
    if not built or messages[-1] != final or sum(m["reason"] == "build-finished" for m in messages) != 1:
        raise ValueError("missing Cargo units or final build result")
    return built


def initial_env(root):
    """Keep CI service tokens and step file commands out of worker subprocesses."""
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("ACTIONS_", "GITHUB_", "GH_", "GIT_", "CARGO_BIN_EXE_"))
        and k
        not in {
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTFLAGS",
            "RUST_MIN_STACK",
            "CARGO_ENCODED_RUSTFLAGS",
            "PERL_LSP_BIN",
            "PERL_DAP_TEST_BINARY",
        }
    }
    env.update(
        CARGO_TARGET_DIR=str(root / "target"),
        CARGO_BUILD_BUILD_DIR=str(root / "build"),
        CARGO_INCREMENTAL="0",
        CARGO_PROFILE_DEV_DEBUG="0",
        CARGO_PROFILE_TEST_DEBUG="0",
        CARGO_BUILD_JOBS=str(min(4, os.cpu_count() or 2, max(1, int(env.get("CARGO_BUILD_JOBS", "4"))))),
        RUSTUP_AUTO_INSTALL="0",
        INSTA_UPDATE="no",
        CARGO_TERM_COLOR="never",
    )
    return env


class Worker:
    def __init__(self, ws, root, deadline):
        self.ws = ws
        self.root = root
        self.deadline = deadline
        self.env = initial_env(root)
        self.products = {}
        self.output = root / "products"
        self.output.mkdir(mode=0o700)
        self.tripwire = self.output / "cargo-attempt"
        self.guard = self.output / "cargo"
        # Metadata readers are allowed, but no fallback build can silently
        # replace prebuilt test inputs. Detect even an ignored nonzero exit.
        cargo = shutil.which("cargo") or "/missing/cargo"
        gate = Path(__file__).resolve().with_name("queue_product_cargo.py")
        probe = shlex.join([sys.executable, "-IB", str(gate), str(self.output), cargo])
        self.guard.write_text(
            '#!/bin/sh\ncase "$1" in\n'
            " metadata|tree|locate-project|--version|-V|version) exec "
            + shlex.quote(cargo)
            + ' "$@";;\n'
            + " clippy) exec "
            + probe
            + ' "$@";;\n'
            " *) touch " + shlex.quote(str(self.tripwire)) + "; exit 96;;\nesac\n"
        )
        self.guard.chmod(0o500)
        # Cargo supplies its own absolute executable to env!("CARGO"). Bind
        # that compile-time fallback as well as runtime CARGO and PATH.
        # Ubuntu's sh is dash, which drops inherited names that are not shell
        # identifiers, such as Cargo's CARGO_BIN_EXE_perl-dap. Bash keeps them.
        self.wrapper = self.output / "rustc-wrapper"
        self.wrapper.write_text(
            "#!/bin/bash -p\nfor arg do\n"
            '  if [ "$arg" = --test ]; then export CARGO='
            + shlex.quote(str(self.guard))
            + '; break; fi\ndone\nexec "$@"\n'
        )
        self.wrapper.chmod(0o500)
        profiles = tomllib.loads((ws.root / "Cargo.toml").read_text(encoding="utf-8")).get("profile", {})
        dev = self.env.get("CARGO_PROFILE_DEV_OPT_LEVEL", profiles.get("dev", {}).get("opt-level", 0))
        test = self.env.get(
            "CARGO_PROFILE_TEST_OPT_LEVEL", profiles.get("test", {}).get("opt-level", dev)
        )
        self.optimization = {False: str(dev), True: str(test)}
        self.compiler = self.command(["rustc", "-vV"]).strip()
        self.cargo = self.command(["cargo", "-V"]).strip()
        self.libdir = self.command(["rustc", "--print", "target-libdir"]).strip()
        pin = ws.root / "rust-toolchain.toml"
        if pin.exists():
            channel = tomllib.loads(pin.read_text(encoding="utf-8"))["toolchain"]["channel"]
            if "release: " + channel not in self.compiler.splitlines() or not self.cargo.startswith(
                "cargo " + channel + " "
            ):
                raise ValueError("worker does not have the pinned Rust toolchain")

    def command(self, argv):
        return execute(argv, env=self.env, cwd=self.ws.root, deadline=self.deadline)

    def runtime_env(self, package):
        pkg = self.ws.packages[package]
        env = self.env.copy()
        env.update(
            CARGO=str(self.guard),
            PATH=f"{self.output}:{env['PATH']}",
            CARGO_PKG_NAME=package,
            CARGO_PKG_VERSION=pkg["version"],
            CARGO_MANIFEST_DIR=str(Path(pkg["manifest_path"]).parent),
            LD_LIBRARY_PATH=os.pathsep.join(filter(None, (self.libdir, env.get("LD_LIBRARY_PATH")))),
            RUST_TEST_THREADS=(
                "1" if package in {"perl-lsp-ux-tests", "perl-dap", "xtask"} else "4"
            ),
            PERL_LSP_DAP_REQUIRE_PERL="1",
            PERL_LSP_UX_REQUIRE_BINARY="1",
            PERL_LSP_UX_WAIVER_EXPIRY="enforce",
        )
        if package == "xtask":
            # The devex-plan CLI tests traverse the entire command tree on a
            # libtest thread. The Linux default stack aborts in debug builds.
            env["RUST_MIN_STACK"] = str(16 << 20)
        for name, binary in self.products.items():
            env[f"CARGO_BIN_EXE_{name}"] = str(binary.path)
            if name in ("perllsp", "perl-dap"):
                env["PERL_LSP_BIN" if name == "perllsp" else "PERL_DAP_TEST_BINARY"] = str(binary.path)
        return env

    def artifact(self, units, row, kind, name, test=True):
        pkg = row["package"]
        matches = [
            m
            for m in units
            if m["package_id"] == self.ws.packages[pkg]["id"]
            and m["target"]["name"] == name
            and m["target"]["kind"] == [kind]
            and m["profile"]["test"] is test
        ]
        if len(matches) != 1:
            raise ValueError(f"expected exactly one {pkg}:{kind}:{name} artifact")
        (message,) = matches
        profile = message["profile"]
        target = self.ws.targets[pkg, kind, name]
        if (
            not message["executable"]
            or message["filenames"] != [message["executable"]]
            or message["target"]["src_path"] != target["src_path"]
            or profile["debug_assertions"] is not True
            or profile["opt_level"] != self.optimization[test or row.get("kind") == "test"]
            or not set(row.get("features", ())) <= set(message["features"])
            or ("resolved_features" in row and sorted(message["features"]) != row["resolved_features"])
        ):
            raise ValueError(f"wrong profile, feature or executable for {pkg}:{name}")
        path = Path(message["executable"])
        if test:
            verify_test_path(path.relative_to(self.root), pkg, name)
        elif path != self.root / "target" / "debug" / name:
            raise ValueError("wrong product output path")
        return Executable.bind(path), message["features"]

    def build_product(self, units, row):
        name = row["package"]
        existing, features = self.artifact(units, row, "bin", name, test=False)
        if sorted(features) != row["features"]:
            raise ValueError(f"unexpected normal product features on {name}")
        dest = self.output / name
        shutil.copyfile(existing.path, dest)
        dest.chmod(0o500)
        binary = Executable.bind(dest)
        if binary.sha256 != existing.sha256:
            raise ValueError(f"product changed while preserving {name}")
        self.products[name] = binary
        return {
            "sha256": binary.sha256,
            "features": sorted(features),
            "profile": "dev",
            "target": name,
            "executable": binary.path.relative_to(self.root).as_posix(),
        }

    def bind_companions(self, units, row, env):
        """Implement Cargo's runtime binary lookup even with split build and target dirs."""
        package = row["package"]
        names = {
            unit["target"]["name"]
            for unit in units
            if unit["package_id"] == self.ws.packages[package]["id"]
            and unit["target"]["kind"] == ["bin"]
            and not unit["profile"]["test"]
        }
        if names - self.products.keys() != set(row["companions"]):
            raise ValueError(f"missing or unexpected companion executable for {package}")
        companions = {}
        for name in sorted(names - self.products.keys()):
            binary, _ = self.artifact(units, row, "bin", name, test=False)
            env[f"CARGO_BIN_EXE_{name}"] = str(binary.path)
            companions[name] = binary
        return companions

    def perform(self, row, result):
        argv = row["argv"].copy()
        if row["kind"] == "doc":
            output = self.command(argv)
            summaries = [(n, i) for n, i, filtered in SUMMARY.findall(output) if filtered == "0"]
            count = sum(int(n) for n, _ in summaries)
            if not count or sum(
                int(v) for v in re.findall(r"^running (\d+) tests?$", output, re.M)
            ) != sum(int(n) + int(i) for n, i in summaries):
                raise ValueError("missing nonempty doctest execution")
            cases = re.findall(r"^test (.+?) \.\.\. ok$", output, re.M)
            if len(cases) != count:
                raise ValueError("missing doctest case names")
            result.update(
                expected_cases=count,
                passed_cases=count,
                case_sha256=case_digest(cases),
                ignored_cases=sum(int(i) for _, i in summaries),
            )
            return
        argv.insert(2, "--message-format=json-render-diagnostics")
        env = self.env
        if row["kind"] == "test":
            env = dict(env, RUSTC_WRAPPER=str(self.wrapper))
        units = artifacts(execute(argv, env=env, cwd=self.ws.root, deadline=self.deadline))
        result.update(rebuilt=sum(not m["fresh"] for m in units), fresh=sum(m["fresh"] for m in units))
        if row["kind"] == "product":
            result.update(self.build_product(units, row))
        elif row["kind"] == "examples":
            for name in row["examples"]:
                self.artifact(units, row, "example", name)
        elif row["kind"] == "test":
            bins = [
                (suite, self.artifact(units, row, suite["kind"], suite["name"]))
                for suite in row["suites"]
            ]
            pkg = row["package"]
            env = self.runtime_env(pkg)
            companions = self.bind_companions(units, row, env)
            result["product_sha256"] = {name: binary.sha256 for name, binary in self.products.items()}
            result["companion_sha256"] = {name: binary.sha256 for name, binary in companions.items()}
            results = result["suites"] = []
            with expose_products(self.products, self.root / "target") as active:
                for suite, (binary, features) in bins:
                    print(f"  {pkg}:{suite['kind']}:{suite['name']}", flush=True)
                    proof = run_suite(
                        binary,
                        suite,
                        pkg,
                        Path(env["CARGO_MANIFEST_DIR"]),
                        env,
                        [*active, *companions.values()],
                        self.deadline,
                        self.tripwire,
                    )
                    results.append(dict(
                        proof,
                        features=sorted(features),
                        profile="test",
                        executable=binary.path.relative_to(self.root).as_posix(),
                    ))
            result.update(
                expected_cases=sum(s["expected_cases"] for s in results),
                passed_cases=sum(s["passed_cases"] for s in results),
                case_sha256=case_digest(s["case_sha256"] for s in results),
            )
        elif row["kind"] in {"lint", "check"}:
            packages = {argv[i + 1] for i, arg in enumerate(argv) if arg == "-p"}
            observed = {m["package_id"] for m in units if m["target"]["kind"] != ["custom-build"]}
            if not packages or any(self.ws.packages[pkg]["id"] not in observed for pkg in packages):
                raise ValueError("missing selected compiler units")
            if row["id"].startswith("parser:"):
                libs = [
                    m
                    for m in units
                    if m["package_id"] == self.ws.packages["perl-parser"]["id"]
                    and m["target"]["kind"] == ["lib"]
                ]
                expected = enabled_features(self.ws.packages["perl-parser"]["features"], row["features"])
                if len(libs) != 1 or set(libs[0]["features"]) != expected:
                    raise ValueError("incorrect minimal parser feature context")
        else:
            raise ValueError("unexpected obligation")
