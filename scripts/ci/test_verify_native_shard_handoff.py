"""Offline CLI fixtures. All provider records and ZIPs in these tests are synthetic."""
import copy
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from zipfile import ZipFile

import yaml

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from scripts.ci.test_run_gate_shard import receipt_payload, shard


class HandoffTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.temp.cleanup)
        cls.folder = Path(cls.temp.name)
        cls.subject, before = subprocess.check_output(
            ["git", "-C", ROOT, "rev-parse", "HEAD", "HEAD^"], text=True).split()
        branch = f"gh-readonly-queue/main/pr-19711-{before}"
        repository = {"id": 1244101844, "full_name": "EffortlessMetrics/perl-lsp-swarm"}
        run_id = 12345
        workflow = ".github/workflows/ci.yml"
        run = dict(repository=repository, head_repository=repository, id=run_id, run_attempt=1,
                   workflow_id=279993894, path=workflow, event="merge_group", head_sha=cls.subject,
                   status="completed", conclusion="success", head_branch=branch, updated_at="2026-01-01T00:00:01Z")
        cls.meta = dict(run=run, jobs=[], artifacts=[], landing=dict(activity_type="merge_queue_merge",
                        ref="refs/heads/main", before=before, after=cls.subject, timestamp="2026-01-01T00:00:03Z"))
        lanes = yaml.safe_load((ROOT / workflow).read_text())["jobs"]["merge-gate-shards"]["strategy"]["matrix"]["include"]
        cls.bundles = {}
        for index, lane in enumerate(lanes, start=1):
            name = lane["name"]
            gates = lane["gates"].split()
            commands = shard.load_gate_commands(ROOT / ".ci/gate-policy.yaml", gates)
            members = {}
            rows = []
            for gate, command in commands.items():
                payload = receipt_payload(gate, "pass", sha=cls.subject)
                payload["schema_version"] = "gates.v1"
                payload["metadata"].update(git_branch=branch, environment=dict(type="ci", ci_provider="github-actions",
                    ci_run_id=str(run_id), ci_run_attempt=1, ci_run_url=f"https://github.com/{repository['full_name']}/actions/runs/{run_id}"))
                payload["gates"][0].update(command=command)
                if gate in {"publish_closure", "publish_manifest_check", "layer_check", "published_crate_count_pr_fast", "version_sync"}:
                    del payload["gates"][0]["exit_code"]
                    payload["gates"][0]["output_summary"] = "Executed internally via xtask task dispatch"
                members[f"shards/{gate}.json"] = payload
                path = f"/repo/target/receipts/shards/{gate}.json"
                rows.append(dict(gate_name=gate, result="success", receipt_status="pass", exit_code=0, blocked_by=[],
                            receipt_path=path, command=["/repo/target/debug/xtask", "gates", "--gate", gate,
                            "--gate-policy", "/repo/.ci/gate-policy.yaml", "--receipt", "--receipt-path", path]))
            members[f"shard-summaries/{name}.json"] = dict(schema_version="ci_gate_shard.v1", subject_sha=cls.subject,
                selected_gates=gates, gates=rows, summary=dict(total=len(gates), success=len(gates), non_success=0,
                non_success_gates=[], overall_status="passed"))
            cls.meta["jobs"].append(dict(id=index, name=f"CI Gate shard ({name})", run_id=run_id, run_attempt=1,
                head_sha=cls.subject, head_branch=branch, status="completed", conclusion="success"))
            artifact = dict(id=index, name=f"gate-receipt-{name}-{cls.subject}", expired=False, workflow_run=dict(
                id=run_id, repository_id=repository["id"], head_repository_id=repository["id"], head_branch=branch, head_sha=cls.subject))
            cls.meta["artifacts"].append(artifact)
            cls.bundles[index] = members
            cls.write_zip(artifact, members)

    @classmethod
    def write_zip(cls, artifact, members):
        path = cls.folder / f"{artifact['id']}.zip"
        with ZipFile(path, "w") as z:
            for key, value in members.items():
                z.writestr(key, value if isinstance(value, bytes) else json.dumps(value))
        data = path.read_bytes()
        artifact.update(digest="sha256:" + hashlib.sha256(data).hexdigest(), size_in_bytes=len(data))

    def check(self, metadata, expected, diagnostic=None):
        path = self.folder / "metadata.json"
        path.write_text(json.dumps(metadata))
        p = subprocess.run([sys.executable, "-B", ROOT / "scripts/ci/verify_native_shard_handoff.py",
            "--metadata", path, "--archives", self.folder, "--checkout", ROOT, "--subject", self.subject,
            "--run-id", "12345", "--attempt", "1"], capture_output=True, text=True)
        self.assertEqual(p.returncode, expected, p.stderr)
        if diagnostic:
            self.assertIn(diagnostic, p.stderr)

    def test_complete(self):
        self.check(self.meta, 0)

    def test_provider_identity_and_roster(self):
        for path, value in [
            (("run","repository","full_name"),"other"), (("run","workflow_id"),1), (("run","path"),"other.yml"),
            (("run","event"),"push"), (("run","id"),321), (("run","run_attempt"),2), (("run","head_sha"),"0"*40),
            (("landing","activity_type"),"push"), (("landing","before"),self.subject),
            (("jobs",0,"run_attempt"),2), (("jobs",0,"conclusion"),"cancelled"), (("jobs",0,"conclusion"),"failure"), (("jobs",0,"conclusion"),"skipped"),
            (("jobs",0,"conclusion"),None), (("jobs",0,"id"),self.meta["jobs"][1]["id"]),
            (("artifacts",0,"expired"),True), (("artifacts",0,"workflow_run","repository_id"),9), (("artifacts",0,"workflow_run","id"),321),
            (("artifacts",0,"digest"),"sha256:"+"0"*64), (("jobs",),self.meta["jobs"][:-1]),
            (("artifacts",),self.meta["artifacts"][:-1])]:
            with self.subTest(path=path, value=str(value)[:50]):
                metadata = copy.deepcopy(self.meta)
                obj = metadata
                for key in path[:-1]:
                    obj = obj[key]
                obj[path[-1]] = value
                self.check(metadata, 1, "Unverified shard evidence")

    def test_duplicate_keys_in_digest_correct_archive(self):
        base = self.bundles[1]
        for prefix, field, first_value in [
            ("shards/", "status", "fail"),
            ("shards/", "ci_run_attempt", 2),
            ("shard-summaries/", "result", "cancelled"),
            ("shard-summaries/", "overall_status", "failed"),
        ]:
            with self.subTest(field=field):
                members = base.copy()
                key = next(k for k in members if k.startswith(prefix))
                marker = json.dumps(field) + ": "
                raw = json.dumps(members[key])
                self.assertIn(marker, raw)
                members[key] = raw.replace(marker, marker + json.dumps(first_value) + ", " + marker, 1).encode()
                metadata = copy.deepcopy(self.meta)
                self.write_zip(metadata["artifacts"][0], members)
                try:
                    self.check(metadata, 1, "duplicate JSON key")
                finally:
                    self.write_zip(self.meta["artifacts"][0], base)

    def test_digest_correct_but_incomplete_or_wrong_payload(self):
        index = 1
        base = self.bundles[index]
        receipt = next(k for k in base if k.startswith("shards/"))
        summary = next(k for k in base if k.startswith("shard-summaries/"))
        for mutation in ("empty", "partial", "extra", "cancelled", "failed", "wrong-attempt", "wrong-command",
                         "wrong-subject", "false-summary", "reordered", "wrong-wrapper", "wrong-run-url", "wrong-exit"):
            with self.subTest(mutation=mutation):
                metadata = copy.deepcopy(self.meta)
                members = copy.deepcopy(base)
                row = members[receipt]
                state = members[summary]
                if mutation == "empty":
                    members.clear()
                elif mutation == "partial":
                    del members[receipt]
                elif mutation == "extra":
                    members["shards/other.json"] = row
                elif mutation == "cancelled":
                    state["gates"][0]["result"] = "cancelled"
                elif mutation == "failed":
                    row["gates"][0]["status"] = "fail"
                    row["summary"].update(passed=0, failed=1, overall_status="fail")
                elif mutation == "wrong-attempt":
                    row["metadata"]["environment"]["ci_run_attempt"] = 2
                elif mutation == "wrong-command":
                    row["gates"][0]["command"] = "cargo test --help"
                elif mutation == "wrong-subject":
                    row["metadata"]["git_sha"] = "0"*40
                elif mutation == "false-summary":
                    state["summary"]["non_success"] = 1
                elif mutation == "reordered":
                    state["selected_gates"].reverse()
                elif mutation == "wrong-run-url":
                    row["metadata"]["environment"]["ci_run_url"] += "2"
                elif mutation == "wrong-exit":
                    row["gates"][0]["exit_code"] = 1
                else:
                    state["gates"][0]["command"][3] = "other"
                self.write_zip(metadata["artifacts"][0], members)
                self.check(metadata, 1, "Unverified shard evidence")
        self.write_zip(self.meta["artifacts"][0], base)


if __name__ == "__main__":
    unittest.main()
