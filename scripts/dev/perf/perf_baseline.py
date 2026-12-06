#!/usr/bin/env python3
"""Measure the emo performance baseline: size, startup, idle memory, mock e2e.

The script only reads and executes prebuilt binaries. It never builds, patches,
or writes into the source tree. Every daemon it starts is private to a temporary
home and is stopped before the script exits.

Reports are public-safe by default: they contain relative labels and artifact
hashes, not the operator's absolute paths, hostname, home, or message bodies.
Use ``--include-local-paths`` only for local debugging.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from perf_common import (
    METRIC_CONTRACT,
    SCHEMA,
    artifact_info,
    artifact_set_sha256,
    categorize_stderr,
    describe_bin_dir,
    emit_json,
    git_info,
    human_bytes,
    machine_info,
    measure_repeated,
    read_rss_kib,
    run_timed,
    short_sha,
    summarize_int,
    summarize_ms,
    terminate_process,
    utc_now_iso,
    wait_for_socket,
)

REPO_ROOT = Path(__file__).resolve().parents[3]
DEFAULT_BIN_DIR = REPO_ROOT / "target" / "release"
MOCK_CONVERSATION = "perf-mock-conversation"
MOCK_INBOUND_ID = "perf-mock-inbound-1"
MOCK_PAYLOAD = "perf-probe"
REQUIRED_ARTIFACTS = ("emo", "emo-mcp", "emo-daemon")
FIXTURE_LABEL = "emo-verify-fixture"


def parse_args(argv):
    parser = argparse.ArgumentParser(
        prog="perf-baseline.sh",
        description="Measure emo size, startup, idle memory, and mock e2e latency.",
    )
    parser.add_argument(
        "--bin-dir",
        default=str(DEFAULT_BIN_DIR),
        help="directory containing release binaries (default: target/release)",
    )
    parser.add_argument(
        "--bin-dir-label",
        default=None,
        help="public label for an external --bin-dir (default: external)",
    )
    parser.add_argument(
        "--fixture",
        default=None,
        help="emo-verify-fixture binary (default: <bin-dir>/emo-verify-fixture)",
    )
    parser.add_argument("--out", default=None, help="also write the JSON report here")
    parser.add_argument("--label", default=None, help="optional label stored in the report")
    parser.add_argument(
        "--include-local-paths",
        action="store_true",
        help="include local absolute paths in the report (not for commits)",
    )
    parser.add_argument("--samples-startup", type=int, default=10)
    parser.add_argument("--samples-memory", type=int, default=15)
    parser.add_argument("--samples-e2e", type=int, default=10)
    parser.add_argument(
        "--memory-settle-min",
        type=float,
        default=5.0,
        metavar="SECONDS",
        help="minimum idle wait before sampling RSS (default: 5)",
    )
    parser.add_argument(
        "--memory-settle-max",
        type=float,
        default=15.0,
        metavar="SECONDS",
        help="maximum idle wait for RSS to stabilize (default: 15)",
    )
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument("--skip-memory", action="store_true")
    parser.add_argument("--skip-e2e", action="store_true")
    parser.add_argument(
        "--strict",
        action="store_true",
        help="exit 3 when any metric group is not supported",
    )
    args = parser.parse_args(argv)
    for name in ("samples_startup", "samples_memory", "samples_e2e"):
        if getattr(args, name) < 1:
            parser.error(f"--{name.replace('_', '-')} must be at least 1")
    if args.memory_settle_min < 0 or args.memory_settle_max < args.memory_settle_min:
        parser.error("--memory-settle-max must be at least --memory-settle-min")
    return args


def isolated_env(root: Path, extra=None):
    """A minimal environment that cannot read the operator's emo state."""
    home = root / "home"
    emo_home = root / "emo-home"
    tmpdir = root / "tmp"
    for directory in (home, emo_home, tmpdir):
        directory.mkdir(parents=True, exist_ok=True)
        os.chmod(directory, 0o700)
    env = {
        "HOME": str(home),
        "EMO_HOME": str(emo_home),
        "TMPDIR": str(tmpdir),
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "LANG": "C",
    }
    if extra:
        env.update(extra)
    return env, emo_home


def sanitized_version_output(stdout, stderr):
    """Keep only a short, path-free first line from ``emo --version``."""
    for source in (stdout, stderr):
        for line in (source or "").splitlines():
            line = line.strip()
            if not line:
                continue
            if "/" in line or "\\" in line or len(line) > 120:
                return "unavailable"
            return line
    return None


