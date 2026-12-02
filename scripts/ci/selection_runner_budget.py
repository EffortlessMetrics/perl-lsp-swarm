"""Bind the Platform Overrides Linux classifier's storage budget to its real Cargo request."""
import json
from pathlib import Path
import platform
import sys


def runner_budget(status, preflight):
    prefix = "cargo-admitted preflight: "
    reports = [json.loads(line[len(prefix):]) for line in preflight.splitlines()
               if line.startswith(prefix)]
    if len(reports) != 1:
        raise ValueError("missing unique Cargo admission preflight")
    report = reports[0]
    observation = report.get("observation") or {}
    capacity_only = (observation.get("shortfall_bytes", 0) > 0
                     or observation.get("pct_shortfall_bytes", 0) > 0)
    if (status, report["verdict"]) != (0, "PASS") and not (
            (status, report["verdict"]) == (75, "DENY") and capacity_only):
        raise ValueError(report.get("reason", "preflight failed"))
    scope = report["scope"]
    if (platform.machine(), scope["platform"], scope["jobs"]) != ("x86_64", "linux", 2):
        raise ValueError("budget requires the measured two-job x86-64 Linux classifier")
    # #19580: ~303 MB whole-volume decrease on a cold compiler build with
    # 13 package downloads and 286 MB retained outputs. Allow 4 GiB for new
    # downloads, compiler and temporary files, plus 8 GiB left available.
    return {"schema_version": 1, "scope": scope, "reserve_bytes": 8 * 1024**3,
            "expected_growth_bytes": 4 * 1024**3,
            "basis": "#19580 Linux Platform Overrides locked classifier, two jobs, incremental off"}


if __name__ == "__main__":
    status, source, destination = sys.argv[1:]
    preflight = Path(source).read_text()
    try:
        budget = runner_budget(int(status), preflight)
    except (KeyError, TypeError, ValueError) as error:
        sys.stderr.write(preflight)
        sys.exit(f"bootstrap-selection: {error}")
    Path(destination).write_text(json.dumps(budget))
