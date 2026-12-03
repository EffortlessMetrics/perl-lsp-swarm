#!/usr/bin/env python3
"""Format benchmark results for display.

Usage:
    ./format-results.py results.json              # Pretty print
    ./format-results.py results.json --markdown   # Markdown table
    ./format-results.py results.json --receipt    # Receipt format

Supports both the detailed format (with metadata/benchmarks structure)
and the simplified format (with results structure).
"""

import json
import re
import sys
import argparse
from datetime import datetime
from pathlib import Path
from typing import Dict, Any, Optional


def format_duration(ns: int) -> str:
    """Format nanoseconds as human-readable duration."""
    if ns < 1000:
        return f"{ns}ns"
    elif ns < 1_000_000:
        return f"{ns / 1000:.1f}us"
    elif ns < 1_000_000_000:
        return f"{ns / 1_000_000:.1f}ms"
    else:
        return f"{ns / 1_000_000_000:.2f}s"


def extract_mean_ns(bench_data: dict) -> Optional[int]:
    """Extract mean nanoseconds from benchmark data, handling both formats."""
    # Format 1: Direct mean_ns key (simplified format)
    if "mean_ns" in bench_data:
        return int(bench_data["mean_ns"])

    # Format 2: Nested mean.nanoseconds (detailed format)
    if "mean" in bench_data:
        mean = bench_data["mean"]
        if isinstance(mean, dict):
            if "nanoseconds" in mean:
                return int(mean["nanoseconds"])
            if "point_estimate" in mean:
                return int(mean["point_estimate"])

    return None


def extract_benchmarks(data: dict) -> Dict[str, Dict[str, Any]]:
    """Extract benchmark data from either format."""
    results = {}

    # Format 1: Simplified format with top-level "results"
    if "results" in data:
        for category, benchmarks in data["results"].items():
            if isinstance(benchmarks, dict):
                results[category] = {}
                for name, values in benchmarks.items():
                    if name.startswith("_"):
                        continue
                    if isinstance(values, dict):
                        results[category][name] = values

    # Format 2: Detailed format with "benchmarks"
    elif "benchmarks" in data:
        benchmarks = data["benchmarks"]
        for key, value in benchmarks.items():
            if isinstance(value, dict):
                # Check if this is a category
                if any(isinstance(v, dict) and ("mean" in v or "mean_ns" in v)
                       for v in value.values()):
                    results[key] = {}
                    for name, bench_data in value.items():
                        if isinstance(bench_data, dict) and ("mean" in bench_data or "mean_ns" in bench_data):
                            results[key][name] = bench_data
                # Or a flat benchmark
                elif "mean" in value or "mean_ns" in value:
                    if "other" not in results:
                        results["other"] = {}
                    results["other"][key] = value

    return results


def load_results(path: str) -> dict:
    """Load JSON results file."""
    with open(path) as f:
        return json.load(f)


def print_pretty(data: dict) -> None:
    """Pretty print benchmark results."""
    # Extract metadata
    timestamp = data.get("timestamp") or data.get("metadata", {}).get("date", "unknown")
    git_sha = data.get("git_sha") or data.get("metadata", {}).get("git_sha", "unknown")
    rust_version = (data.get("environment", {}).get("rust_version") or
                    data.get("metadata", {}).get("rust", {}).get("version", "unknown"))
    os_name = (data.get("environment", {}).get("os") or
               data.get("metadata", {}).get("machine", {}).get("os", "unknown"))

    print("=" * 60)
    print(f"Benchmark Results - {timestamp}")
    print("=" * 60)
    print()
    print(f"Git SHA:      {git_sha}")
    print(f"Rust Version: {rust_version}")
    print(f"OS:           {os_name}")
    print()

    results = extract_benchmarks(data)
    for category in sorted(results.keys()):
        benchmarks = results[category]
        print(f"\n{category.upper()}:")
        print("-" * 40)

        for name in sorted(benchmarks.keys()):
            values = benchmarks[name]
            ns = extract_mean_ns(values)
            if ns is not None:
                display = format_duration(ns)
                print(f"  {name:30s}  {display}")


def print_markdown(data: dict) -> None:
    """Print benchmark results as markdown table."""
    # Extract metadata
    timestamp = data.get("timestamp") or data.get("metadata", {}).get("date", "unknown")
    git_sha = data.get("git_sha") or data.get("metadata", {}).get("git_sha", "unknown")
    rust_version = (data.get("environment", {}).get("rust_version") or
                    data.get("metadata", {}).get("rust", {}).get("version", "unknown"))

    print("## Benchmark Results")
    print()
    print(f"- **Git SHA:** `{git_sha}`")
    print(f"- **Timestamp:** {timestamp}")
    print(f"- **Rust Version:** {rust_version}")
    print()

    results = extract_benchmarks(data)
    for category in sorted(results.keys()):
        benchmarks = results[category]
        print(f"### {category.title()}")
        print()
        print("| Benchmark | Time | Status |")
        print("|-----------|------|--------|")

        for name in sorted(benchmarks.keys()):
            values = benchmarks[name]
            ns = extract_mean_ns(values)
            if ns is not None:
                display = format_duration(ns)
                target = values.get("target_range", "-")
                meets = values.get("meets_target")
                status = "OK" if meets else ("FAIL" if meets is False else "-")
                print(f"| {name} | {display} | {status} |")

        print()


