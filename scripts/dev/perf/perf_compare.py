#!/usr/bin/env python3
"""Compare two emo performance baseline reports.

Every metric in the baseline is lower-is-better. With --max-regression-pct the
script acts as a regression gate and exits 2 when a metric grows past the
threshold, a capability disappears, a metric is missing, or either report is
incomplete.

Metric semantics are enforced by ``metric_contract`` and by checking the shape
of every supported group. A report with old metric names, a different contract,
or a claimed same-message round trip is refused with exit 1 instead of being
silently mapped onto a different measurement.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from perf_common import (
    METRIC_CONTRACT,
    SCHEMA,
    artifact_set_sha256,
    load_json,
    sha256_file,
    short_sha,
)

COMPARE_SCHEMA = "emo-perf-compare/2"
BINARY_NAMES = ("emo", "emo-mcp", "emo-daemon", "emo-verify-fixture")
CAPABILITY_GROUPS = (
    "startup.emo_version",
    "startup.doctor_offline",
    "memory",
    "e2e",
)
TIMING_FIELDS = ("min_ms", "median_ms", "p95_ms")
RSS_FIELDS = ("min", "median", "p95")
E2E_LEGS = ("send_ack", "inbound_read", "two_leg_sum")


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
    parser.add_argument(
        "--include-local-paths",
        action="store_true",
        help="include report paths in the output (not for commits)",
    )
    return parser.parse_args(argv)


def validate_report(report, role):
    """Reject reports whose metrics cannot be compared semantically."""
    errors = []
    if report.get("schema") != SCHEMA:
        errors.append(
            f"schema is {report.get('schema')!r}, expected {SCHEMA!r}"
        )
    if report.get("metric_contract") != METRIC_CONTRACT:
        errors.append(
            "metric_contract is "
            f"{report.get('metric_contract')!r}, expected {METRIC_CONTRACT!r}"
        )
    completion = report.get("completion")
    if not isinstance(completion, dict):
        errors.append("missing completion block")
        completion = {}
    if not isinstance(completion.get("complete"), bool):
        errors.append("completion.complete must be a boolean")
    groups = completion.get("required_groups")
    if not isinstance(groups, dict):
        errors.append("missing completion.required_groups")
        groups = {}
    for group in CAPABILITY_GROUPS:
        if group not in groups:
            errors.append(f"completion.required_groups is missing {group}")
    if groups:
        expected_complete = all(
            groups.get(group) == "supported" for group in CAPABILITY_GROUPS
        )
        if completion.get("complete") is not expected_complete:
            errors.append(
                "completion.complete disagrees with completion.required_groups"
            )

    artifacts = report.get("artifacts")
    if not isinstance(artifacts, dict):
        errors.append("missing artifacts block")
        artifacts = {}
    for name in BINARY_NAMES:
        info = artifacts.get(name)
        if not isinstance(info, dict):
            errors.append(f"artifacts is missing {name}")
            continue
        if name in ("emo", "emo-mcp", "emo-daemon") and not info.get("exists"):
            errors.append(f"required artifact {name} is missing")
        if info.get("exists") and not info.get("sha256"):
            errors.append(f"artifact {name} has no sha256")
    if artifacts and report.get("artifact_set_sha256") != artifact_set_sha256(artifacts):
        errors.append("artifact_set_sha256 does not match the per-artifact hashes")

    startup = report.get("startup") or {}
    for group in ("emo_version", "doctor_offline"):
        block = startup.get(group) or {}
        if block.get("status") == "supported":
            for field in TIMING_FIELDS:
                if field not in block:
                    errors.append(f"startup.{group} is missing {field}")
    memory = report.get("memory") or {}
    if memory.get("status") == "supported":
        for field in RSS_FIELDS:
            if field not in memory:
                errors.append(f"memory is missing {field}")
    e2e = report.get("e2e") or {}
    if e2e.get("status") == "supported":
        if e2e.get("same_message_roundtrip") is not False:
            errors.append(
                "e2e.same_message_roundtrip must be false: the fixture's "
                "send_ack and inbound_read legs do not observe the same message"
            )
        for leg in E2E_LEGS:
            block = e2e.get(leg) or {}
            for field in TIMING_FIELDS:
                if field not in block:
                    errors.append(f"e2e.{leg} is missing {field}")
    if errors:
        return [f"{role}: {error}" for error in errors]
    return []


def add_metric(metrics, key, block, field, unit):
    value = block.get(field) if isinstance(block, dict) else None
    if value is None:
        return
    metrics[key] = {"value": value, "unit": unit}


def collect_metrics(report):
    metrics = {}

    artifacts = report.get("artifacts") or {}
    for name in BINARY_NAMES:
        info = artifacts.get(name) or {}
        value = info.get("bytes") if info.get("exists") else None
        if value is not None:
            metrics[f"size.{name}.bytes"] = {"value": value, "unit": "bytes"}

    startup = report.get("startup") or {}
    for group, prefix in (
        ("emo_version", "startup.emo_version"),
        ("doctor_offline", "startup.doctor_offline"),
    ):
        block = startup.get(group) or {}
        if block.get("status") != "supported":
            continue
        for field in TIMING_FIELDS:
            add_metric(metrics, f"{prefix}.{field}", block, field, "ms")

    memory = report.get("memory") or {}
    if memory.get("status") == "supported":
        for field in RSS_FIELDS:
            add_metric(
                metrics, f"memory.daemon_idle_rss_kib.{field}", memory, field, "KiB"
            )

    e2e = report.get("e2e") or {}
    if e2e.get("status") == "supported":
        for leg in E2E_LEGS:
            block = e2e.get(leg) or {}
            for field in TIMING_FIELDS:
                add_metric(metrics, f"e2e.{leg}.{field}", block, field, "ms")
    return metrics


def support_map(report):
    groups = (report.get("completion") or {}).get("required_groups") or {}
    return {group: groups.get(group) == "supported" for group in CAPABILITY_GROUPS}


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


def summarize_source(report, path, include_paths):
    summary = {
        "report_sha256": sha256_file(Path(path)),
        "generated_at": report.get("generated_at"),
        "label": report.get("label"),
        "scripts_head": (report.get("scripts_checkout") or {}).get("head"),
        "bin_dir_label": (report.get("bin_dir") or {}).get("label"),
        "artifact_set_sha256": report.get("artifact_set_sha256"),
        "complete": (report.get("completion") or {}).get("complete"),
    }
    if include_paths:
        summary["path"] = str(path)
    return summary


def main(argv):
    args = parse_args(argv)
    try:
        baseline = load_json(Path(args.baseline))
    except (OSError, json.JSONDecodeError):
        print("perf-compare: could not read baseline report", file=sys.stderr)
        return 1
    try:
        candidate = load_json(Path(args.candidate))
    except (OSError, json.JSONDecodeError):
        print("perf-compare: could not read candidate report", file=sys.stderr)
        return 1

    errors = validate_report(baseline, "baseline") + validate_report(
        candidate, "candidate"
    )
    if errors:
        print("perf-compare: incompatible reports; refusing to compare:", file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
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

    baseline_complete = bool((baseline.get("completion") or {}).get("complete"))
    candidate_complete = bool((candidate.get("completion") or {}).get("complete"))
    incomplete = not (baseline_complete and candidate_complete)

    gate_failed = bool(
        args.max_regression_pct is not None
        and (regressions or lost_capabilities or missing or incomplete)
    )
    result = {
        "schema": COMPARE_SCHEMA,
        "baseline": summarize_source(baseline, args.baseline, args.include_local_paths),
        "candidate": summarize_source(
            candidate, args.candidate, args.include_local_paths
        ),
        "artifact_identity": {
            "same_artifact_set": baseline.get("artifact_set_sha256")
            == candidate.get("artifact_set_sha256"),
        },
        "complete": {
            "baseline": baseline_complete,
            "candidate": candidate_complete,
        },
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
        f"  baseline:  {base['generated_at']} {base['scripts_head']}"
        + (f" [{base['label']}]" if base.get("label") else "")
        + f" bin={base['bin_dir_label'] or 'unknown'}"
        + f" artifacts={short_sha(base['artifact_set_sha256'])}"
        + f" complete={base['complete']}"
    )
    print(
        f"  candidate: {cand['generated_at']} {cand['scripts_head']}"
        + (f" [{cand['label']}]" if cand.get("label") else "")
        + f" bin={cand['bin_dir_label'] or 'unknown'}"
        + f" artifacts={short_sha(cand['artifact_set_sha256'])}"
        + f" complete={cand['complete']}"
    )
    print(
        "  artifacts: "
        + ("same set" if result["artifact_identity"]["same_artifact_set"] else "different sets")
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
    if not result["complete"]["baseline"] or not result["complete"]["candidate"]:
        print()
        print(
            "  incomplete reports: "
            f"baseline={result['complete']['baseline']} "
            f"candidate={result['complete']['candidate']}"
        )
    print()
    if result["max_regression_pct"] is None:
        print("  result: report only (no gate requested)")
    elif result["ok"]:
        print("  result: PASS")
    else:
        print("  result: FAIL")
        if result["regressions"]:
            print("  regressions: " + ", ".join(result["regressions"]))
        if not result["complete"]["baseline"] or not result["complete"]["candidate"]:
            print("  reason: an incomplete report cannot pass a regression gate")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
