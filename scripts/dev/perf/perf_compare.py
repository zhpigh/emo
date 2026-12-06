#!/usr/bin/env python3
"""Compare two emo performance baseline reports.

Every metric in the baseline is lower-is-better. With --max-regression-pct the
script acts as a regression gate and exits 2 when a metric grows past the
threshold, when a capability disappears, or when a metric is missing.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from perf_common import load_json

COMPARE_SCHEMA = "emo-perf-compare/1"
BINARY_NAMES = ("emo", "emo-mcp", "emo-daemon")
CAPABILITY_GROUPS = (
    "startup.emo_version",
    "startup.doctor_offline",
    "memory",
    "e2e",
)


def parse_args(argv):
    parser = argparse.ArgumentParser(
        prog="perf-compare.sh",
        description="Compare two emo perf-baseline JSON reports.",
    )
    parser.add_argument("baseline", help="baseline JSON report")
    parser.add_argument("candidate", help="candidate JSON report")
    parser.add_argument(
        "--format",
        choices=("text", "json"),
        default="text",
        help="output format (default: text)",
    )
    parser.add_argument(
        "--max-regression-pct",
        type=float,
        default=None,
        metavar="PCT",
        help="exit 2 when any lower-is-better metric grows by more than PCT",
    )
    return parser.parse_args(argv)


def add_metric(metrics, key, block, field, unit):
    value = block.get(field) if isinstance(block, dict) else None
    if value is None:
        return
    metrics[key] = {"value": value, "unit": unit}


def collect_metrics(report):
    metrics = {}

    binaries = report.get("binaries") or {}
    for name in BINARY_NAMES:
        info = binaries.get(name) or {}
        value = info.get("bytes")
        if value is not None:
            metrics[f"size.{name}.bytes"] = {"value": value, "unit": "bytes"}

    startup = report.get("startup") or {}
    for group, prefix in (
        ("emo_version", "startup.emo_version"),
        ("doctor_offline", "startup.doctor_offline"),
    ):
        block = startup.get(group) or {}
        if not block.get("supported"):
            continue
        for field in ("min_ms", "median_ms", "p95_ms"):
            add_metric(metrics, f"{prefix}.{field}", block, field, "ms")

    memory = report.get("memory") or {}
    if memory.get("supported"):
        for field in ("min", "median", "p95"):
            add_metric(metrics, f"memory.daemon_idle_rss_kib.{field}", memory, field, "KiB")

    e2e = report.get("e2e") or {}
    if e2e.get("supported"):
        for leg in ("send_ack", "recv", "roundtrip"):
            block = e2e.get(leg) or {}
            for field in ("min_ms", "median_ms", "p95_ms"):
                add_metric(metrics, f"e2e.{leg}.{field}", block, field, "ms")
    return metrics


def support_map(report):
    groups = report.get("supported_groups") or {}
    return {group: bool(groups.get(group)) for group in CAPABILITY_GROUPS}


def compare_metric(base, candidate, tolerance):
    if base is None or candidate is None:
        return {
            "baseline": base,
            "candidate": candidate,
            "delta": None,
            "pct": None,
            "status": "missing",
        }
    delta = candidate - base
    if base == 0:
        pct = 0.0 if candidate == 0 else None
    else:
        pct = delta / base * 100.0
    if delta < 0:
        status = "improved"
    elif delta == 0:
        status = "unchanged"
    else:
        status = "worse"
    if tolerance is not None and (pct is None or pct > tolerance) and delta > 0:
        status = "regressed"
    return {
        "baseline": base,
        "candidate": candidate,
        "delta": delta,
        "pct": pct,
        "status": status,
    }


def format_value(value, unit):
    if value is None:
        return "n/a"
    if unit == "ms":
        return f"{value:,.3f}"
    return f"{value:,}"


def format_pct(pct):
    if pct is None:
        return "n/a"
    return f"{pct:+.2f}%"


def format_delta(delta, unit):
    if delta is None:
        return "n/a"
    if unit == "ms":
        return f"{delta:+,.3f}"
    return f"{delta:+,}"


def summarize_source(report, path):
    return {
        "path": str(path),
        "generated_at": report.get("generated_at"),
        "label": report.get("label"),
        "git_head": (report.get("git") or {}).get("head"),
        "complete": report.get("complete"),
    }


def main(argv):
    args = parse_args(argv)
    try:
        baseline = load_json(Path(args.baseline))
        candidate = load_json(Path(args.candidate))
    except (OSError, json.JSONDecodeError) as error:
        print(f"perf-compare: could not read report: {error}", file=sys.stderr)
        return 1

    base_metrics = collect_metrics(baseline)
    cand_metrics = collect_metrics(candidate)
    all_keys = sorted(set(base_metrics) | set(cand_metrics))

    rows = []
    regressions = []
    missing = []
    for key in all_keys:
        base = base_metrics.get(key)
        cand = cand_metrics.get(key)
        if base is None:
            # A metric that only the candidate measures is a new capability,
            # not a regression.
            rows.append(
                {
                    "metric": key,
                    "unit": cand.get("unit") or "",
                    "baseline": None,
                    "candidate": cand.get("value"),
                    "delta": None,
                    "pct": None,
                    "status": "new",
                }
            )
            continue
        unit = base.get("unit") or (cand or {}).get("unit") or ""
        result = compare_metric(
            base.get("value"),
            cand.get("value") if cand is not None else None,
            args.max_regression_pct,
        )
        row = {"metric": key, "unit": unit, **result}
        rows.append(row)
        if result["status"] == "missing":
            missing.append(key)
        if result["status"] == "regressed":
            regressions.append(key)

    base_support = support_map(baseline)
    cand_support = support_map(candidate)
    lost_capabilities = [
        group
        for group in CAPABILITY_GROUPS
        if base_support.get(group) and not cand_support.get(group)
    ]

    gate_failed = bool(
        args.max_regression_pct is not None
        and (regressions or lost_capabilities or missing)
    )
    result = {
        "schema": COMPARE_SCHEMA,
        "baseline": summarize_source(baseline, args.baseline),
        "candidate": summarize_source(candidate, args.candidate),
        "max_regression_pct": args.max_regression_pct,
        "metrics": rows,
        "regressions": regressions,
        "lost_capabilities": lost_capabilities,
        "missing_metrics": missing,
        "ok": not gate_failed,
    }

    if args.format == "json":
        json.dump(result, sys.stdout, indent=2)
        sys.stdout.write("\n")
    else:
        print_text(result)
    return 2 if gate_failed else 0


def print_text(result):
    base = result["baseline"]
    cand = result["candidate"]
    print("emo perf compare")
    print(
        f"  baseline:  {base['generated_at']} {base['git_head']}"
        + (f" [{base['label']}]" if base.get("label") else "")
    )
    print(
        f"  candidate: {cand['generated_at']} {cand['git_head']}"
        + (f" [{cand['label']}]" if cand.get("label") else "")
    )
    if result["max_regression_pct"] is not None:
        print(f"  gate:      +{result['max_regression_pct']:g}% max regression")
    print()
    header = (
        f"{'metric':44} {'baseline':>14} {'candidate':>14} "
        f"{'delta':>14} {'change':>10}  status"
    )
    print(header)
    print("-" * len(header))
    for row in result["metrics"]:
        print(
            f"{row['metric']:44} "
            f"{format_value(row['baseline'], row['unit']):>14} "
            f"{format_value(row['candidate'], row['unit']):>14} "
            f"{format_delta(row['delta'], row['unit']):>14} "
            f"{format_pct(row['pct']):>10}  {row['status']}"
        )
    if result["lost_capabilities"]:
        print()
        print("  lost capabilities: " + ", ".join(result["lost_capabilities"]))
    if result["missing_metrics"]:
        print()
        print("  missing metrics: " + ", ".join(result["missing_metrics"]))
    print()
    if result["max_regression_pct"] is None:
        print("  result: report only (no gate requested)")
    elif result["ok"]:
        print("  result: PASS")
    else:
        print("  result: FAIL")
        if result["regressions"]:
            print("  regressions: " + ", ".join(result["regressions"]))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
