#!/usr/bin/env python3
"""Offline, historical regression for #6743. Requires locally fetched #10005 objects.

S and R are the input trees. The independently reviewed, landed public tree is
the oracle for this one transaction. The temporary manifest is classifier test
data for this pair only. Neither an RC manifest nor artifact evidence is produced.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile

SWARM = "f6b7b2c6626fbefbf01c9c9934cac5789186f8b2"
BEFORE = "900c63f96507c273a562ab4623dceb1e0f39b843"
LANDED = "2c5ca9a8d922b03c43a884a909bf00d6deef8051"
PRODUCT = "vscode-extension/src/diagnosticCommands.ts"
DROPPED = {"scripts/agent-cleanup.ps1", "scripts/agent-preflight.ps1", "scripts/swarm-clean"}
RECEIPTS = "docs/swarm/source-syncs/"
FIXTURES = Path(__file__).resolve().parents[2] / "fixtures/publication_drift"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def git(repo, *args):
    return subprocess.check_output(["git", "--no-replace-objects", "--no-lazy-fetch", "-C", repo, *args])


def snapshot(repo, sha, name):
    listing = git(repo, "ls-tree", "-rz", "--full-tree", sha)
    entries = {}
    for record in listing.split(b"\0")[:-1]:
        header, path = record.split(b"\t", 1)
        entries[path.decode()] = header.decode()
    version = json.loads(git(repo, "cat-file", "blob", sha + ":vscode-extension/package.json"))["version"]
    return entries, dict(repository=f"EffortlessMetrics/{name}", sha=sha,
                         tree_digest=hashlib.sha256(listing).hexdigest(), version=version)


def replay(swarm_repo, public_repo, classifier, tmp):
    source, swarm = snapshot(swarm_repo, SWARM, "perl-lsp-swarm")
    before, public = snapshot(public_repo, BEFORE, "perl-lsp")
    projected, _ = snapshot(public_repo, LANDED, "perl-lsp")
    require(swarm["version"] == public["version"] == "0.17.0", "wrong corpus version")

    # These are the dispositions in the final modernization receipt on the
    # landed public tree. Check the value as well as the name of each exception.
    expected = {}
    for path in sorted(source.keys() | projected.keys()):
        if source.get(path) == projected.get(path):
            continue
        if path.startswith(".claude/") and projected.get(path) == before.get(path):
            kind = "approved_lineage_exclusion"
        elif path in DROPPED and path not in projected:
            kind = "approved_lineage_exclusion"
        elif path.startswith(RECEIPTS) and (
            projected.get(path) == before.get(path)
            or (path == RECEIPTS + "2026-07-15-final-modernization-f6b7b2c66.md"
                and projected[path] == "100644 blob 921afdc36093a69bb8bafb858d19972a5bacf715")
        ):
            kind = "release_metadata_only"
        else:
            raise ValueError(f"unaccounted difference in completed projection: {path}")
        expected[path] = dict(path=path, classification=kind, owner="release-engineering",
                              id=f"public-10005/{path}")
    require(len(expected) == 80, "incomplete historical projection")
    require(source[PRODUCT] == projected[PRODUCT] == "100644 blob b4085e92d842945ddef88633b4134da0c98786ef"
            and PRODUCT not in before,
            "lost missing-product negative control")

    # Build the rule set from S and the accepted landing before reading observed
    # differences. Borrow only the classifier's required invariant names/owners.
    # No invariant result (including artifact traceability) is copied or asserted.
    contract = json.loads((FIXTURES / "publication_manifest.v1.json").read_bytes())
    manifest = dict(schema_version=1, swarm_repository=swarm["repository"],
                    public_repository=public["repository"], swarm_sha=SWARM, public_sha=BEFORE,
                    swarm_tree_digest=swarm["tree_digest"], public_tree_digest=public["tree_digest"],
                    version=swarm["version"], rules=list(expected.values()),
                    required_invariants=contract["required_invariants"])
    authority = tmp / "historical-test-manifest.json"
    authority.write_text(json.dumps(manifest, sort_keys=True))

    rows = []
    for path in sorted(source.keys() | before.keys() | projected.keys()):
        s, r, p = source.get(path), before.get(path), projected.get(path)
        if s == r == p:
            continue
        rule = expected.get(path) if r == p else None
        if rule:
            kind = rule["classification"]
        elif path == PRODUCT:
            kind = "product_drift"
        else:
            kind = "unknown_or_not_proven"
        # A missing product module establishes a tree mismatch, not a runtime outcome.
        rows.append(dict(path=path, classification=kind, behavior_changed=False,
                         manifest_rule=rule["id"] if rule else None,
                         owner=rule["owner"] if rule else "#6743",
                         evidence=[f"S={s}; R={r}; landed={p}"]))

    observation = dict(schema_version=1, swarm=swarm, public=public, differences=rows,
                       invariants=[], manifest=dict(path=authority.name, swarm_sha=SWARM,
                       public_sha=BEFORE, sha256=hashlib.sha256(authority.read_bytes()).hexdigest()))
    packet, out = tmp / "observation.json", tmp / "receipt.json"
    packet.write_text(json.dumps(observation))
    result = subprocess.run([classifier, "--input", packet, "--repo-root", tmp, "--out", out],
                            capture_output=True, text=True)
    require(out.is_file(), f"classifier wrote no receipt: {result.stderr}")
    receipt = json.loads(out.read_bytes())
    require(result.returncode != 0 and receipt["verdict"] == "not_proven", "expected blocking exit")
    require(receipt["manifest_verification"]["status"] == "verified", "invalid test authority")
    actual = {row["path"]: row["effective_classification"] for row in receipt["differences"]}
    require(len(receipt["differences"]) == len(actual) == 94, "incomplete or duplicate rows")
    require(actual == {row["path"]: row["classification"] for row in rows}, "row mismatch")
    blockers = receipt["blockers"]
    codes = {b["code"] for b in blockers}
    require(codes == {"product_drift", "same_version_divergent_product", "difference_not_proven",
                      "required_invariant_missing"}, "unexpected blockers")
    drift = [b for b in blockers if b["code"] == "product_drift"]
    require(len(drift) == 1 and PRODUCT in drift[0]["message"], "wrong product blocker")
    for path, kind in actual.items():
        if kind in {"approved_lineage_exclusion", "release_metadata_only"}:
            require(all(json.dumps(path) not in b["message"] for b in blockers),
                    f"approved path triggered a blocker: {path}")
    accepted = sum(actual.get(path) == rule["classification"] for path, rule in expected.items())
    require(accepted == 79 and actual.get(PRODUCT) == "product_drift", "missing controls")
    print(f"{accepted} approved rows retained; {PRODUCT} = product_drift; verdict = not_proven")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("swarm_repo", type=Path)
    parser.add_argument("public_repo", type=Path)
    parser.add_argument("classifier", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        replay(args.swarm_repo, args.public_repo, args.classifier.resolve(), Path(directory))
