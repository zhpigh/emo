"""Shared helpers for the emo performance baseline scripts.

Only the Python standard library is used. The scripts are intentionally
read-only with respect to the repository: they execute the binaries passed via
``--bin-dir`` in temporary homes and never build, patch, or write into the
source tree.

The default report is public-safe: it records relative labels and artifact
hashes, never the operator's absolute paths, hostname, home, or message bodies.
Absolute paths are available only through an explicit ``--include-local-paths``
opt-in for local debugging.
"""

from __future__ import annotations

import hashlib
import json
import os
import platform
import statistics
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

SCHEMA = "emo-perf-baseline/2"
METRIC_CONTRACT = "emo-perf-metrics/2"


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def percentile(values, fraction: float):
    """Linear-interpolated percentile over a small sample set."""
    if not values:
        return None
    ordered = sorted(float(value) for value in values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (len(ordered) - 1) * fraction
    low = int(rank)
    high = min(low + 1, len(ordered) - 1)
    weight = rank - low
    return ordered[low] + (ordered[high] - ordered[low]) * weight


def summarize_ms(values):
    """Return a stable summary block for a list of millisecond samples."""
    clean = [float(value) for value in values]
    if not clean:
        return {
            "count": 0,
            "samples_ms": [],
            "min_ms": None,
            "median_ms": None,
            "p95_ms": None,
            "max_ms": None,
        }
    return {
        "count": len(clean),
        "samples_ms": [round(value, 3) for value in clean],
        "min_ms": round(min(clean), 3),
        "median_ms": round(statistics.median(clean), 3),
        "p95_ms": round(percentile(clean, 0.95), 3),
        "max_ms": round(max(clean), 3),
    }


def summarize_int(values):
    clean = [int(value) for value in values]
    if not clean:
        return {
            "count": 0,
            "samples": [],
            "min": None,
            "median": None,
            "p95": None,
            "max": None,
        }
    return {
        "count": len(clean),
        "samples": clean,
        "min": min(clean),
        "median": int(statistics.median(clean)),
        "p95": int(percentile(clean, 0.95)),
        "max": max(clean),
    }


def machine_info():
    """Generic machine identity only: architecture and OS. No hostname."""
    system = platform.system()
    release = platform.release()
    if system == "Darwin":
        os_label = f"macOS {platform.mac_ver()[0]} (Darwin {release})"
    elif system == "Linux":
        os_label = f"Linux {release}"
    else:
        os_label = f"{system} {release}".strip()
    return {
        "arch": platform.machine(),
        "os": os_label,
        "cpu_count": os.cpu_count(),
    }


def _run_git(repo: Path, *args: str):
    try:
        completed = subprocess.run(
            ["git", "-C", str(repo), *args],
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if completed.returncode != 0:
        return None
    return completed.stdout.strip()


def git_info(repo: Path):
    head = _run_git(repo, "rev-parse", "HEAD")
    branch = _run_git(repo, "rev-parse", "--abbrev-ref", "HEAD")
    status = _run_git(repo, "status", "--porcelain")
    return {
        "head": head,
        "branch": branch,
        "dirty": bool(status),
    }


def sha256_file(path: Path):
    digest = hashlib.sha256()
    try:
        with open(path, "rb") as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest.update(chunk)
    except OSError:
        return None
    return digest.hexdigest()


def sha256_text(text: str):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def artifact_set_sha256(artifacts):
    """Hash the identity of every present artifact, independent of paths."""
    lines = []
    for name in sorted(artifacts):
        info = artifacts[name]
        if not isinstance(info, dict):
            continue
        if info.get("exists") and info.get("sha256"):
            lines.append(f"{name}:{info['sha256']}")
    return sha256_text("\n".join(lines) + "\n")


def mtime_fields(stat):
    return {
        "mtime_utc": datetime.fromtimestamp(stat.st_mtime, timezone.utc).strftime(
            "%Y-%m-%dT%H:%M:%SZ"
        ),
        "mtime_epoch": stat.st_mtime,
    }


def artifact_info(path: Path, label: str, role: str, include_path: bool = False):
    """Metadata for one measured file. ``mtime`` is not a build timestamp."""
    try:
        stat = path.stat()
    except OSError:
        info = {
            "label": label,
            "role": role,
            "exists": False,
            "bytes": None,
            "sha256": None,
            "mtime_utc": None,
            "mtime_epoch": None,
        }
        if include_path:
            info["path"] = str(path)
        return info
    info = {
        "label": label,
        "role": role,
        "exists": True,
        "bytes": stat.st_size,
        "sha256": sha256_file(path),
        **mtime_fields(stat),
    }
    if include_path:
        info["path"] = str(path)
    return info


def describe_bin_dir(
    bin_dir: Path, repo_root: Path, label_override=None, include_path=False
):
    """Return a path-free bin-directory label by default."""
    try:
        relative = bin_dir.relative_to(repo_root)
    except ValueError:
        external = True
        label = label_override or "external"
    else:
        external = False
        label = label_override or str(relative)
    info = {"label": label, "external": external}
    if include_path:
        info["path"] = str(bin_dir)
    return info


def categorize_stderr(text: str):
    """Classify diagnostics without copying their raw content into reports."""
    if not text:
        return "none"
    lowered = text.lower()
    if (
        "unexpected argument" in lowered
        or "unrecognized" in lowered
        or "unknown argument" in lowered
    ):
        return "unexpected-argument"
    if "permission denied" in lowered:
        return "permission-denied"
    if "no such file" in lowered or "not found" in lowered:
        return "not-found"
    if "timed out" in lowered or "timeout" in lowered:
        return "timeout"
    if "error" in lowered:
        return "error"
    return "other"


def run_timed(argv, env, timeout: float = 30.0):
    """Run a command and return (elapsed_ms, exit_code, stdout, stderr)."""
    started = time.perf_counter_ns()
    try:
        completed = subprocess.run(
            [str(part) for part in argv],
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        exit_code = completed.returncode
        stdout = completed.stdout
        stderr = completed.stderr
    except subprocess.TimeoutExpired:
        exit_code = None
        stdout = ""
        stderr = "timeout"
    except OSError as error:
        exit_code = None
        stdout = ""
        stderr = f"oserror: {error.__class__.__name__}"
    elapsed_ms = (time.perf_counter_ns() - started) / 1_000_000.0
    return elapsed_ms, exit_code, stdout, stderr


def measure_repeated(argv, env, samples: int, timeout: float = 30.0):
    """Measure ``argv`` ``samples`` times.

    The first sample is not discarded: a cold first run is part of the observable
    baseline. Callers that want a warmup can add one themselves.
    """
    timings = []
    exit_codes = []
    nonzero_exit_runs = []
    for _ in range(samples):
        elapsed_ms, exit_code, _stdout, stderr = run_timed(argv, env, timeout)
        timings.append(elapsed_ms)
        exit_codes.append(exit_code)
        if exit_code not in (0,):
            nonzero_exit_runs.append(
                {
                    "exit_code": exit_code,
                    "stderr_category": categorize_stderr(stderr),
                }
            )
    summary = summarize_ms(timings)
    summary["exit_codes"] = exit_codes
    summary["nonzero_exit_runs"] = nonzero_exit_runs
    return summary


def read_rss_kib(pid: int):
    """Resident set size in KiB for a process, or None if it is gone."""
    statm = Path(f"/proc/{pid}/statm")
    if statm.exists():
        try:
            fields = statm.read_text(encoding="ascii").split()
            resident_pages = int(fields[1])
            page_size = os.sysconf("SC_PAGE_SIZE")
            return resident_pages * page_size // 1024
        except (OSError, ValueError, IndexError):
            return None
    for ps in ("/bin/ps", "/usr/bin/ps"):
        if not Path(ps).exists():
            continue
        try:
            completed = subprocess.run(
                [ps, "-o", "rss=", "-p", str(pid)],
                capture_output=True,
                text=True,
                timeout=5,
            )
        except (OSError, subprocess.SubprocessError):
            return None
        if completed.returncode != 0:
            return None
        try:
            return int(completed.stdout.strip())
        except ValueError:
            return None
    return None


def wait_for_socket(path: Path, timeout_seconds: float, process=None):
    """Wait for a Unix socket path, returning elapsed seconds or None."""
    started = time.perf_counter()
    while time.perf_counter() - started < timeout_seconds:
        if path.exists():
            return time.perf_counter() - started
        if process is not None and process.poll() is not None:
            return None
        time.sleep(0.01)
    return None


def terminate_process(process, grace_seconds: float = 5.0):
    """Stop a child, escalating to SIGKILL, and reap it."""
    if process is None:
        return
    if process.poll() is None:
        try:
            process.terminate()
        except OSError:
            pass
        try:
            process.wait(timeout=grace_seconds)
            return
        except subprocess.TimeoutExpired:
            pass
    if process.poll() is None:
        try:
            process.kill()
        except OSError:
            pass
        try:
            process.wait(timeout=grace_seconds)
        except subprocess.TimeoutExpired:
            pass


def load_json(path: Path):
    with open(path, "r", encoding="utf-8") as handle:
        return json.load(handle)


def emit_json(data, out_path):
    payload = json.dumps(data, indent=2, sort_keys=False) + "\n"
    if out_path is not None:
        out_path = Path(out_path)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(payload, encoding="utf-8")
    sys.stdout.write(payload)
    sys.stdout.flush()


def human_bytes(value):
    if value is None:
        return "n/a"
    return f"{value:,}"


def short_sha(value, length=12):
    if not value:
        return "unknown"
    return value[:length]
