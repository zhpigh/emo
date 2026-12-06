#!/usr/bin/env python3
"""Focused synthetic-data tests for the perf baseline scripts.

These tests never run a benchmark, cargo, or the emo binaries. They construct
synthetic schema-v2 reports in temporary files and exercise the comparison,
gating, metric-contract, provenance, and path-sanitization code.
"""

from __future__ import annotations

import copy
import hashlib
import io
import json
import os
import socket
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

import perf_baseline
import perf_common
import perf_compare

REPO_ROOT = Path(__file__).resolve().parents[3]
TESTDATA = Path(__file__).resolve().parent / "testdata"
HASH_A = "a" * 64
HASH_B = "b" * 64
HASH_C = "c" * 64
HASH_F = "f" * 64


def artifact(label, role, sha256, size, exists=True):
    return {
        "label": label,
        "role": role,
        "exists": exists,
        "bytes": size if exists else None,
        "sha256": sha256 if exists else None,
        "mtime_utc": "2026-01-01T00:00:00Z" if exists else None,
        "mtime_epoch": 0.0 if exists else None,
    }


def timing(value):
    return {
        "count": 10,
        "samples_ms": [value] * 10,
        "min_ms": value,
        "median_ms": value,
        "p95_ms": value,
        "max_ms": value,
        "exit_codes": [0] * 10,
        "nonzero_exit_runs": [],
    }


def doctor_probe(supported):
    return {
        "method": "help probe plus isolated actual invocation",
        "help_lists_offline": supported,
        "help_exit_code": 0,
        "help_probe_ms": 1.0,
        "actual_exit_code": 2 if supported else 2,
        "actual_probe_ms": 1.0,
        "actual_stderr_category": "none" if supported else "unexpected-argument",
        "classification": "supported" if supported else "unsupported-flag",
        "offline_isolation": {
            "minimal_env": True,
            "daemon_binary_blocked": True,
            "mcp_binary_blocked": True,
            "network_proxy_blocked": True,
            "emo_home_entries_after": 0,
            "socket_created": False,
            "isolated": True,
        },
    }


def make_report(doctor_supported=True, memory_supported=True, e2e_supported=True):
    artifacts = {
        "emo": artifact("emo", "cli", HASH_A, 1000),
        "emo-mcp": artifact("emo-mcp", "mcp", HASH_B, 2000),
        "emo-daemon": artifact("emo-daemon", "daemon", HASH_C, 3000),
        "emo-verify-fixture": artifact("emo-verify-fixture", "mock-fixture", HASH_F, 4000),
    }
    groups = {
        "startup.emo_version": "supported",
        "startup.doctor_offline": "supported" if doctor_supported else "unsupported",
        "memory": "supported" if memory_supported else "unsupported",
        "e2e": "supported" if e2e_supported else "unsupported",
    }
    complete = all(status == "supported" for status in groups.values())
    completion = {
        "complete": complete,
        "required_groups": groups,
        "unsupported": [
            group for group, status in groups.items() if status == "unsupported"
        ],
        "skipped": [],
        "failed": [],
    }
    if doctor_supported:
        doctor = {
            "supported": True,
            "status": "supported",
            "command": ["emo", "doctor", "--offline"],
            **timing(4.0),
            "probe": doctor_probe(True),
        }
    else:
        doctor = {
            "supported": False,
            "status": "unsupported",
            "command": ["emo", "doctor", "--offline"],
            "reason": "actual invocation rejected --offline",
            "probe": doctor_probe(False),
        }
    if memory_supported:
        memory = {
            "supported": True,
            "status": "supported",
            "count": 15,
            "samples": [100] * 15,
            "min": 100,
            "median": 100,
            "p95": 100,
            "max": 100,
            "unit": "KiB",
        }
    else:
        memory = {
            "supported": False,
            "status": "unsupported",
            "reason": "synthetic unsupported memory",
        }
    if e2e_supported:
        fixture = artifacts["emo-verify-fixture"]
        e2e = {
            "supported": True,
            "status": "supported",
            "mode": "mock-fake-channel",
            "same_message_roundtrip": False,
            "definition": "independent legs",
            "samples": 10,
            "failed_runs": 0,
            "exit_codes": [{"send": 0, "recv": 0}] * 10,
            "fixture": fixture,
            "send_ack": timing(5.0),
            "inbound_read": timing(5.0),
            "two_leg_sum": timing(10.0),
        }
    else:
        e2e = {
            "supported": False,
            "status": "unsupported",
            "reason": "synthetic unsupported e2e",
            "same_message_roundtrip": False,
            "fixture": artifacts["emo-verify-fixture"],
        }
    return {
        "schema": perf_common.SCHEMA,
        "metric_contract": perf_common.METRIC_CONTRACT,
        "kind": "baseline",
        "label": "synthetic",
        "generated_at": "2026-01-01T00:00:00Z",
        "scripts_checkout": {
            "head": "1" * 40,
            "branch": "synthetic-branch",
            "dirty": False,
        },
        "bin_dir": {"label": "target/release", "external": False},
        "artifacts": artifacts,
        "artifact_set_sha256": perf_common.artifact_set_sha256(artifacts),
        "artifact_provenance": {
            "status": "unknown",
            "reason": "synthetic no trusted build metadata",
            "version_output": "emo 0.1.0",
            "version_exit_code": 0,
        },
        "machine": {"arch": "arm64", "os": "synthetic", "cpu_count": 8},
        "startup": {
            "emo_version": {
                "supported": True,
                "status": "supported",
                "command": ["emo", "--version"],
                **timing(2.0),
            },
            "doctor_offline": doctor,
        },
        "memory": memory,
        "e2e": e2e,
        "complete": complete,
        "completion": completion,
        "notes": ["synthetic"],
    }


