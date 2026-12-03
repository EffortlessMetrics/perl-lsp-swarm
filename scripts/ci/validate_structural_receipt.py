"""Check the retained #6107 receipt against the runner's complete accepted plans."""

import hashlib
import json
import runpy
import sys
from pathlib import Path
from types import SimpleNamespace

# In isolated Python, load the verified sibling source without searching local
# imports or accepting a timestamp-based .pyc in its place.
runner = SimpleNamespace(**runpy.run_path(str(Path(__file__).with_name("run_parser_integration.py"))))


def unique_members(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate receipt member {key!r}")
        result[key] = value
    return result


def validate_receipt(raw, manifest, lock):
    plans = runner.decode_targets(manifest)
    runner.validate_lock(plans, runner.decode_lock(lock))
    rows = [{
        "id": plan.proof_id,
        "package": plan.package,
        "target": plan.target,
        "invocation_sha256": runner.invocation_digest(plan),
        "returncode": 0,
        "result": "passed",
    } for plan in plans]
    # Reuse the producer's schema, hashes and count semantics. JSON strings
    # preserve numeric types (in Python True == 1 and 0.0 == 0).
    expected = runner.receipt_payload(
        plans, rows,
        manifest_sha256=hashlib.sha256(manifest).hexdigest(),
        lock_sha256=hashlib.sha256(lock).hexdigest(),
    )
    if json.dumps(json.loads(raw, object_pairs_hook=unique_members), sort_keys=True) != json.dumps(expected, sort_keys=True):
        raise ValueError("execution receipt differs from the complete passing manifest denominator")
    postfix = [p for p in plans if p.proof_id == "parser.hir.postfix_modifiers"]
    if len(postfix) != 1 or runner.cargo_command(postfix[0]) != [
        "cargo", "test", "--locked", "--package", "perl-parser-core", "--test",
        "hir_statement_modifier_proof", "--", "--test-threads=4",
    ]:
        raise ValueError("missing or substituted postfix invocation")
    return {"rows": len(plans), "invocation_sha256": runner.invocation_digest(postfix[0])}


if __name__ == "__main__":
    result = validate_receipt(
        sys.stdin.buffer.read(),
        runner.TARGETS_PATH.read_bytes(), runner.LOCK_PATH.read_bytes(),
    )
    print(json.dumps(result))