def comparison_evidence(outcome: str, report: Path, comparator: str, tee: str) -> str:
    """Describe the published comparison without trusting the tee exit status."""
    if outcome in ("skipped", "cancelled"):
        return outcome
    if comparator == "skipped" and outcome == "success" and not tee:
        return "skipped (no baseline)"
    if outcome != "success" or tee != "0":
        return "infrastructure failure (comparison step or logger failed)"

    if not nonempty_report(report):
        return "infrastructure failure (no readable comparison report)"
    try:
        text = re.sub(r"\x1b\[[0-9;]*m", "", report.read_text(encoding="utf-8"))
    except (OSError, UnicodeError):
        return "infrastructure failure (no readable comparison report)"

    # Bind every count to compare.py's final summary. A partial report or
    # timing name earlier in the log cannot establish a measured verdict.
    summary = re.search(
        r"^Summary\n=+\n\n  Regressions:[ \t]+([0-9]+)\n"
        r"  Improvements:[ \t]+([0-9]+)\n  Unchanged:[ \t]+([0-9]+)\n"
        r"(?:  Missing:[ \t]+([0-9]+)\n)?\n(STATUS: [^\n]+)\n?\Z", text, re.MULTILINE,
    )
    if summary is None:
        return "infrastructure failure (no complete comparison summary)"
    regressions, improvements, unchanged, missing = (int(count or "0") for count in summary.groups()[:4])
    footer = summary[5]
    if comparator == "0" and not regressions and not missing and footer == "STATUS: PASS":
        if improvements or unchanged:
            return "clean"
        return "inconclusive (no matched timings reported)"
    if comparator == "1" and regressions and footer == "STATUS: REGRESSION DETECTED":
        if missing:
            return f"measured regression ({missing} expected benchmark(s) missing)"
        return "measured regression"
    if comparator == "1" and not regressions and missing and footer == f"STATUS: INCOMPLETE ({missing} expected benchmark(s) missing)":
        return "incomplete (missing expected benchmarks)"
    return "infrastructure failure (comparison exit and final status do not establish a verdict)"


MEASURED_ALERTS = {"clean", "improved", "warning", "regression", "critical"}


def nonempty_report(path: Path) -> bool:
    try:
        return not path.is_symlink() and path.is_file() and path.stat().st_size > 0
    except OSError:
        return False


def alert_evidence(outcome: str, verdict: str, has_report: bool) -> str:
    if outcome in ("skipped", "cancelled"):
        return outcome
    if outcome == "failure" and verdict == "critical-gated" and has_report:
        return "critical"
    if outcome != "success":
        return "infrastructure failure (alert step failed)"
    if verdict == "skipped":
        return "skipped (no baseline)"
    if not has_report:
        return "infrastructure failure (no alert report)"
    if verdict == "inconclusive":
        return "inconclusive (no eligible matched timings)"
    if verdict in MEASURED_ALERTS:
        return verdict
    return "infrastructure failure (no alert verdict)"


def print_nightly_evidence(nightly_evidence, nightly_alert) -> bool:
    nightly_complete = True
    if nightly_evidence is not None:
        catalyst, compare_step, report, comparator, tee = nightly_evidence
        comparison = comparison_evidence(compare_step, Path(report), comparator, tee)
        print(f"  Catalyst gate:        {catalyst or 'unknown'}")
        print(f"  Baseline comparison:  {comparison}")
        if comparator and comparator != "skipped":
            print(f"  Comparator exit:      {comparator}")
        if tee:
            print(f"  Logger exit:          {tee}")
        if not nonempty_report(Path(report)):
            print(f"  Missing artifact:     {Path(report).name or 'comparison.txt'}")
        nightly_complete = catalyst == "success" and comparison in ("clean", "measured regression")

    if nightly_alert is not None:
        alert_step, verdict, report = nightly_alert
        has_report = nonempty_report(Path(report))
        alert = alert_evidence(alert_step, verdict, has_report)
        print(f"  Performance alert:    {alert}")
        if not has_report:
            print(f"  Missing artifact:     {Path(report).name or 'alert.md'}")
        nightly_complete = nightly_complete and alert in MEASURED_ALERTS

    return nightly_complete


