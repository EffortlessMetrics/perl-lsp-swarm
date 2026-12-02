"""Run with the flake job's nightly toolchain from the repository root."""
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
EXTRACTOR = ROOT / ".ci/scripts/extract-failed-tests.py"
PACKAGE = "perl-line-index"
NAME = "tests::empty_string_has_one_line"


def observe(package, *filters):
    command = ["bash", "scripts/cargo-admitted", "test", "-p", package, "--lib", "--locked",
               "--", "-Z", "unstable-options", "--format", "json", *filters]
    result = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True)
    if result.returncode:
        raise RuntimeError(result.stdout)
    header = {"type": "run", "package": package, "target": "lib", "command": command}
    trailer = {"type": "run_end", "package": package, "exit_status": result.returncode}
    return json.dumps(header) + "\n" + result.stdout + "\n" + json.dumps(trailer) + "\n"


def check(stream, verdict, code, *args):
    run = subprocess.run([sys.executable, EXTRACTOR, *args], input=stream,
                         text=True, capture_output=True)
    receipt = json.loads(run.stdout)
    actual = (receipt["verdict"], receipt["exit_code"], run.returncode)
    if actual != (verdict, code, code):
        raise AssertionError((actual, receipt))
    print(verdict, code, flush=True)
    return receipt


def exercise(read):
    facade = read("perllsp")
    present = read(PACKAGE, "--exact", NAME)
    missing = read(PACKAGE, "--exact", NAME + "__absent")
    exact = ["--expect", f"{PACKAGE}:{NAME}"]
    check(facade, "NO_TESTS_DISCOVERED", 0)
    check(present, "COMPLETE_PASS", 0, *exact)
    check(missing, "NO_TESTS_DISCOVERED", 0)
    check(missing, "NOT_PROVEN", 6, *exact)
    sibling = read("perl-token", "--exact", "tests::is_quote_like_returns_false_for_non_quote")
    check(sibling, "COMPLETE_PASS", 0, "--expect",
          "perl-token:tests::is_quote_like_returns_false_for_non_quote")
    for package, empty in [("perllsp", facade), (PACKAGE, missing)]:
        receipt = check(sibling + empty, "COMPLETE_PASS", 0)
        block = receipt["blocks"][1]
        if (block["package"], block["target"], block["verdict"], block["counts"]["discovered"]) != (
                package, "lib", "NO_TESTS_DISCOVERED", 0):
            raise AssertionError(block)


if __name__ == "__main__":
    exercise(observe)
