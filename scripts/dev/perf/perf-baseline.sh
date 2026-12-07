#!/usr/bin/env bash
# One-command emo performance baseline: size, startup, idle memory, mock e2e.
#
# The JSON report goes to stdout; the human-readable summary goes to stderr, so
# `perf-baseline.sh > baseline.json` keeps stdout parseable while still showing
# the summary on the terminal.
set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"

if ! command -v python3 >/dev/null 2>&1; then
    echo "perf-baseline: python3 is required" >&2
    exit 1
fi

exec python3 "$SCRIPT_DIR/perf_baseline.py" "$@"
