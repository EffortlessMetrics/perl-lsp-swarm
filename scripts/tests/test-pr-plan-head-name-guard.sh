#!/usr/bin/env bash
set -euo pipefail
# Preserve the existing self-test entry point for the trusted SHA-like branch route.
exec python3 scripts/ci/test_pr_plan_dispatch.py
