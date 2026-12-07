#!/usr/bin/env bash
# Compare two perf-baseline JSON reports and optionally gate on regressions.
set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"

if ! command -v python3 >/dev/null 2>&1; then
    echo "perf-compare: python3 is required" >&2
    exit 1
fi

exec python3 "$SCRIPT_DIR/perf_compare.py" "$@"
