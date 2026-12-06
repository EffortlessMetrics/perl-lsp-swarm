#!/usr/bin/env python3
"""Execute the privileged retry workflow's Bash with data-only API fixtures."""

import os
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import textwrap
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = Path(os.environ.get("RIPR_RETRY_WORKFLOW", ROOT / ".github/workflows/ripr-infra-retry.yml"))
SOURCE_SHA = "1" * 40
TARGET = "example/target"
LANE = "ripr+ on GitHub Hosted"


def production_script():
    lines = WORKFLOW.read_text(encoding="utf-8").splitlines()
    starts = [i for i, line in enumerate(lines) if line == "        run: |"]
    if len(starts) != 1:
        raise AssertionError("expected one exact production Bash step")
    script = []
    for line in lines[starts[0] + 1:]:
        if line.strip() and not line.startswith("          "):
            break
        script.append(line[10:] if line.strip() else "")
    return "\n".join(script) + "\n"


FAKE_GH = r'''#!/usr/bin/env bash
set -euo pipefail
request="$*"
printf '%s\n' "$request" >> "$CALLS"
endpoint=""
for arg in "$@"; do
  if [[ "$arg" == repos/* ]]; then endpoint="$arg"; break; fi
done
selector="" method=GET
while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --jq) selector="$2"; shift 2 ;;
    -X) method="$2"; shift 2 ;;
    *) shift ;;
  esac
done
case "$endpoint" in
  "repos/$GITHUB_REPOSITORY/actions/runs/$RUN_ID/artifacts?per_page=100")
    printf '%s' "$ARTIFACT_LIST" | jq -r "$selector" ;;
  "repos/$GITHUB_REPOSITORY/actions/artifacts/123/zip")
    cat "$CLASSIFICATION_ZIP" ;;
  "repos/$GITHUB_REPOSITORY/actions/runs/$RUN_ID/attempts/$RUN_ATTEMPT/jobs?per_page=100")
    printf '%s\t%s\n' "$LIVE_JOB_ID" "$LIVE_JOB_NAME" ;;
  "repos/$GITHUB_REPOSITORY/actions/runs/$RUN_ID")
    printf '%s\n' "$LIVE_STATE" ;;
  "repos/$GITHUB_REPOSITORY/actions/runs/$RUN_ID/rerun-failed-jobs")
    [[ "$method" == POST ]] || exit 91
    printf 'POST\n' >> "$POSTS" ;;
  *) printf 'unexpected fixture endpoint\n' >&2; exit 92 ;;
esac
'''


