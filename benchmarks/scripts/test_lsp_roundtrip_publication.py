#!/usr/bin/env python3
"""Check the actual entry point on Unix with two already-built executables.

    python3 benchmarks/scripts/test_lsp_roundtrip_publication.py BENCHMARK PERLLSP

--bench runs the real receipt pass. --test exercises each Criterion body once.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from http.client import parse_headers
from pathlib import Path


def redirect_criterion_request():
    """Forward the client's frames to the real server, changing one late request."""
    target = os.environ["REDIRECT_METHOD"]
    remaining = int(os.environ["RECEIPT_REQUESTS"])
    command = [os.environ["REAL_PERLLSP"], "--stdio"]
    with subprocess.Popen(command, stdin=subprocess.PIPE) as server:
        stream = sys.stdin.buffer
        while headers := parse_headers(stream):
            body = stream.read(int(headers["Content-Length"]))
            request = json.loads(body)
            if request.get("method") == target:
                if remaining == 0:
                    if target == "textDocument/documentHighlight":
                        # A blank line returns zero highlights.
                        request["params"]["position"] = {"line": 30, "character": 0}
                    else:
                        request["method"] = "workspace/nonexistentMethod"
                    body = json.dumps(request).encode()
                remaining -= 1
            server.stdin.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
            server.stdin.flush()


def check_publication(bench, server, root):
    repo = Path(__file__).resolve().parents[2]
    fixture = Path("test_corpus/real_projects/mojolicious_skeleton")
    shutil.copytree(repo / fixture, root / fixture)
    shutil.copyfile(repo / "Cargo.lock", root / "Cargo.lock")
    receipt = root / ".ci/metrics/lsp_roundtrip.json"
    proxy = root / "redirect"
    shutil.copyfile(__file__, proxy)
    proxy.chmod(0o700)

    def run(binary, **extra):
        env = dict(
            os.environ,
            PERL_LSP_BIN=str(binary),
            PERL_LSP_UX_REQUIRE_BINARY="1",
            CARGO_MANIFEST_DIR=str(root),
            CRITERION_HOME=str(root / "criterion"),
            **extra,
        )
        return subprocess.run(
            [bench, "--bench", "--test", "--noplot"],
            env=env,
            cwd=root,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=120,
        )

    success = run(server)
    if success.returncode or "Testing lsp_stdio_roundtrip/document_highlight" not in success.stdout:
        raise AssertionError(success.stdout)
    previous = receipt.read_bytes()
    data = json.loads(previous)
    samples = data["lanes"]["document_highlight"]["samples"]
    if data["schema_version"] != 2 or samples != 50:
        raise AssertionError(data)
    calls = data["sampling"]["request_warmup_per_lane"] + samples

    # A bad highlight aborts immediately. Other lanes report counted errors.
    failures = []
    for method, reason in [
        ("textDocument/documentHighlight", "expected the $plugins declaration and both reads"),
        ("workspace/symbol", "criterion round trip failed in the workspace_symbol lane"),
    ]:
        for prior in (None, previous):
            if prior is None:
                receipt.unlink(missing_ok=True)
            else:
                receipt.write_bytes(prior)
            result = run(
                proxy, REAL_PERLLSP=str(server), RECEIPT_REQUESTS=str(calls), REDIRECT_METHOD=method
            )
            if "Testing lsp_stdio_roundtrip/" not in result.stdout or reason not in result.stdout:
                raise AssertionError(result.stdout)
            current = receipt.read_bytes() if receipt.exists() else None
            if not result.returncode or current != prior or "receipt written to" in result.stdout:
                failures.append((method, "absent" if prior is None else "existing"))
    if failures:
        raise AssertionError(f"Criterion failure did not protect the receipt for {failures}")


if __name__ == "__main__":
    if sys.argv[1:] == ["--stdio"]:
        redirect_criterion_request()
    else:
        benchmark, perllsp = (Path(arg).resolve(strict=True) for arg in sys.argv[1:])
        with tempfile.TemporaryDirectory() as directory:
            check_publication(benchmark, perllsp, Path(directory))
        print("PASS: successful publication and both failed-run destinations")
