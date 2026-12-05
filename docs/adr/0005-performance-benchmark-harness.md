# ADR 0005: Performance benchmark harness and ratchet

- Status: accepted
- Date: 2026-12-05

## Context

"emo feels fast" is not a measurable goal. Harness-perceived latency is the sum
of model decision time, tool-call overhead, IPC, daemon routing, channel
transport, and response parsing. Without a repeatable harness that measures the
same surface a real Harness uses, any optimization is anecdotal, and any
regression is invisible until a user notices.

The performance RSI report proposed a closed loop: baseline → locate bottleneck
→ hypothesis → controlled experiment → keep only provable gains → update
baseline and guard thresholds (ratchet: tighten or hold only). The first slice
needs the measurement loop itself, not deep optimizations.

## Decision

1. A dedicated crate, `emo-bench`, benchmarks the five unified tools
   (`list_channels`, `list_conversations`, `read_messages`, `send_message`,
   `desktop_status`) through the same MCP/CLI call path a Harness uses. It
   never calls daemon internals directly: what is measured is what a Harness
   experiences.
2. `emo-bench` depends only on `emo-core`, `emo-testkit`, `emo-mcp`, and
   `emo-daemon` for the in-process fixture. Every mode runs without credentials,
   accounts, or network access. Offline mode is the only guarded mode; benchmark
   guards are local/operator-run and not currently enforced by CI. The default
   full guard applies to `five-tools`; partial scenarios skip it unless `--guard`
   is explicit, and explicit guards still fail closed on missing metrics.
3. Modes: `offline` (fixture daemon, local/operator-run), `online` (fixture-only
   skeleton), and `e2e` (fixture-only skeleton). The `just bench-online` and
   `just bench-e2e` recipes select `--scenario status`; direct default
   `five-tools` runs in those modes reject `send_message` before any benchmark
   calls run. Online and e2e reuse the same credential-free fixture, do not
   contact real accounts or
   networks or run a real Harness, and do not support real sends. Live send/e2e
   observation remains unverified and unsupported.
4. Reports use schema 2 and record p50/p95/p99/max per tool/path/limit variant
   in microseconds, plus commit SHA, OS/arch, sample count, and scenario. Timing
   is full-path: request construction/encoding, transport, response decoding,
   JSON parsing, and tool-result extraction. SLOs use only this full-path
   measurement. Schema 1 measured an inner path and is rejected explicitly so
   old and new numbers are never silently compared. Reports contain no message
   bodies: the canary scanner fails a run whose artifact names or contents
   contain the raw or base64 fixture canary or a body-shaped JSON key.
5. `docs/performance/benchmark.baseline.json` and
   `docs/performance/perf-guard.json` live in the repository. Guard thresholds
   follow a ratchet: they may tighten or hold; loosening requires owner review
   recorded in [ADR 0007](0007-perf-slo-and-canary.md). Every configured SLO key
   must exist in the report with a p95 value; unknown guard/SLO fields, unknown
   or missing keys, empty metric maps, and non-passing canary states fail closed.
   An explicit candidate is the effective report for SLO evaluation, rendering,
   and `--out`. Baseline/candidate reports must use schema 2, have identical
   non-empty metric key sets, and contain valid p95 values. A/B comparison is
   blocking by default; a candidate p95 more than 10% above baseline fails
   without requiring an extra flag.
6. The MCP server task is joined during shutdown. A returned error, panic,
   cancellation, or other abnormal exit fails the benchmark even when it
   happens after the final response.
7. Deep optimizations (`emo.batch`, reference handles, incremental event
   streams) are deliberately out of scope and tracked in
   `docs/performance/perf-backlog.md`.

## Alternatives considered

- **Benchmark inside `emo-daemon` tests:** measures internal calls, not the
  MCP surface a Harness uses, so the numbers would not reflect real latency.
- **External benchmark service:** adds a third-party dependency and data
  egress; unnecessary for an offline loop.
- **Statistics crate for quantiles:** nearest-rank percentiles are simple and
  deterministic; the dependency is not justified yet.

## Consequences

- Operators gain a local regression gate (`just bench-guard`) that fails on SLO
  violations or canary hits; it is not currently enforced by CI.
- Baselines are machine-dependent: cross-machine comparisons need care; the
  ratchet compares within a machine class recorded in the report.
- The harness itself consumes budget (socket round trips per call); its cost is
  included in every measured number, which is honest for Harness-perceived
  latency but means the SLOs already account for benchmark overhead.

## Security implications

- No new surface: the benchmark speaks the same authenticated IPC as any
  client, in an isolated per-run home with a unique capability token.
- Message bodies exist only inside the daemon ring and measured responses;
  reports, logs, and fixtures carry references, sizes, and hashes only. The
  canary scan enforces this on every run and in tests.
- Offline send benchmarks never touch real recipients: dry-run only, on a fake
  channel. Online and e2e reject `send_message`; no live send/e2e observation is
  implemented.
