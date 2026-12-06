#!/usr/bin/env bash
# Synthetic-data regression tests for scripts/dev/perf/.
#
# These tests never run cargo, a benchmark, or the emo binaries. They build
# schema-v2 reports in temporary directories and exercise comparison, gating,
# metric-contract, provenance, and path-sanitization behavior.
set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"

if ! command -v python3 >/dev/null 2>&1; then
    echo "test-perf-scripts: python3 is required" >&2
    exit 1
fi

exec python3 "$SCRIPT_DIR/test_perf_scripts.py" "$@"
