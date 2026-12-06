# emo performance baseline

Repeatable measurements for the four standing product goals: smallest
binaries, fastest startup, lowest idle memory, and fastest local mock latency.
The scripts execute prebuilt release binaries only; they never build, patch, or
write into the source tree.

## Quick start

```sh
# Measure and keep the JSON locally. The summary is printed to stderr.
scripts/dev/perf/perf-baseline.sh \
  --bin-dir target/release \
  --label my-machine-before \
  --out scripts/dev/perf/out/before.json > /dev/null

# Compare two reports. Text table by default.
scripts/dev/perf/perf-compare.sh \
  scripts/dev/perf/out/before.json \
  scripts/dev/perf/out/after.json

# Regression gate: exit 2 when any metric grows past 10%, a capability
# disappears, a metric is missing, or either report is incomplete.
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
reported as unsupported instead of failing the run. `--strict` turns any group
that is not supported into exit code `3`.

Useful flags:

| Flag | Meaning |
| --- | --- |
| `--bin-dir DIR` | Directory with the release binaries (default: `target/release`). |
| `--bin-dir-label LABEL` | Public label for an external bin directory (default: `external`). |
| `--fixture PATH` | Override the `emo-verify-fixture` path. |
| `--include-local-paths` | Include local absolute paths in the report. Local debugging only. |
| `--samples-startup N` | Samples per startup command (default: 10). |
| `--samples-memory N` | Idle RSS samples (default: 15). |
| `--samples-e2e N` | Mock send/read sample pairs (default: 10, after one warm-up pair). |
| `--memory-settle-min SECONDS` | Minimum idle wait before sampling RSS (default: 5). |
| `--memory-settle-max SECONDS` | Maximum wait for a stable RSS window (default: 15). |
| `--skip-memory`, `--skip-e2e` | Skip a group explicitly. |
| `--strict` | Exit `3` when any group is not supported. |

A full run takes roughly 8-20 seconds: about 5-15 seconds is the idle-memory
settle window, and the other groups are sub-second. The script stops every
process it starts, including after a failure.

Generated reports are public-safe by default. Use `--include-local-paths` only
for local debugging and never commit a report produced with it.
`scripts/dev/perf/out/` is ignored.

## Metrics

| JSON key | Unit | Meaning |
| --- | --- | --- |
| `artifacts.<name>.bytes` | bytes | File size of a measured artifact (`emo`, `emo-mcp`, `emo-daemon`, and the mock fixture). |
| `artifacts.<name>.sha256` | hex | SHA-256 of the exact file bytes. This is the artifact identity. |
| `startup.emo_version.*` | ms | Wall time of `emo --version`, 10 runs. Includes process spawn. |
| `startup.doctor_offline.*` | ms | Wall time of `emo doctor --offline` against an empty isolated home, 10 runs, when supported. |
| `memory.daemon_idle_rss_kib.*` | KiB | Idle RSS of `emo-daemon run` with no channels and no traffic, after a settle window. |
| `e2e.send_ack.*` | ms | Outbound `emo send --channel fake ...` acknowledgement: CLI spawn, IPC, daemon, fake adapter. |
| `e2e.inbound_read.*` | ms | `emo recv` reading the fixture's pre-injected inbound message: CLI spawn and IPC. |
| `e2e.two_leg_sum.*` | ms | Sum of one independent `send_ack` and one independent `inbound_read`. |

Every timing block reports `samples_ms`, `count`, `min_ms`, `median_ms`,
`p95_ms`, and `max_ms`. `p95` uses linear interpolation; with 10 samples it is
close to the maximum and is correspondingly noisy. Rows that exit nonzero still
record their timings under `samples_ms`; `exit_codes` and
`nonzero_exit_runs` are kept alongside.

### What "mock e2e" means, and what it does not

The fixture (PR #52, `emo-verify-fixture`) starts the real daemon with an
in-memory `FakeChannel` and injects **one inbound message at startup**. The two
measured legs are independent:

- `send_ack` sends a different outbound message through CLI -> IPC -> daemon ->
  fake adapter and waits for the acknowledgement.
- `inbound_read` reads the pre-injected message from the daemon ring through
  IPC -> CLI.

The fixture does **not** loop an outbound message back into the inbound ring.
`two_leg_sum` adds the two independent legs for convenience, but it is **not**
a same-message round trip and must not be described or compared as one. The
report declares `same_message_roundtrip: false`; `perf-compare` refuses a report
that claims otherwise.

### Doctor offline probe

`startup.doctor_offline` is not decided from help text alone. The script:

1. runs `emo doctor --help` and records whether it lists `--offline`;
2. runs the actual `emo doctor --offline` in a minimal environment with a
   private `HOME`, `EMO_HOME`, and `TMPDIR`, a blocked `EMO_DAEMON_BIN` and
   `EMO_MCP_BIN`, and invalid local proxy variables;
3. checks that the isolated `EMO_HOME` gained no entries and no `run/emo.sock`
   was created.

The actual invocation decides the status, so a hidden flag is accepted and a
listed flag that is rejected is not. This matters because clap usage errors and
the offline command's incomplete-evidence path can both exit `2`; the exit code
alone is ambiguous. A rejected flag is classified `unsupported-flag`, not
`succeeded`. Any group that is not `supported` makes `complete: false`, and a
regression gate cannot pass an incomplete report.

### Report metadata and public-data boundary

The report contains:

- `scripts_checkout.head`, `.branch`, `.dirty` — the scripts checkout, not the
  binary's source;
- `artifacts.*.sha256`, `.bytes`, `.mtime_utc` — `mtime` is a filesystem
  timestamp, **not build time**;
- `artifact_provenance.status` — `unknown` unless trusted build metadata is
  available (none is embedded by these binaries);
- `artifact_set_sha256` — a hash of the per-artifact hashes;
- `bin_dir.label` — `target/release` for an in-repo directory, `external` or
  a caller-supplied `--bin-dir-label` otherwise;
- `machine.arch`, `.os`, `.cpu_count` — no hostname, user, or home;
- `completion.required_groups`, `.complete`, `.unsupported`, `.skipped`,
  `.failed` — a partial run is explicit.

By default there are no absolute paths, hostnames, user homes, or message
bodies in the report. Paths appear only with `--include-local-paths`.

## Current artifact identity

Recorded on 2026-12-06 from the supplied prebuilt release directory. These are
**artifact hashes, not a build-provenance claim**:

| Artifact | Bytes | SHA-256 | File mtime (not build time) |
| --- | ---: | --- | --- |
| `emo` | 4,722,464 | `a455a4646939cfcf15b7c1426b4499b838fa7ed84fd52f5308f9b8073a2f64ff` | 2026-12-06T12:48:18Z |
| `emo-mcp` | 1,713,216 | `26716f15278176f5a132883904d4473ccd2554ebcb2e89d78d8e1879e98b2071` | 2026-12-06T12:48:23Z |
| `emo-daemon` | 13,048,576 | `0ae8ae7a3492f9c2bc59c94769f9830c26198c60b2a1cf9610494c8858216fa4` | 2026-12-06T12:48:26Z |
| `emo-verify-fixture` | 3,982,000 | `870f95c6530c922d59ed397dcafeb95025f15db5dd660d124024b947cc195d33` | 2026-12-06T12:48:17Z |

The combined `artifact_set_sha256` for these four files is
`20dd500352b99719720104edd71055a0723e5b912a6e266e80fda4dd711fa7e5`.

No trusted build manifest or embedded commit is available, so
`artifact_provenance.status` is `unknown`. A path, directory name, or mtime is
not provenance. Observations made earlier at the same directory path cannot be
tied to these bytes unless they carry the matching SHA-256; do not attribute a
difference to `master` without matching artifact identity.

## Numeric baseline status

This revision does **not** record a new numeric v2 baseline: the round was
constrained to synthetic regression tests and not to re-run the local
benchmark. The earlier v1 timings are not reused because the metric contract
changed (`e2e.recv`/`e2e.roundtrip` were replaced by independent
`e2e.inbound_read`/`e2e.two_leg_sum` semantics) and the binary provenance was
not recorded. A v2 baseline should be produced on a trusted build and runner;
`perf-compare` refuses v1 or mismatched-contract reports rather than mapping
their metrics.

## Regression comparison and gate

`perf-compare.sh`:

- requires schema `emo-perf-baseline/2` and metric contract
  `emo-perf-metrics/2`;
- validates that every supported group carries its expected metrics;
- refuses (exit `1`) old schemas, mismatched contracts, missing artifacts,
  inconsistent artifact hashes, inconsistent completion, or a claimed
  same-message round trip;
- fails the gate (exit `2`) on a regression, a lost capability, a missing
  metric, or an incomplete report;
- reports each metric's delta and percentage, and shows the artifact-set hashes
  and whether the two reports used the same artifact set.

`--format json` emits the same result as JSON. `--include-local-paths` adds the
report paths for local debugging only.

## Synthetic regression tests

```sh
scripts/dev/perf/test-perf-scripts.sh
```

The tests build synthetic schema-v2 reports in temporary directories. They do
not run cargo, a benchmark, or the emo binaries. They cover gate pass/fail,
size and timing thresholds, lost capabilities, incomplete reports, malformed
supported groups, schema/contract mismatches, artifact-hash and completion
consistency, the doctor-probe classifier (including a hidden flag and an actual
rejection), the `same_message_roundtrip: false` rule, and default path
sanitization.

The checked-in samples in `testdata/baseline.json` and
`testdata/candidate.json` are two self-consistent schema-v2 reports with
different artifact hashes and different artifact-set hashes. The candidate's
timings are slower, so `perf-compare --max-regression-pct 10` exits `2`; without
the gate the same pair is report-only. Another test removes a supported metric
(the e2e group becomes unsupported) and proves that even a 1000% tolerance exits
`2` on the missing metrics and the incomplete report.

A narrow hosted workflow, `.github/workflows/perf-scripts.yml`, runs exactly
this script on changes under `scripts/dev/perf/`. It runs no cargo build, no
product binary, no benchmark, no network service, and does not replace the
repository's shared completion gate (`just check` in `ci.yml`).

## What counts as noise

- **Sizes and hashes** are exact. A byte change is real; a hash change means a
  different artifact. Linker nondeterminism is normally zero for the same
  toolchain and strip profile.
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
- **CI runners are shared and noisy.** For CI, gate on artifact bytes/hashes
  and perhaps idle RSS with a generous threshold; use timing gates only on
  dedicated runners or multiple repetitions with a high tolerance.

## Limitations and unverified items

- No v2 numeric performance baseline has been produced in this revision. The
  earlier v1 timings are superseded and not comparable to the current metric
  names; the artifact table above is identity data, not a benchmark.
- Artifact provenance is `unknown`: the binaries embed no commit or trusted
  build manifest, and filesystem mtime is not build time. Do not infer a source
  revision from the path or mtime.
- The supplied `emo` binary actually rejects `doctor --offline`; this was
  confirmed by running the command in the isolated probe, not only by reading
  help. The source at the current base implements the flag. The doctor group is
  therefore unsupported/incomplete until a binary built from that source is
  supplied.
- The mock fixture is not a platform channel and does not measure delivery to a
  real service. Its two legs are independent and are not a same-message round
  trip.
- Cold versus warm page cache is not separated. The first startup sample
  carries the cold cost.
- Cross-machine comparability, separate OS versions, and CI noise are
  unmeasured.
- The synthetic tests are not wired into `just` or the hosted workflow because
  this change is scoped to `scripts/dev/perf/`; the hosted CI completion gate
  is the heavy gate for product code.