class CompareTests(unittest.TestCase):
    def run_compare(self, baseline, candidate, *extra):
        with tempfile.TemporaryDirectory() as tmp:
            base_path = Path(tmp) / "baseline.json"
            cand_path = Path(tmp) / "candidate.json"
            base_path.write_text(json.dumps(baseline), encoding="utf-8")
            cand_path.write_text(json.dumps(candidate), encoding="utf-8")
            out = io.StringIO()
            err = io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                code = perf_compare.main(
                    [str(base_path), str(cand_path), *extra]
                )
        return code, out.getvalue(), err.getvalue()

    def test_identical_complete_reports_pass_gate(self):
        report = make_report()
        code, out, _err = self.run_compare(
            report, report, "--max-regression-pct", "5"
        )
        self.assertEqual(code, 0)
        self.assertIn("result: PASS", out)

    def test_size_regression_fails_gate(self):
        baseline = make_report()
        candidate = copy.deepcopy(baseline)
        candidate["artifacts"]["emo"]["bytes"] += 1000
        code, out, _err = self.run_compare(
            baseline, candidate, "--max-regression-pct", "1"
        )
        self.assertEqual(code, 2)
        self.assertIn("size.emo.bytes", out)

    def test_size_within_tolerance_passes(self):
        baseline = make_report()
        candidate = copy.deepcopy(baseline)
        candidate["artifacts"]["emo"]["bytes"] += 10  # 1%
        code, _out, _err = self.run_compare(
            baseline, candidate, "--max-regression-pct", "5"
        )
        self.assertEqual(code, 0)

    def test_timing_regression_fails_gate(self):
        baseline = make_report()
        candidate = copy.deepcopy(baseline)
        candidate["e2e"]["send_ack"]["median_ms"] = 6.0  # +20%
        code, out, _err = self.run_compare(
            baseline, candidate, "--max-regression-pct", "10"
        )
        self.assertEqual(code, 2)
        self.assertIn("e2e.send_ack.median_ms", out)

    def test_malformed_supported_group_is_refused(self):
        baseline = make_report()
        candidate = copy.deepcopy(baseline)
        del candidate["memory"]["median"]
        code, _out, err = self.run_compare(
            baseline, candidate, "--max-regression-pct", "10"
        )
        self.assertEqual(code, 1)
        self.assertIn("memory is missing median", err)

    def test_lost_capability_fails_gate(self):
        baseline = make_report()
        candidate = make_report(memory_supported=False)
        code, out, _err = self.run_compare(
            baseline, candidate, "--max-regression-pct", "10"
        )
        self.assertEqual(code, 2)
        self.assertIn("lost capabilities: memory", out)

    def test_incomplete_report_cannot_pass_gate(self):
        baseline = make_report()
        candidate = make_report(doctor_supported=False)
        code, out, _err = self.run_compare(
            baseline, candidate, "--max-regression-pct", "10"
        )
        self.assertEqual(code, 2)
        self.assertIn("incomplete reports", out)

    def test_metric_contract_mismatch_is_refused(self):
        baseline = make_report()
        candidate = copy.deepcopy(baseline)
        candidate["metric_contract"] = "emo-perf-metrics/1"
        code, _out, err = self.run_compare(
            baseline, candidate, "--max-regression-pct", "10"
        )
        self.assertEqual(code, 1)
        self.assertIn("metric_contract", err)

    def test_schema_mismatch_is_refused(self):
        baseline = make_report()
        candidate = copy.deepcopy(baseline)
        candidate["schema"] = "emo-perf-baseline/1"
        code, _out, err = self.run_compare(baseline, candidate)
        self.assertEqual(code, 1)
        self.assertIn("schema", err)

    def test_claimed_same_message_roundtrip_is_refused(self):
        baseline = make_report()
        candidate = copy.deepcopy(baseline)
        candidate["e2e"]["same_message_roundtrip"] = True
        code, _out, err = self.run_compare(baseline, candidate)
        self.assertEqual(code, 1)
        self.assertIn("same_message_roundtrip", err)

    def test_completion_inconsistency_is_refused(self):
        baseline = make_report()
        candidate = make_report(doctor_supported=False)
        candidate["completion"]["complete"] = True
        code, _out, err = self.run_compare(baseline, candidate)
        self.assertEqual(code, 1)
        self.assertIn("completion.complete disagrees", err)

    def test_artifact_set_hash_mismatch_is_refused(self):
        baseline = make_report()
        candidate = copy.deepcopy(baseline)
        candidate["artifact_set_sha256"] = "0" * 64
        code, _out, err = self.run_compare(baseline, candidate)
        self.assertEqual(code, 1)
        self.assertIn("artifact_set_sha256", err)

    def test_text_output_has_no_local_paths_or_hostname(self):
        report = make_report()
        code, out, err = self.run_compare(report, report)
        text = out + err
        self.assertEqual(code, 0)
        self.assertNotIn("/Users/", text)
        self.assertNotIn("/home/", text)
        self.assertNotIn(socket.gethostname(), text)
        self.assertIn("target/release", out)

    def test_json_output_has_no_paths_by_default(self):
        report = make_report()
        code, out, _err = self.run_compare(
            report, report, "--format", "json"
        )
        self.assertEqual(code, 0)
        parsed = json.loads(out)
        self.assertNotIn("path", parsed["baseline"])
        self.assertNotIn("path", parsed["candidate"])

    def test_include_local_paths_is_opt_in(self):
        report = make_report()
        code, out, _err = self.run_compare(
            report, report, "--format", "json", "--include-local-paths"
        )
        self.assertEqual(code, 0)
        parsed = json.loads(out)
        self.assertIn("path", parsed["baseline"])

    def test_unreadable_report_error_has_no_path(self):
        err = io.StringIO()
        with redirect_stderr(err):
            code = perf_compare.main(
                ["/nonexistent/baseline.json", "/nonexistent/candidate.json"]
            )
        self.assertEqual(code, 1)
        self.assertNotIn("/nonexistent", err.getvalue())

    def test_missing_metric_cannot_pass_gate(self):
        """A metric present in the baseline but absent later fails the gate.

        The tolerance is large enough that no remaining metric can regress, so
        the only reason to fail is the missing metric (and the lost capability).
        """
        baseline = make_report()
        candidate = make_report(e2e_supported=False)
        code, out, _err = self.run_compare(
            baseline, candidate, "--max-regression-pct", "1000"
        )
        self.assertEqual(code, 2)
        self.assertIn("missing metrics:", out)
        self.assertIn("e2e.send_ack.min_ms", out)
        self.assertIn("incomplete reports:", out)

    def test_metric_names_are_not_a_roundtrip(self):
        metrics = perf_compare.collect_metrics(make_report())
        self.assertIn("e2e.send_ack.median_ms", metrics)
        self.assertIn("e2e.inbound_read.median_ms", metrics)
        self.assertIn("e2e.two_leg_sum.median_ms", metrics)
        self.assertFalse(any("roundtrip" in key for key in metrics))