def artifact_provenance(emo: Path, env, timeout: float):
    """Report artifact provenance without inferring it from paths or mtime."""
    _elapsed, exit_code, stdout, stderr = run_timed([emo, "--version"], env, timeout)
    return {
        "status": "unknown",
        "reason": (
            "no trusted build manifest or embedded commit is available; "
            "filesystem mtime, directory names, and --version are not build "
            "provenance. Use the per-artifact sha256 to identify the bytes."
        ),
        "version_output": sanitized_version_output(stdout, stderr),
        "version_exit_code": exit_code,
    }


def classify_doctor_probe(help_lists_offline, exit_code, stdout, stderr):
    """Classify an actual ``doctor --offline`` invocation.

    The help text alone is not trusted: a hidden flag is accepted when the
    actual invocation succeeds, and a listed flag is unsupported when the
    actual invocation rejects it. A clap usage error exits 2, so the exit code
    alone cannot distinguish success from rejection.
    """
    category = categorize_stderr(stderr)
    if exit_code is None:
        return "error", category
    if category == "unexpected-argument":
        return "unsupported-flag", category
    if exit_code not in (0, 1, 2, 3):
        return "error", category
    if help_lists_offline:
        return "supported", category
    combined = ((stdout or "") + (stderr or "")).lower()
    if "offline" in combined or exit_code == 0:
        return "supported", category
    return "error", category


def probe_doctor(emo: Path, env, root: Path, samples: int, timeout: float):
    """Probe offline-doctor support with an isolated actual invocation."""
    help_ms, help_code, help_out, help_err = run_timed(
        [emo, "doctor", "--help"], env, timeout
    )
    help_text = (help_out or "") + (help_err or "")
    help_lists = "--offline" in help_text

    missing_dir = root / "missing-binaries"
    probe_env = dict(env)
    probe_env.update(
        {
            "EMO_DAEMON_BIN": str(missing_dir / "emo-daemon"),
            "EMO_MCP_BIN": str(missing_dir / "emo-mcp"),
            "HTTP_PROXY": "http://127.0.0.1:9",
            "HTTPS_PROXY": "http://127.0.0.1:9",
            "ALL_PROXY": "http://127.0.0.1:9",
            "NO_PROXY": "",
        }
    )
    actual_ms, actual_code, actual_out, actual_err = run_timed(
        [emo, "doctor", "--offline"], probe_env, timeout
    )
    classification, stderr_category = classify_doctor_probe(
        help_lists, actual_code, actual_out, actual_err
    )
    emo_home = Path(env["EMO_HOME"])
    entries_after = 0
    if emo_home.exists():
        entries_after = len(list(emo_home.iterdir()))
    socket_created = (emo_home / "run" / "emo.sock").exists()
    probe = {
        "method": "help probe plus isolated actual invocation",
        "help_lists_offline": help_lists,
        "help_exit_code": help_code,
        "help_probe_ms": round(help_ms, 3),
        "actual_exit_code": actual_code,
        "actual_probe_ms": round(actual_ms, 3),
        "actual_stderr_category": stderr_category,
        "classification": classification,
        "offline_isolation": {
            "minimal_env": True,
            "daemon_binary_blocked": True,
            "mcp_binary_blocked": True,
            "network_proxy_blocked": True,
            "emo_home_entries_after": entries_after,
            "socket_created": socket_created,
            "isolated": entries_after == 0 and not socket_created,
        },
    }
    if classification == "supported" and not probe["offline_isolation"]["isolated"]:
        return {
            "supported": False,
            "status": "error",
            "command": ["emo", "doctor", "--offline"],
            "reason": (
                "the offline probe created files or an IPC socket in the "
                "isolated EMO_HOME; offline isolation is required"
            ),
            "probe": probe,
        }
    if classification == "supported":
        measured = measure_repeated(
            [emo, "doctor", "--offline"], probe_env, samples, timeout
        )
        measured["supported"] = True
        measured["status"] = "supported"
        measured["command"] = ["emo", "doctor", "--offline"]
        measured["probe"] = probe
        return measured
    status = "unsupported" if classification == "unsupported-flag" else "error"
    return {
        "supported": False,
        "status": status,
        "command": ["emo", "doctor", "--offline"],
        "reason": (
            "the actual invocation rejected --offline; the help probe is not "
            "the only evidence"
            if status == "unsupported"
            else "the actual invocation failed for a reason other than an unknown flag"
        ),
        "probe": probe,
    }


