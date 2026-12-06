# emo performance baseline

Repeatable measurements for the four standing product goals: smallest
binaries, fastest startup, lowest idle memory, and fastest mock end-to-end
latency. The scripts execute prebuilt release binaries only; they never build,
patch, or write into the source tree.

## Quick start

```sh
# Measure and keep the JSON locally. The summary is printed to stderr.
scripts/dev/perf/perf-baseline.sh \
  --bin-dir /path/to/target/release \
  --label my-machine-before \
  --out scripts/dev/perf/out/before.json > /dev/null

# Compare two reports. Text table by default.
scripts/dev/perf/perf-compare.sh \
  scripts/dev/perf/out/before.json \
  scripts/dev/perf/out/after.json

# Regression gate: exit 2 when any metric grows past 10%, loses a
# capability, or disappears from the report.
scripts/dev/perf/perf-compare.sh \
  scripts/dev/perf/out/before.json \
  scripts/dev/perf/out/after.json \
  --max-regression-pct 10
```

The baseline script writes JSON to **stdout** and the human summary to
**stderr**, so `perf-baseline.sh > baseline.json` keeps stdout parseable while
the summary stays visible. `--out FILE` additionally saves the same JSON.

Requirements: `python3` (standard library only) and prebuilt `emo`, `emo-mcp`,
and `emo-daemon` release binaries. The mock end-to-end leg also needs
`emo-verify-fixture` from PR #52's fixture; when it is absent the e2e group is
reported as unsupported instead of failing the run. `--strict` turns any
unsupported group into exit code `3`.

Useful flags:

| Flag | Meaning |
| --- | --- |
| `--bin-dir DIR` | Directory with the release binaries (default: `target/release`). |
| `--fixture PATH` | Override the `emo-verify-fixture` path. |
| `--samples-startup N` | Samples per startup command (default: 10). |
| `--samples-memory N` | Idle RSS samples (default: 15). |
| `--samples-e2e N` | Mock send/recv pairs (default: 10, after one warm-up pair). |
| `--memory-settle-min SECONDS` | Minimum idle wait before sampling RSS (default: 5). |
| `--memory-settle-max SECONDS` | Maximum wait for a stable RSS window (default: 15). |
| `--skip-memory`, `--skip-e2e` | Skip a group explicitly. |
| `--strict` | Exit `3` when any group is unsupported. |

A full run takes roughly 8-20 seconds: about 5-15 seconds is the idle-memory
settle window, and the other groups are sub-second. The script stops every
process it starts, including after a failure.

Do not commit generated reports. They contain the local `--bin-dir` and binary
paths by design, and `scripts/dev/perf/out/` is ignored.

## Metrics

| JSON key | Unit | Meaning |
| --- | --- | --- |
| `binaries.<name>.bytes` | bytes | File size of the release binary (`emo`, `emo-mcp`, `emo-daemon`). |
| `startup.emo_version.*` | ms | Wall time of `emo --version`, 10 runs. Includes process spawn. |
| `startup.doctor_offline.*` | ms | Wall time of `emo doctor --offline` against an empty isolated home, 10 runs. No daemon or network is started. |
| `memory.daemon_idle_rss_kib.*` | KiB | Idle RSS of `emo-daemon run` with no channels and no traffic, after a settle window. |
| `e2e.send_ack.*` | ms | `emo send --channel fake ...` against the mock fixture: CLI spawn, IPC, daemon, fake adapter, ack. |
| `e2e.recv.*` | ms | `emo recv` reading the fixture's injected inbound from the daemon ring: CLI spawn and IPC. |
| `e2e.roundtrip.*` | ms | Sum of one `send_ack` and one `recv` in the same sample pair. |

Every timing block reports `samples_ms`, `count`, `min_ms`, `median_ms`,
`p95_ms`, and `max_ms`. `p95` uses linear interpolation; with 10 samples it is
close to the maximum and is correspondingly noisy. Rows that exit nonzero still
record their timings under `samples_ms`; `exit_codes` and
`nonzero_exit_runs` are kept alongside.

### What "mock e2e" means