class FixtureComparisonTests(unittest.TestCase):
    """Two checked-in, self-consistent samples with different artifact hashes."""

    @classmethod
    def setUpClass(cls):
        cls.baseline = json.loads(
            (TESTDATA / "baseline.json").read_text(encoding="utf-8")
        )
        cls.candidate = json.loads(
            (TESTDATA / "candidate.json").read_text(encoding="utf-8")
        )

    def run_compare_files(self, *extra):
        out = io.StringIO()
        err = io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = perf_compare.main(
                [
                    str(TESTDATA / "baseline.json"),
                    str(TESTDATA / "candidate.json"),
                    *extra,
                ]
            )
        return code, out.getvalue(), err.getvalue()

    def test_samples_are_self_consistent_but_different_artifacts(self):
        self.assertEqual(perf_compare.validate_report(self.baseline, "baseline"), [])
        self.assertEqual(perf_compare.validate_report(self.candidate, "candidate"), [])
        base_hashes = {
            name: info["sha256"]
            for name, info in self.baseline["artifacts"].items()
            if info["exists"]
        }
        cand_hashes = {
            name: info["sha256"]
            for name, info in self.candidate["artifacts"].items()
            if info["exists"]
        }
        self.assertTrue(base_hashes)
        self.assertEqual(set(base_hashes), set(cand_hashes))
        for name in base_hashes:
            self.assertNotEqual(base_hashes[name], cand_hashes[name])
        self.assertNotEqual(
            self.baseline["artifact_set_sha256"],
            self.candidate["artifact_set_sha256"],
        )
        for report in (self.baseline, self.candidate):
            self.assertTrue(report["completion"]["complete"])
            self.assertEqual(
                report["artifact_set_sha256"],
                perf_common.artifact_set_sha256(report["artifacts"]),
            )

    def test_candidate_slowdown_fails_gate_with_exit_two(self):
        code, out, _err = self.run_compare_files("--max-regression-pct", "10")
        self.assertEqual(code, 2)
        self.assertIn("artifacts: different sets", out)
        self.assertIn("result: FAIL", out)
        self.assertIn("startup.emo_version.median_ms", out)
        self.assertIn("e2e.send_ack.median_ms", out)

    def test_fixture_compare_without_gate_is_report_only(self):
        code, out, _err = self.run_compare_files()
        self.assertEqual(code, 0)
        self.assertIn("report only", out)
        self.assertIn("artifacts: different sets", out)