def measure_startup(emo: Path, env, root: Path, samples: int, timeout: float):
    version = measure_repeated([emo, "--version"], env, samples, timeout)
    version["command"] = ["emo", "--version"]
    version["supported"] = all(code == 0 for code in version["exit_codes"])
    version["status"] = "supported" if version["supported"] else "error"
    if not version["supported"]:
        version["reason"] = "emo --version did not exit zero on every sample"
    doctor = probe_doctor(emo, env, root, samples, timeout)
    return {"emo_version": version, "doctor_offline": doctor}


def measure_idle_memory(
    daemon: Path,
    root: Path,
    samples: int,
    timeout: float,
    memory_settle_min: float,
    memory_settle_max: float,
):
    env, emo_home = isolated_env(root / "memory")
    socket_path = emo_home / "run" / "emo.sock"
    process = None
    try:
        try:
            process = subprocess.Popen(
                [str(daemon), "run", "--home", str(emo_home)],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
        except OSError as error:
            return {
                "supported": False,
                "status": "error",
                "reason": f"could not start emo-daemon: {error.__class__.__name__}",
            }
        socket_after = wait_for_socket(socket_path, timeout, process)
        if socket_after is None:
            return {
                "supported": False,
                "status": "error",
                "reason": "daemon did not create its IPC socket",
                "exit_code": process.poll(),
            }

        # Wait for RSS to stabilize. On macOS the resident set of an idle
        # daemon can decay for several seconds while the kernel reclaims clean
        # pages, so require both a minimum settle window and a stable recent
        # window before sampling. The daemon receives no traffic here.
        settled = []
        settle_started = time.perf_counter()
        while time.perf_counter() - settle_started < memory_settle_max:
            rss = read_rss_kib(process.pid)
            if rss is None:
                break
            settled.append(rss)
            elapsed = time.perf_counter() - settle_started
            recent = settled[-10:]
            if (
                elapsed >= memory_settle_min
                and len(recent) == 10
                and max(recent) - min(recent) <= 128
            ):
                break
            time.sleep(0.2)
        settle_ms = (time.perf_counter() - settle_started) * 1000.0

        rss_samples = []
        for index in range(samples):
            rss = read_rss_kib(process.pid)
            if rss is None:
                break
            rss_samples.append(rss)
            if index + 1 < samples:
                time.sleep(0.1)
        if not rss_samples:
            return {
                "supported": False,
                "status": "error",
                "reason": "could not sample daemon RSS",
                "socket_after_ms": round(socket_after * 1000.0, 3),
            }
        summary = summarize_int(rss_samples)
        summary["unit"] = "KiB"
        summary["socket_after_ms"] = round(socket_after * 1000.0, 3)
        summary["settle_ms"] = round(settle_ms, 3)
        summary["settle_min_seconds"] = memory_settle_min
        summary["settle_max_seconds"] = memory_settle_max
        summary["supported"] = True
        summary["status"] = "supported"
        return summary
    finally:
        terminate_process(process)


def measure_mock_e2e(
    emo: Path, fixture: Path, fixture_info, root: Path, samples: int, timeout: float
):
    if not fixture.exists() or not os.access(fixture, os.X_OK):
        return {
            "supported": False,
            "status": "unsupported",
            "reason": "mock fixture not found or not executable",
            "same_message_roundtrip": False,
            "fixture": fixture_info,
        }
    env, emo_home = isolated_env(
        root / "e2e",
        {
            "EMO_VERIFY_CONVERSATION": MOCK_CONVERSATION,
            "EMO_VERIFY_INBOUND_MARKER": "perf-mock-inbound-marker",
            "EMO_VERIFY_INBOUND_MESSAGE_ID": MOCK_INBOUND_ID,
        },
    )
    socket_path = emo_home / "run" / "emo.sock"
    process = None
    try:
        try:
            process = subprocess.Popen(
                [str(fixture), "--home", str(emo_home)],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
        except OSError as error:
            return {
                "supported": False,
                "status": "error",
                "reason": f"could not start mock fixture: {error.__class__.__name__}",
                "same_message_roundtrip": False,
                "fixture": fixture_info,
            }
        socket_after = wait_for_socket(socket_path, timeout, process)
        if socket_after is None:
            return {
                "supported": False,
                "status": "error",
                "reason": "mock fixture daemon did not create its IPC socket",
                "exit_code": process.poll(),
                "same_message_roundtrip": False,
                "fixture": fixture_info,
            }

        recv_argv = [
            emo,
            "--home",
            str(emo_home),
            "recv",
            "--conversation",
            MOCK_CONVERSATION,
            "--limit",
            "1",
            "--ids-only",
        ]
        send_argv = [
            emo,
            "--home",
            str(emo_home),
            "send",
            "--channel",
            "fake",
            "--to",
            MOCK_CONVERSATION,
            "--text",
            MOCK_PAYLOAD,
        ]

        # The fixture injects immediately after the daemon starts, but the
        # socket can appear first. Wait until the injected reference is actually
        # readable so the measured inbound-read leg is never an empty read.
        deadline = time.perf_counter() + timeout
        warm_recv = None
        while time.perf_counter() < deadline:
            warm_recv = run_timed(recv_argv, env, timeout)
            if warm_recv[1] == 0 and MOCK_INBOUND_ID in (warm_recv[2] or ""):
                break
            time.sleep(0.02)
        else:
            warm_recv = warm_recv or (0.0, None, "", "timeout")
        if (
            not warm_recv
            or warm_recv[1] != 0
            or MOCK_INBOUND_ID not in (warm_recv[2] or "")
        ):
            return {
                "supported": False,
                "status": "error",
                "reason": "mock inbound reference was not readable before timeout",
                "recv_exit_code": warm_recv[1] if warm_recv else None,
                "recv_stderr_category": categorize_stderr(warm_recv[3] if warm_recv else ""),
                "same_message_roundtrip": False,
                "fixture": fixture_info,
            }

        # One excluded warm-up send. The send leg is independent of the
        # pre-injected inbound message; it measures the outbound ack path.
        warm_send = run_timed(send_argv, env, timeout)
        if warm_send[1] != 0:
            return {
                "supported": False,
                "status": "error",
                "reason": "mock send warm-up failed",
                "send_exit_code": warm_send[1],
                "send_stderr_category": categorize_stderr(warm_send[3]),
                "same_message_roundtrip": False,
                "fixture": fixture_info,
            }

        send_ms = []
        inbound_read_ms = []
        two_leg_sum_ms = []
        exit_codes = []
        failed = 0
        for _ in range(samples):
            send_elapsed, send_code, _send_out, send_err = run_timed(
                send_argv, env, timeout
            )
            recv_elapsed, recv_code, _recv_out, recv_err = run_timed(
                recv_argv, env, timeout
            )
            exit_codes.append({"send": send_code, "recv": recv_code})
            if send_code != 0 or recv_code != 0:
                failed += 1
                continue
            send_ms.append(send_elapsed)
            inbound_read_ms.append(recv_elapsed)
            two_leg_sum_ms.append(send_elapsed + recv_elapsed)

        result = {
            "supported": True,
            "status": "supported",
            "mode": "mock-fake-channel",
            "same_message_roundtrip": False,
            "definition": (
                "The fixture injects one inbound message at startup. send_ack "
                "measures a separate outbound CLI->daemon->fake-adapter "
                "acknowledgement. inbound_read measures the ring->CLI read of "
                "the injected message. two_leg_sum adds the two independent "
                "legs for convenience; it is not a same-message round trip."
            ),
            "samples": samples,
            "failed_runs": failed,
            "exit_codes": exit_codes,
            "socket_after_ms": round(socket_after * 1000.0, 3),
            "fixture": fixture_info,
            "send_ack": summarize_ms(send_ms),
            "inbound_read": summarize_ms(inbound_read_ms),
            "two_leg_sum": summarize_ms(two_leg_sum_ms),
        }
        if failed:
            result["supported"] = False
            result["status"] = "error"
            result["reason"] = f"{failed}/{samples} mock send/read pairs failed"
        return result
    finally:
        terminate_process(process)


def build_artifacts(bin_dir: Path, fixture: Path, include_paths: bool):
    artifacts = {}
    roles = {"emo": "cli", "emo-mcp": "mcp", "emo-daemon": "daemon"}
    for name in REQUIRED_ARTIFACTS:
        artifacts[name] = artifact_info(
            bin_dir / name, name, roles[name], include_paths
        )
    artifacts[FIXTURE_LABEL] = artifact_info(
        fixture, FIXTURE_LABEL, "mock-fixture", include_paths
    )
    return artifacts


def build_completion(startup, memory, e2e):
    statuses = {
        "startup.emo_version": startup["emo_version"].get("status", "error"),
        "startup.doctor_offline": startup["doctor_offline"].get("status", "error"),
        "memory": memory.get("status", "error"),
        "e2e": e2e.get("status", "error"),
    }
    unsupported = [group for group, status in statuses.items() if status == "unsupported"]
    skipped = [group for group, status in statuses.items() if status == "skipped"]
    failed = [
        group
        for group, status in statuses.items()
        if status not in ("supported", "unsupported", "skipped")
    ]
    complete = all(status == "supported" for status in statuses.values())
    return {
        "complete": complete,
        "required_groups": statuses,
        "unsupported": unsupported,
        "skipped": skipped,
        "failed": failed,
    }


def build_report(args):
    bin_dir = Path(args.bin_dir).expanduser().resolve()
    include_paths = args.include_local_paths
    bin_dir_info = describe_bin_dir(
        bin_dir, REPO_ROOT, args.bin_dir_label, include_paths
    )
    fixture = (
        Path(args.fixture).expanduser().resolve()
        if args.fixture
        else bin_dir / FIXTURE_LABEL
    )
    artifacts = build_artifacts(bin_dir, fixture, include_paths)
    missing = [
        name for name in REQUIRED_ARTIFACTS if not artifacts[name]["exists"]
    ]
    if missing:
        raise SystemExit(
            f"missing release binaries in bin-dir '{bin_dir_info['label']}': "
            f"{', '.join(missing)}. Build them first or pass --bin-dir."
        )
    for name in ("emo", "emo-daemon"):
        if not os.access(bin_dir / name, os.X_OK):
            raise SystemExit(
                f"not executable in bin-dir '{bin_dir_info['label']}': {name}"
            )

    emo = bin_dir / "emo"
    daemon = bin_dir / "emo-daemon"

    with tempfile.TemporaryDirectory(prefix="emo-perf-startup-") as startup_tmp:
        env, _ = isolated_env(Path(startup_tmp))
        provenance = artifact_provenance(emo, env, args.timeout)
        startup = measure_startup(
            emo, env, Path(startup_tmp), args.samples_startup, args.timeout
        )

    if args.skip_memory:
        memory = {"supported": False, "status": "skipped", "reason": "skipped by --skip-memory"}
    else:
        with tempfile.TemporaryDirectory(prefix="emo-perf-memory-") as memory_tmp:
            memory = measure_idle_memory(
                daemon,
                Path(memory_tmp),
                args.samples_memory,
                args.timeout,
                args.memory_settle_min,
                args.memory_settle_max,
            )

    if args.skip_e2e:
        e2e = {
            "supported": False,
            "status": "skipped",
            "reason": "skipped by --skip-e2e",
            "same_message_roundtrip": False,
            "fixture": artifacts[FIXTURE_LABEL],
        }
    else:
        with tempfile.TemporaryDirectory(prefix="emo-perf-e2e-") as e2e_tmp:
            e2e = measure_mock_e2e(
                emo,
                fixture,
                artifacts[FIXTURE_LABEL],
                Path(e2e_tmp),
                args.samples_e2e,
                args.timeout,
            )

    completion = build_completion(startup, memory, e2e)
    report = {
        "schema": SCHEMA,
        "metric_contract": METRIC_CONTRACT,
        "kind": "baseline",
        "label": args.label,
        "generated_at": utc_now_iso(),
        "scripts_checkout": git_info(REPO_ROOT),
        "bin_dir": bin_dir_info,
        "artifacts": artifacts,
        "artifact_set_sha256": artifact_set_sha256(artifacts),
        "artifact_provenance": provenance,
        "machine": machine_info(),
        "startup": startup,
        "memory": memory,
        "e2e": e2e,
        "complete": completion["complete"],
        "completion": completion,
        "notes": [
            "Artifact identity is the per-file sha256. Filesystem mtime is not "
            "build time, and a path or directory name is not provenance.",
            "No trusted build metadata is available in this revision, so "
            "artifact provenance is reported as unknown.",
            "Baseline values are only comparable on the same machine and OS "
            "build; cross-machine comparison is invalid.",
            "Startup timings include process spawn and the CLI's own IPC ping.",
            "Mock e2e reports two independent legs: send_ack (outbound "
            "acknowledgement) and inbound_read (reading the fixture's "
            "pre-injected message). two_leg_sum is not a same-message round trip.",
            "No message bodies, hostnames, user homes, or absolute paths are "
            "written by default.",
        ],
    }
    return report


def format_group(name, summary, unit="ms", keys=("median", "min", "p95")):
    if not summary or summary.get("supported") is False:
        reason = (summary or {}).get("reason", "unsupported")
        status = (summary or {}).get("status", "unsupported")
        print(f"  {name}: {status} ({reason})", file=sys.stderr)
        return
    rendered = []
    for key in keys:
        suffix = "_ms" if unit == "ms" else ""
        value = summary.get(key + suffix)
        if value is None:
            continue
        rendered.append(
            f"{key} {value:,.3f} {unit}"
            if unit == "ms"
            else f"{key} {value:,} {unit}"
        )
    count = summary.get("count")
    print(
        f"  {name}: {' | '.join(rendered)}" + (f" (n={count})" if count else ""),
        file=sys.stderr,
    )


def print_summary(report, include_paths=False):
    print(f"emo perf baseline ({report['schema']})", file=sys.stderr)
    if report.get("label"):
        print(f"  label: {report['label']}", file=sys.stderr)
    scripts = report["scripts_checkout"]
    print(
        f"  scripts head: {scripts['head'] or 'unknown'} "
        f"({scripts['branch'] or 'detached'}"
        f"{', dirty' if scripts['dirty'] else ', clean'})",
        file=sys.stderr,
    )
    bin_dir = report["bin_dir"]
    print(
        f"  bin-dir: {bin_dir['label']}"
        f"{' (external)' if bin_dir['external'] else ''}",
        file=sys.stderr,
    )
    provenance = report["artifact_provenance"]
    print(
        f"  artifact provenance: {provenance['status']} "
        f"(mtime is not build time)",
        file=sys.stderr,
    )
    print(f"  artifact set sha256: {short_sha(report['artifact_set_sha256'])}", file=sys.stderr)
    for name, info in report["artifacts"].items():
        if not info.get("exists"):
            print(f"  artifact {name}: missing", file=sys.stderr)
            continue
        line = (
            f"  artifact {name}: {human_bytes(info['bytes'])} bytes "
            f"sha256={short_sha(info['sha256'])} mtime={info['mtime_utc']}"
        )
        if include_paths and info.get("path"):
            line += f" path={info['path']}"
        print(line, file=sys.stderr)
    machine = report["machine"]
    print(
        f"  machine: {machine['arch']} / {machine['os']} / {machine['cpu_count']} cpus",
        file=sys.stderr,
    )
    startup = report["startup"]
    format_group("startup emo --version", startup["emo_version"])
    doctor = startup["doctor_offline"]
    if doctor.get("supported"):
        format_group("startup emo doctor --offline", doctor)
    else:
        probe = doctor.get("probe") or {}
        isolation = probe.get("offline_isolation") or {}
        print(
            f"  startup emo doctor --offline: {doctor.get('status')} "
            f"(help_lists_offline={probe.get('help_lists_offline')}, "
            f"actual_exit={probe.get('actual_exit_code')}, "
            f"stderr={probe.get('actual_stderr_category')}, "
            f"isolated={isolation.get('isolated')})",
            file=sys.stderr,
        )
    memory = report["memory"]
    format_group("daemon idle RSS", memory, unit="KiB", keys=("median", "min", "p95"))
    e2e = report["e2e"]
    if e2e.get("supported"):
        format_group("e2e mock send_ack", e2e["send_ack"])
        format_group("e2e mock inbound_read", e2e["inbound_read"])
        format_group("e2e mock two_leg_sum", e2e["two_leg_sum"])
        print(
            "  e2e: send_ack and inbound_read are independent legs; "
            "two_leg_sum is not a same-message round trip",
            file=sys.stderr,
        )
        if e2e.get("failed_runs"):
            print(f"  e2e failed runs: {e2e['failed_runs']}", file=sys.stderr)
    else:
        print(
            f"  e2e: {e2e.get('status', 'unsupported')} "
            f"({e2e.get('reason', 'unknown')})",
            file=sys.stderr,
        )
    completion = report["completion"]
    print(f"  complete: {completion['complete']}", file=sys.stderr)
    for label in ("unsupported", "skipped", "failed"):
        if completion[label]:
            print(f"  {label}: {', '.join(completion[label])}", file=sys.stderr)


def main(argv):
    args = parse_args(argv)
    report = build_report(args)
    print_summary(report, args.include_local_paths)
    emit_json(report, args.out)
    if args.strict and not report["complete"]:
        return 3
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