def print_receipt(data: dict, nightly_evidence=None, nightly_alert=None) -> int:
    """Print benchmark results in receipt format.

    Returns the total benchmark count so callers can fail closed when it is
    zero -- a receipt that always prints "STATUS: COMPLETE" regardless of
    whether anything actually ran is a vacuous pass (#3979). Returns -1 when
    any category carries a runner failure marker, so a partial run can never
    read as complete (#17218).
    """
    # Extract metadata
    timestamp_raw = data.get("timestamp") or data.get("metadata", {}).get("date")
    if timestamp_raw:
        try:
            dt = datetime.fromisoformat(timestamp_raw.replace("Z", "+00:00"))
            timestamp = dt.strftime("%Y-%m-%d %H:%M:%S")
        except (ValueError, AttributeError):
            timestamp = timestamp_raw
    else:
        timestamp = datetime.now().strftime("%Y-%m-%d %H:%M:%S")

    git_sha = data.get("git_sha") or data.get("metadata", {}).get("git_sha", "unknown")
    version = data.get("version") or data.get("metadata", {}).get("version", "unknown")

    print("=" * 50)
    print(f"BENCHMARK RECEIPT - {timestamp}")
    print("=" * 50)
    print()
    print(f"Run ID:   bench-{datetime.now().strftime('%Y%m%d-%H%M%S')}")
    print(f"Git SHA:  {git_sha}")
    print(f"Version:  {version}")
    print()

    results = extract_benchmarks(data)
    total_benchmarks = 0
    passed = 0
    failed = 0

    for category in sorted(results.keys()):
        benchmarks = results[category]
        print(f"{category.upper()} BENCHMARKS:")
        for name in sorted(benchmarks.keys()):
            values = benchmarks[name]
            ns = extract_mean_ns(values)
            if ns is not None:
                display = format_duration(ns)
                meets = values.get("meets_target")
                status_char = ""
                if meets is True:
                    status_char = " [OK]"
                    passed += 1
                elif meets is False:
                    status_char = " [FAIL]"
                    failed += 1
                print(f"  {name:35s} {display:>10s}{status_char}")
                total_benchmarks += 1
        print()

    # Runner failure markers (#17218) live in the raw results beside the
    # extracted entries; surface them before the completeness verdict.
    failures = {}
    raw_results = data.get("results")
    if isinstance(raw_results, dict):
        for category, benchmarks in raw_results.items():
            if isinstance(benchmarks, dict) and benchmarks.get("_status") == "failed":
                failures[category] = benchmarks.get("_error", "unknown error")

    if failures:
        print("FAILED CATEGORIES:")
        for category in sorted(failures):
            print(f"  {category}: {failures[category]}")
        print()

    print("SUMMARY:")
    print(f"  Total benchmarks:  {total_benchmarks}")
    if passed > 0 or failed > 0:
        print(f"  Passed targets:    {passed}")
        print(f"  Failed targets:    {failed}")
    print()
    nightly_complete = print_nightly_evidence(nightly_evidence, nightly_alert)

    if failures:
        names = ", ".join(sorted(failures))
        print(f"STATUS: INCOMPLETE ({len(failures)} categories failed: {names})")
    elif total_benchmarks == 0:
        print("STATUS: INVALID (0 benchmarks -- vacuous run, see #3979)")
    elif not nightly_complete:
        print("STATUS: INCOMPLETE (nightly performance evidence)")
    else:
        print("STATUS: COMPLETE")
    print("=" * 50)

    if failures:
        return -1
    return total_benchmarks


def main():
    parser = argparse.ArgumentParser(description="Format benchmark results")
    parser.add_argument("file", help="JSON results file")
    parser.add_argument("--markdown", "-m", action="store_true",
                        help="Output as markdown")
    parser.add_argument("--receipt", "-r", action="store_true",
                        help="Output as receipt format")
    parser.add_argument("--nightly-evidence", nargs=5,
                        metavar=("CATALYST_OUTCOME", "COMPARE_OUTCOME", "COMPARISON_REPORT",
                                 "COMPARATOR_EXIT", "TEE_EXIT"),
                        help="Include nightly step outcomes and the comparison report in the receipt")
    parser.add_argument("--nightly-alert", nargs=3, metavar=("ALERT_OUTCOME", "ALERT_VERDICT", "ALERT_REPORT"),
                        help="Include the measured performance alert in the receipt")
    args = parser.parse_args()

    if args.receipt and not args.markdown:
        try:
            data = load_results(args.file)
            total_benchmarks = print_receipt(data, args.nightly_evidence, args.nightly_alert)
        except (OSError, ValueError, TypeError, AttributeError, OverflowError) as error:
            print(f"Could not read benchmark measurements from {args.file}: {error}", file=sys.stderr)
            if args.nightly_evidence:
                print("SUMMARY:")
                print("  Measurements:         unavailable")
                print_nightly_evidence(args.nightly_evidence, args.nightly_alert)
                print("STATUS: INCOMPLETE (unavailable measurements)")
            sys.exit(1)
        sys.exit(0 if total_benchmarks > 0 else 1)

    if not Path(args.file).exists():
        print(f"Error: File not found: {args.file}", file=sys.stderr)
        sys.exit(1)

    data = load_results(args.file)
    if args.markdown:
        print_markdown(data)
    else:
        print_pretty(data)


if __name__ == "__main__":
    main()