class HelperTests(unittest.TestCase):
    def test_sha256_file_matches_hashlib(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "artifact"
            path.write_bytes(b"abc")
            self.assertEqual(
                perf_common.sha256_file(path),
                hashlib.sha256(b"abc").hexdigest(),
            )

    def test_artifact_info_has_hash_and_no_path_by_default(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "emo"
            path.write_bytes(b"binary")
            info = perf_common.artifact_info(path, "emo", "cli")
            self.assertTrue(info["exists"])
            self.assertEqual(info["sha256"], hashlib.sha256(b"binary").hexdigest())
            self.assertNotIn("path", info)
            self.assertIn("mtime_utc", info)
            self.assertNotIn("build_time", info)
            with_path = perf_common.artifact_info(
                path, "emo", "cli", include_path=True
            )
            self.assertEqual(with_path["path"], str(path))

    def test_describe_bin_dir_is_relative_by_default(self):
        repo = REPO_ROOT
        inside = repo / "target" / "release"
        info = perf_common.describe_bin_dir(inside, repo)
        self.assertEqual(info["label"], "target/release")
        self.assertFalse(info["external"])
        self.assertNotIn("path", info)

        external = Path("/opt/other-release")
        info = perf_common.describe_bin_dir(external, repo)
        self.assertEqual(info["label"], "external")
        self.assertTrue(info["external"])
        self.assertNotIn("path", info)

        labelled = perf_common.describe_bin_dir(
            external, repo, label_override="ci-runner"
        )
        self.assertEqual(labelled["label"], "ci-runner")

    def test_doctor_probe_classification(self):
        self.assertEqual(
            perf_common.categorize_stderr("unexpected argument '--offline' found"),
            "unexpected-argument",
        )
        classify = perf_baseline.classify_doctor_probe
        self.assertEqual(
            classify(True, 2, "", "error: unexpected argument '--offline' found"),
            ("unsupported-flag", "unexpected-argument"),
        )
        self.assertEqual(
            classify(True, 2, "", ""),
            ("supported", "none"),
        )
        self.assertEqual(
            classify(False, 0, "offline audit ok", ""),
            ("supported", "none"),
        )
        self.assertEqual(
            classify(False, 2, "emo doctor - offline local audit", ""),
            ("supported", "none"),
        )
        self.assertEqual(
            classify(False, 2, "", "error: invalid config"),
            ("error", "error"),
        )
        self.assertEqual(
            classify(False, 7, "", ""),
            ("error", "none"),
        )

    def test_sanitized_version_output(self):
        self.assertEqual(
            perf_baseline.sanitized_version_output("emo 0.1.0\n", ""),
            "emo 0.1.0",
        )
        self.assertEqual(
            perf_baseline.sanitized_version_output("/opt/tool/emo 0.1.0", ""),
            "unavailable",
        )
        self.assertIsNone(perf_baseline.sanitized_version_output("", ""))

    def test_build_completion_tracks_unsupported_groups(self):
        startup = {
            "emo_version": {"status": "supported"},
            "doctor_offline": {"status": "unsupported"},
        }
        memory = {"status": "supported"}
        e2e = {"status": "supported"}
        completion = perf_baseline.build_completion(startup, memory, e2e)
        self.assertFalse(completion["complete"])
        self.assertEqual(completion["unsupported"], ["startup.doctor_offline"])


def write_fake_emo(
    root,
    help_text,
    actual_stdout="",
    actual_stderr="",
    actual_exit=2,
    name="fake-emo",
):
    """Create a tiny shell probe; tests never execute the real emo binary."""
    (root / "help.txt").write_text(help_text, encoding="utf-8")
    (root / "actual.out").write_text(actual_stdout, encoding="utf-8")
    (root / "actual.err").write_text(actual_stderr, encoding="utf-8")
    path = root / name
    script = f"""#!/bin/sh
BASE=$(dirname "$0")
if [ "$1" = "--version" ]; then
    printf '%s\\n' 'emo 0.1.0'
    exit 0
fi
if [ "$1" = "doctor" ] && [ "$2" = "--help" ]; then
    cat "$BASE/help.txt"
    exit 0
fi
if [ "$1" = "doctor" ] && [ "$2" = "--offline" ]; then
    cat "$BASE/actual.out"
    cat "$BASE/actual.err" >&2
    exit {int(actual_exit)}
fi
exit 0
"""
    path.write_text(script, encoding="utf-8")
    os.chmod(path, 0o755)
    return path


class ProbeTests(unittest.TestCase):
    def test_actual_invocation_rejection_is_not_a_help_false_negative(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake = write_fake_emo(
                root,
                "Usage: emo doctor [OPTIONS]",
                actual_stderr="error: unexpected argument '--offline' found",
                actual_exit=2,
            )
            env, _ = perf_baseline.isolated_env(root / "iso")
            result = perf_baseline.probe_doctor(fake, env, root, 2, 10.0)
            self.assertFalse(result["supported"])
            self.assertEqual(result["status"], "unsupported")
            probe = result["probe"]
            self.assertFalse(probe["help_lists_offline"])
            self.assertEqual(probe["classification"], "unsupported-flag")
            self.assertEqual(probe["actual_stderr_category"], "unexpected-argument")
            self.assertTrue(probe["offline_isolation"]["isolated"])
            self.assertFalse(probe["offline_isolation"]["socket_created"])

    def test_hidden_flag_is_supported_when_actual_invocation_runs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake = write_fake_emo(
                root,
                "Usage: emo doctor [OPTIONS]",
                actual_stdout="emo doctor - offline local audit",
                actual_exit=2,
            )
            env, _ = perf_baseline.isolated_env(root / "iso")
            result = perf_baseline.probe_doctor(fake, env, root, 2, 10.0)
            self.assertTrue(result["supported"])
            self.assertEqual(result["status"], "supported")
            self.assertEqual(result["probe"]["classification"], "supported")
            self.assertEqual(result["count"], 2)


class BaselineReportTests(unittest.TestCase):
    def make_fake_bin_dir(self, root):
        write_fake_emo(
            root,
            "Usage: emo doctor [OPTIONS]",
            actual_stderr="error: unexpected argument '--offline' found",
            name="emo",
        )
        for name in ("emo-mcp", "emo-daemon"):
            path = root / name
            path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            os.chmod(path, 0o755)

    def run_baseline(self, root, *extra):
        out = io.StringIO()
        err = io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = perf_baseline.main(
                [
                    "--bin-dir",
                    str(root),
                    "--skip-memory",
                    "--skip-e2e",
                    "--samples-startup",
                    "1",
                    "--label",
                    "synthetic-report",
                    *extra,
                ]
            )
        return code, out.getvalue(), err.getvalue()

    def test_default_report_has_no_paths_and_records_hashes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.make_fake_bin_dir(root)
            code, out, err = self.run_baseline(root)
            self.assertEqual(code, 0, err)
            report = json.loads(out)
            self.assertEqual(report["schema"], perf_common.SCHEMA)
            self.assertEqual(report["metric_contract"], perf_common.METRIC_CONTRACT)
            for name in ("emo", "emo-mcp", "emo-daemon"):
                info = report["artifacts"][name]
                self.assertTrue(info["exists"])
                self.assertEqual(len(info["sha256"]), 64)
                self.assertNotIn("path", info)
            self.assertEqual(report["bin_dir"]["label"], "external")
            self.assertTrue(report["bin_dir"]["external"])
            self.assertFalse(report["complete"])
            self.assertEqual(
                report["startup"]["doctor_offline"]["status"], "unsupported"
            )
            self.assertEqual(
                report["startup"]["doctor_offline"]["probe"]["classification"],
                "unsupported-flag",
            )
            self.assertEqual(report["completion"]["skipped"], ["memory", "e2e"])
            text = out + err
            self.assertNotIn(str(root), text)
            self.assertNotIn(str(root.resolve()), text)
            self.assertNotIn("/Users/", text)
            self.assertNotIn(socket.gethostname(), text)
            self.assertNotIn('"path"', out)

    def test_include_local_paths_reports_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.make_fake_bin_dir(root)
            code, out, err = self.run_baseline(root, "--include-local-paths")
            self.assertEqual(code, 0, err)
            report = json.loads(out)
            self.assertEqual(report["bin_dir"]["path"], str(root.resolve()))
            self.assertEqual(
                report["artifacts"]["emo"]["path"], str((root / "emo").resolve())
            )


class WrapperTests(unittest.TestCase):
    def test_wrappers_are_syntactically_valid(self):
        for name in ("perf-baseline.sh", "perf-compare.sh", "test-perf-scripts.sh"):
            wrapper = Path(__file__).with_name(name)
            completed = subprocess.run(
                ["bash", "-n", str(wrapper)], capture_output=True, text=True
            )
            self.assertEqual(completed.returncode, 0, f"{name}: {completed.stderr}")


if __name__ == "__main__":
    unittest.main(verbosity=2)