class RetryWorkflowTests(unittest.TestCase):
    def test_production_environment_uses_event_source_identity(self):
        lines = WORKFLOW.read_text(encoding="utf-8").splitlines()
        run = lines.index("        run: |")
        env = max(i for i, line in enumerate(lines[:run]) if line == "        env:")
        bindings = dict(line.strip().split(": ", 1) for line in lines[env + 1:run])
        for name, field in (("HEAD_SHA", "head_sha"), ("SOURCE_EVENT", "event")):
            with self.subTest(name=name):
                self.assertEqual(bindings[name], "${{ github.event.workflow_run." + field + " }}")

    def exercise(self, *, retry, source_event="push",
                 attempt="1", classification="infra-no-proof", gate_run="987",
                 gate_attempt="1", gate_head=SOURCE_SHA, job_id="456", job_name=LANE,
                 live_state="1 completed", artifact_id="123", missing_file=False,
                 event_head=SOURCE_SHA, artifact_name="ripr-gate-classification"):
        with tempfile.TemporaryDirectory(prefix="ripr-retry-proof-") as directory:
            work = Path(directory)
            bindir = work / "bin"
            bindir.mkdir()
            gh = bindir / "gh"
            gh.write_text(FAKE_GH, encoding="utf-8", newline="\n")
            gh.chmod(0o755)
            script = work / "retry.sh"
            script.write_text(production_script(), encoding="utf-8", newline="\n")
            archive = work / "classification.zip"
            fields = (f"classification={classification}\nhead_sha={gate_head}\n"
                      f"run_id={gate_run}\nrun_attempt={gate_attempt}\n"
                      f"lane_name={LANE}\nlane_job_id=456\n")
            with zipfile.ZipFile(archive, "w") as fixture:
                fixture.writestr("missing.env" if missing_file else "ripr-gate-classification.env", fields)
            summary = work / "summary"
            calls = work / "calls"
            posts = work / "posts"
            env = os.environ.copy()
            env.update({
                "PATH": str(bindir) + os.pathsep + env.get("PATH", ""),
                "GITHUB_REPOSITORY": TARGET, "GH_TOKEN": "fixture-only",
                "GITHUB_STEP_SUMMARY": str(summary), "RUN_ID": "987",
                "RUN_ATTEMPT": attempt, "HEAD_SHA": event_head,
                "SOURCE_EVENT": source_event,
                "ARTIFACT_LIST": json.dumps({"artifacts": [{"id": artifact_id, "name": artifact_name}]
                                             if artifact_id else []}),
                "LIVE_JOB_ID": job_id, "LIVE_JOB_NAME": job_name,
                "LIVE_STATE": live_state, "CLASSIFICATION_ZIP": str(archive),
                "CALLS": str(calls), "POSTS": str(posts),
                "TMPDIR": str(work),
            })
            bash = (r"C:\Program Files\Git\bin\bash.exe" if os.name == "nt"
                    else shutil.which("bash"))
            self.assertTrue(bash, "Bash is required for the production seam")
            result = subprocess.run([bash, "--noprofile", "--norc", str(script)],
                                    env=env, capture_output=True, text=True, timeout=15)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            observed = posts.read_text().splitlines() if posts.exists() else []
            self.assertEqual(observed, ["POST"] if retry else [], result.stdout + result.stderr)
            return (calls.read_text() if calls.exists() else "",
                    summary.read_text() if summary.exists() else "", result.stdout)

    def test_disallowed_events_never_read_artifacts_or_write(self):
        for event in ("pull_request", "pull_request_target", "merge_group", "", "unknown"):
            with self.subTest(event=event):
                calls, _, _ = self.exercise(retry=False, source_event=event)
                self.assertEqual(calls, "")

    def test_only_maintenance_events_can_allocate_retry_worker(self):
        job = WORKFLOW.read_text().split("\n  retry-on-eviction:\n", 1)[1]
        condition = job.split("\n    if: >-\n", 1)[1].split("\n    runs-on:", 1)[0]
        self.assertEqual(" ".join(condition.split()), (
            "github.event.workflow_run.conclusion == 'failure' && "
            "(github.event.workflow_run.event == 'push' || "
            "github.event.workflow_run.event == 'workflow_dispatch' || "
            "github.event.workflow_run.event == 'schedule')"
        ))
        for event in ("push", "workflow_dispatch", "schedule"):
            with self.subTest(event=event):
                self.exercise(retry=True, source_event=event)

    def test_qualification_artifacts_preserve_diagnostics_without_arming_stock_retry(self):
        source = (ROOT / ".github/workflows/ripr.yml").read_text()
        upload = source.split("      - name: Upload gate classification\n", 1)[1].split("\n      - name:", 1)[0]
        expected = "${{ (github.event_name == 'push' || github.event_name == 'workflow_dispatch' || github.event_name == 'schedule') && 'ripr-gate-classification' || 'ripr-qualification-gate-classification' }}"
        self.assertIn("          name: " + expected + "\n", upload)
        self.assertIn("          path: ripr-gate-classification.env", upload)
        calls, _, _ = self.exercise(retry=False, artifact_name="ripr-qualification-gate-classification")
        self.assertEqual(len(calls.splitlines()), 1)
        self.assertIn("actions/runs/987/artifacts?", calls)

    def test_eviction_publishes_the_recovery_for_its_event(self):
        # These are the production reporter and the classification writer it invokes.
        source = (ROOT / ".github/workflows/ripr.yml").read_text()
        functions = []
        for name in ("write_gate_classification", "report_lane_failure"):
            start = source.index(f"          {name}() {{\n")
            end = source.index("\n          }\n", start) + len("\n          }")
            functions.append(textwrap.dedent(source[start:end]))
        script = "\n".join(functions) + "\nreport_lane_failure eviction\n"
        for event, phrase in (("pull_request", "Remove the old boot label"),
                              ("merge_group", "Re-run all jobs"),
                              ("push", "gh run rerun 987 --failed"),
                              ("workflow_dispatch", "gh run rerun 987 --failed"),
                              ("", "Source event unrecognized")):
            with self.subTest(event=event), tempfile.TemporaryDirectory() as tmp:
                summary = Path(tmp) / "summary"
                env = dict(os.environ, GITHUB_EVENT_NAME=event, GITHUB_SHA=SOURCE_SHA,
                           GITHUB_RUN_ID="987", GITHUB_RUN_ATTEMPT="1", GITHUB_STEP_SUMMARY=str(summary),
                           lane_class="infra-no-proof", lane_name=LANE, lane_job_id="456",
                           lane_evidence_source="fixture")
                bash = (r"C:\Program Files\Git\bin\bash.exe" if os.name == "nt" else shutil.which("bash"))
                result = subprocess.run([bash, "-eu", "-c", script], cwd=tmp, env=env,
                                        capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, 1, result.stderr)
                for output in (result.stdout, summary.read_text()):
                    self.assertIn(phrase, output)
                    if event in ("pull_request", "merge_group", ""):
                        self.assertNotIn("--failed", output)
                self.assertIn("classification=infra-no-proof",
                              (Path(tmp) / "ripr-gate-classification.env").read_text())

    def test_maintenance_receipt_is_bound_to_the_exact_event_head(self):
        for source, classified in [("", SOURCE_SHA), ("0" * 40, "0" * 40), (SOURCE_SHA, "2" * 40)]:
            with self.subTest(source=source, classified=classified):
                self.exercise(retry=False, event_head=source, gate_head=classified)

    def test_retry_bound_and_duplicate_delivery_remain(self):
        for kwargs in ({"attempt": "2"}, {"live_state": "2 completed"},
                       {"live_state": "1 in_progress"}):
            with self.subTest(kwargs=kwargs):
                self.exercise(retry=False, **kwargs)

    def test_classifier_and_receipt_identity_remain_authoritative(self):
        for kwargs in ({"classification": "ripr-failure"}, {"gate_run": "986"},
                       {"gate_attempt": "2"}, {"gate_head": "invalid"},
                       {"job_id": "457"}, {"job_name": "another lane"},
                       {"artifact_id": ""}, {"missing_file": True}):
            with self.subTest(kwargs=kwargs):
                self.exercise(retry=False, **kwargs)


if __name__ == "__main__":
    unittest.main()
