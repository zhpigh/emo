#!/usr/bin/env python3
"""Measure the emo performance baseline: size, startup, idle memory, mock e2e.

The script only reads and executes prebuilt binaries. It never builds, patches,
or writes into the source tree. Every daemon it starts is private to a temporary
home and is stopped before the script exits.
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
    SCHEMA,
    emit_json,
    file_info,
    git_info,
    human_bytes,
    machine_info,
    measure_repeated,
    read_rss_kib,
    run_timed,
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
        "--fixture",
        default=None,
        help="emo-verify-fixture binary (default: <bin-dir>/emo-verify-fixture)",
    )
    parser.add_argument("--out", default=None, help="also write the JSON report here")
    parser.add_argument("--label", default=None, help="optional label stored in the report")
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
        help="exit 3 when any metric group is unsupported",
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


def binary_block(bin_dir: Path):
    names = ("emo", "emo-mcp", "emo-daemon")
    return {name: file_info(bin_dir / name) for name in names}


def measure_startup(emo: Path, env, samples: int, timeout: float):
    version = measure_repeated([emo, "--version"], env, samples, timeout)
    version["command"] = ["emo", "--version"]
    version["supported"] = True

    probe_ms, probe_code, probe_stdout, probe_stderr = run_timed(
        [emo, "doctor", "--help"], env, timeout
    )
    help_text = (probe_stdout or "") + (probe_stderr or "")
    doctor = {"command": ["emo", "doctor", "--offline"]}
    if "--offline" not in help_text:
        doctor.update(
            {
                "supported": False,
                "reason": "this emo binary does not accept doctor --offline "
                "(see `emo doctor --help`)",
                "probe_ms": round(probe_ms, 3),
                "probe_exit_code": probe_code,
            }
        )
    else:
        measured = measure_repeated([emo, "doctor", "--offline"], env, samples, timeout)
        measured["supported"] = True
        doctor.update(measured)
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
                "reason": f"could not start emo-daemon: {error.__class__.__name__}",
            }
        socket_after = wait_for_socket(socket_path, timeout, process)
        if socket_after is None:
            return {
                "supported": False,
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
        return summary
    finally:
        terminate_process(process)


def measure_mock_e2e(emo: Path, fixture: Path, root: Path, samples: int, timeout: float):
    if not fixture.exists() or not os.access(fixture, os.X_OK):
        return {
            "supported": False,
            "reason": f"mock fixture not found or not executable: {fixture}",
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
                "reason": f"could not start mock fixture: {error.__class__.__name__}",
            }
        socket_after = wait_for_socket(socket_path, timeout, process)
        if socket_after is None:
            return {
                "supported": False,
                "reason": "mock fixture daemon did not create its IPC socket",
                "exit_code": process.poll(),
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
        # readable so the measured recv leg is never an empty read.
        deadline = time.perf_counter() + timeout
        warm_recv = None
        while time.perf_counter() < deadline:
            warm_recv = run_timed(recv_argv, env, timeout)
            if warm_recv[1] == 0 and MOCK_INBOUND_ID in (warm_recv[2] or ""):
                break
            time.sleep(0.02)
        else:
            warm_recv = warm_recv or (0.0, None, "", "timeout")
        if not warm_recv or warm_recv[1] != 0 or MOCK_INBOUND_ID not in (warm_recv[2] or ""):
            detail = (warm_recv[3] if warm_recv else "").splitlines()
            return {
                "supported": False,
                "reason": "mock inbound reference was not readable before timeout",
                "recv_exit_code": warm_recv[1] if warm_recv else None,
                "stderr_first_line": detail[0][:200] if detail else "",
            }

        # One excluded warm-up send. After it, the injected inbound is already in
        # the ring, so the measured recv leg is the daemon ring -> CLI path.
        warm_send = run_timed(send_argv, env, timeout)
        if warm_send[1] != 0:
            detail = (warm_send[3] or "").splitlines()
            return {
                "supported": False,
                "reason": "mock send warm-up failed",
                "send_exit_code": warm_send[1],
                "stderr_first_line": detail[0][:200] if detail else "",
            }

        send_ms = []
        recv_ms = []
        roundtrip_ms = []
        exit_codes = []
        failed = 0
        for _ in range(samples):
            send_elapsed, send_code, _send_out, _send_err = run_timed(
                send_argv, env, timeout
            )
            recv_elapsed, recv_code, _recv_out, _recv_err = run_timed(
                recv_argv, env, timeout
            )
            exit_codes.append({"send": send_code, "recv": recv_code})
            if send_code != 0 or recv_code != 0:
                failed += 1
                continue
            send_ms.append(send_elapsed)
            recv_ms.append(recv_elapsed)
            roundtrip_ms.append(send_elapsed + recv_elapsed)

        result = {
            "supported": True,
            "mode": "mock-fake-channel",
            "samples": samples,
            "failed_runs": failed,
            "exit_codes": exit_codes,
            "socket_after_ms": round(socket_after * 1000.0, 3),
            "send_ack": summarize_ms(send_ms),
            "recv": summarize_ms(recv_ms),
            "roundtrip": summarize_ms(roundtrip_ms),
        }
        if failed == samples:
            result["supported"] = False
            result["reason"] = "every mock send/recv pair failed"
        return result
    finally:
        terminate_process(process)


def build_report(args):
    bin_dir = Path(args.bin_dir).expanduser().resolve()
    binaries = binary_block(bin_dir)
    missing = [
        name
        for name in ("emo", "emo-mcp", "emo-daemon")
        if not binaries[name]["exists"]
    ]
    if missing:
        raise SystemExit(
            "missing release binaries in "
            f"{bin_dir}: {', '.join(missing)}. Build them first or pass --bin-dir."
        )
    for name in ("emo", "emo-daemon"):
        if not os.access(bin_dir / name, os.X_OK):
            raise SystemExit(f"not executable: {bin_dir / name}")

    emo = bin_dir / "emo"
    daemon = bin_dir / "emo-daemon"
    fixture = (
        Path(args.fixture).expanduser().resolve()
        if args.fixture
        else bin_dir / "emo-verify-fixture"
    )

    build = {
        "binary_mtime_utc": binaries["emo"]["mtime_utc"],
        "binary_mtime_epoch": binaries["emo"]["mtime_epoch"],
        "note": "binary mtime is a proxy for build time; it is not embedded by the build",
    }

    with tempfile.TemporaryDirectory(prefix="emo-perf-startup-") as startup_tmp:
        env, _ = isolated_env(Path(startup_tmp))
        startup = measure_startup(
            emo, env, args.samples_startup, args.timeout
        )

    if args.skip_memory:
        memory = {"supported": False, "reason": "skipped by --skip-memory"}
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
        e2e = {"supported": False, "reason": "skipped by --skip-e2e"}
    else:
        with tempfile.TemporaryDirectory(prefix="emo-perf-e2e-") as e2e_tmp:
            e2e = measure_mock_e2e(
                emo, fixture, Path(e2e_tmp), args.samples_e2e, args.timeout
            )

    supported_groups = {
        "startup.emo_version": startup["emo_version"]["supported"],
        "startup.doctor_offline": startup["doctor_offline"]["supported"],
        "memory": memory.get("supported", False),
        "e2e": e2e.get("supported", False),
    }
    complete = all(supported_groups.values())

    report = {
        "schema": SCHEMA,
        "kind": "baseline",
        "label": args.label,
        "generated_at": utc_now_iso(),
        "git": git_info(REPO_ROOT),
        "build": build,
        "machine": machine_info(),
        "bin_dir": str(bin_dir),
        "binaries": binaries,
        "startup": startup,
        "memory": memory,
        "e2e": e2e,
        "complete": complete,
        "supported_groups": supported_groups,
        "notes": [
            "Baseline values are only comparable on the same machine and OS build.",
            "Startup timings include process spawn and the CLI's own IPC ping.",
            "Mock e2e uses the PR #52 emo-verify-fixture FakeChannel; it records the "
            "outbound ack leg and the ring->CLI inbound read leg separately because "
            "the fixture does not loop outbound messages back into the inbound ring.",
            "No message bodies, hostnames, or user homes are written to this report.",
        ],
    }
    return report


def format_group(name, summary, unit="ms", keys=("median", "min", "p95")):
    if not summary or summary.get("supported") is False:
        reason = (summary or {}).get("reason", "unsupported")
        print(f"  {name}: unsupported ({reason})", file=sys.stderr)
        return
    rendered = []
    for key in keys:
        suffix = "_ms" if unit == "ms" else ""
        value = summary.get(key + suffix)
        if value is None:
            continue
        rendered.append(f"{key} {value:,.3f} {unit}" if unit == "ms" else f"{key} {value:,} {unit}")
    count = summary.get("count")
    print(
        f"  {name}: {' | '.join(rendered)}" + (f" (n={count})" if count else ""),
        file=sys.stderr,
    )


def print_summary(report):
    print("emo perf baseline", file=sys.stderr)
    if report.get("label"):
        print(f"  label: {report['label']}", file=sys.stderr)
    git = report["git"]
    print(
        f"  git: {git['head'] or 'unknown'} ({git['branch'] or 'detached'}"
        f"{', dirty' if git['dirty'] else ', clean'})",
        file=sys.stderr,
    )
    print(f"  built: {report['build']['binary_mtime_utc']}", file=sys.stderr)
    machine = report["machine"]
    print(
        f"  machine: {machine['arch']} / {machine['os']} / {machine['cpu_count']} cpus",
        file=sys.stderr,
    )
    print(f"  bin-dir: {report['bin_dir']}", file=sys.stderr)
    for name, info in report["binaries"].items():
        print(f"  size {name}: {human_bytes(info['bytes'])} bytes", file=sys.stderr)
    startup = report["startup"]
    format_group("startup emo --version", startup["emo_version"])
    format_group("startup emo doctor --offline", startup["doctor_offline"])
    memory = report["memory"]
    format_group("daemon idle RSS", memory, unit="KiB", keys=("median", "min", "p95"))
    e2e = report["e2e"]
    if e2e.get("supported"):
        format_group("e2e mock send ack", e2e["send_ack"])
        format_group("e2e mock recv", e2e["recv"])
        format_group("e2e mock roundtrip", e2e["roundtrip"])
        if e2e.get("failed_runs"):
            print(f"  e2e failed runs: {e2e['failed_runs']}", file=sys.stderr)
    else:
        print(f"  e2e: unsupported ({e2e.get('reason', 'unknown')})", file=sys.stderr)
    print(
        f"  complete: {report['complete']}",
        file=sys.stderr,
    )


def main(argv):
    args = parse_args(argv)
    report = build_report(args)
    print_summary(report)
    emit_json(report, args.out)
    if args.strict and not report["complete"]:
        return 3
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