The fixture (PR #52, `emo-verify-fixture`) starts the real daemon with an
in-memory `FakeChannel` and injects one inbound message. `emo send` exercises
the outbound CLI -> IPC -> daemon -> adapter acknowledgement path. `emo recv`
exercises the ring -> IPC -> CLI inbound path. The fixture does **not** loop an
outbound message back into the inbound ring, so `roundtrip` is deliberately
defined as the sum of those two legs, not as one message returning to the
sender. Do not compare it with a real platform round trip.

### Report metadata

The report contains:

- `git.head`, `git.branch`, `git.dirty` (working tree state at measurement time);
- `build.binary_mtime_utc` (binary mtime is the only available build-time proxy);
- `machine.arch`, `machine.os`, `machine.cpu_count` (no hostname, user, or home);
- `binaries.*.path` and `bin_dir` (local absolute paths, required for provenance);
- `complete` and `supported_groups` so a partial run is explicit.

## Current baseline

Measured on 2026-12-06 from a prebuilt release binary directory (the local
path is stored in the generated report and omitted here). Machine: arm64,
macOS 15.8.1 (Darwin 24.6.0), 8 CPUs. Measurement checkout:
`3e063735b0a2c36788a620ae1054852fcd710128` (this scripts commit). The supplied
binaries have mtime `2026-12-06T12:48:18Z`; they predate the `doctor --offline`
flag (see limitations).

| Metric | Value |
| --- | --- |
| `size.emo.bytes` | 4,722,464 |
| `size.emo-mcp.bytes` | 1,713,216 |
| `size.emo-daemon.bytes` | 13,048,576 |
| `startup.emo_version` min / median / p95 | 3.589 / 4.297 / 7.889 ms |
| `startup.doctor_offline` | unsupported by this binary (see limitations) |
| `memory.daemon_idle_rss_kib` median | 4,032 KiB (stable 15/15 samples, 5.0 s settle) |
| `e2e.send_ack` min / median / p95 | 3.996 / 4.670 / 6.753 ms |
| `e2e.recv` min / median / p95 | 3.797 / 4.456 / 5.656 ms |
| `e2e.roundtrip` min / median / p95 | 7.838 / 9.092 / 12.162 ms |

Additional observed ranges on the same machine under load: `emo --version`
median 3.5-15 ms, idle RSS 4.0-7.2 MiB, mock roundtrip median 7.8-16.3 ms. Treat
those as the noise band for this machine, not as regressions.

## What counts as noise

- **Sizes** are exact file bytes. A change of even a few KiB is real. Linker
  nondeterminism is normally zero for the same toolchain; compare with the same
  Rust/linker versions and the same strip profile.
- **Startup and e2e** include process creation and scheduler wakeups. On a busy
  machine the median can swing by tens of percent and p95 by more. Prefer
  `min_ms` for regression decisions, run on an idle machine, and keep the same
  sample count and harness. The first sample is not discarded and may be cold.
- **Idle RSS** is the noisiest metric on macOS. The kernel can reclaim clean
  pages lazily, so an idle daemon has been observed between roughly 4.0 and
  7.2 MiB on the same machine and build. The 5-15 second settle window reduces
  but does not eliminate this. Treat differences under about 1 MiB or 15% as
  noise, and compare medians from the same machine, memory pressure, and settle
  settings.
- **Cross-machine comparison is invalid.** CPU model and count, OS build,
  filesystem, memory pressure, and linker version all change the numbers. A
  regression gate must compare reports produced on the same runner image.
- **CI runners are shared and noisy.** For CI, gate on sizes (exact) and perhaps
  idle RSS with a generous threshold; use timing gates only on dedicated
  runners or multiple repetitions with a high tolerance.

## Limitations and unverified items

- The prebuilt `emo` binary used for this baseline does not accept
  `doctor --offline` (`emo doctor --help` omits it), although the source at the
  measured git head implements it. `startup.doctor_offline` is therefore
  unmeasured in this baseline; supply a binary built from that source to
  populate it.
- The mock fixture is not a platform channel and does not measure delivery to a
  real service. It measures the local daemon and CLI paths only.
- Build time is a binary mtime proxy. Binaries do not embed a build timestamp.
- Cold versus warm page cache is not separated. The first of the 10 samples
  carries the cold cost.
- The baseline has not been run across different machines, OS versions, or CI
  runners, so cross-machine comparability and CI noise are unmeasured.
- Reports contain local absolute binary paths. Keep generated JSON out of
  commits and out of public artifacts.
