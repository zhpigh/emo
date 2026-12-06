# Performance: benchmarks, baselines, guards

The RSI loop: measure → locate the bottleneck → hypothesize → A/B → keep only
provable gains → update baseline and guard (tighten or hold only). See
[ADR 0005](../adr/0005-performance-benchmark-harness.md) for the decision and
[ADR 0007](../adr/0007-perf-slo-and-canary.md) for the current SLOs.

ADR 0004 is reserved for the unified email channel. The performance ADRs start
at 0005 so both decisions remain independently reviewable and merge without
renumbering each other.

## Files

| File | Purpose |
| --- | --- |
| `perf-guard.json` | Authoritative guard thresholds (ratchet: tighten or hold only) |
| `benchmark.baseline.json` | Current schema-2 full-path baseline (commit SHA + measured quantiles) |
| `benchmark.md` | `emo-bench` responsibilities, modes, CLI, and guarantees |
| `perf-observability.md` | Latency segmentation and content-free timing rules |
| `perf-backlog.md` | Ranked next-slice optimization candidates; deep work recorded, not started |

## Commands

```sh
just bench           # offline benchmark, writes docs/performance/benchmark.json (local/operator-run; not in CI)
just bench-guard     # offline benchmark compared against perf-guard.json (local/operator-run; not in CI)
just bench-online    # fixture-only skeleton smoke path (status scenario; no live send/e2e)
just bench-e2e       # fixture-only skeleton smoke path (status scenario; no live send/e2e)
just perf            # local performance PR completion gate: just check (includes audit-guard) + bench-guard
```

`bench-online` and `bench-e2e` are fixture-only skeleton smoke paths. Their
recipes select `--scenario status`, so they run safely without the unsupported
send variant; direct invocations that keep the default `five-tools` scenario
reject `send_message` before any benchmark calls run. Partial scenarios skip
the default full `perf-guard.json` because it requires the complete `five-tools` metric set; an
explicit `--guard` still applies and fails closed on missing metrics. They use
the same credential-free fixture, never touch real accounts, networks, or a
user's desktop, and do not implement live send/e2e observation.

Direct invocation:

```sh
cargo run -p emo-bench -- --mode offline --samples 1000 --out docs/performance/benchmark.json
cargo run -p emo-bench -- --mode offline --guard docs/performance/perf-guard.json
cargo run -p emo-bench -- --mode offline --baseline docs/performance/benchmark.baseline.json
```

## Reading a report

- Each row is one variant: tool, path (`hot`, `dry-run`), and limit. Values are
  full-path microseconds measured through the MCP `tools/call` surface: request
  construction/JSON encoding, transport, response decoding, JSON parsing, and
  tool-result extraction. SLOs use these full-path values, not an inner timer.
- p95 is the guard metric; p50 shows typical, p99/max show tail behavior.
- `canary disk scan: pass` is required. The scan covers report JSON, the
  isolated temporary daemon home, captured stdout/stderr, in-memory server
  logs, and baseline/candidate JSON. It checks directory/file names and file
  contents, recognizes the raw canary plus padded/unpadded base64 forms, and
  fails if the artifact root is missing or unreadable. Symlinks and special
  files fail closed without being followed. Send request bodies stay in memory;
  their canary is scanned in every artifact, so any copied body fails the run.
- Guard configuration rejects unknown top-level and SLO fields. Guard read and
  parse failures emit fixed diagnostics with at most line/column, never the
  user-controlled path, unknown field name, or raw input snippet. Guard keys and
  baseline/candidate metric keys fail closed. Empty metric maps, any canary
  failure/hit or scan-not-executed state, an unknown SLO, missing metric,
  missing/null p95, malformed report, or key mismatch exits non-zero instead of
  printing a pass.
- An explicit `--candidate` is checked against every configured SLO and is the
  report rendered and written to `--out`. A/B comparison is also blocking by
  default: a candidate p95 more than 10% above its baseline fails even without
  `--fail-on-regression`. That flag remains accepted for compatibility and is
  only needed to make SLO-only runs blocking.
- Report schema 2 is the full-path MCP timing format. Schema 1 measured an
  inner path and is rejected explicitly; regenerate the baseline rather than
  comparing silently mixed timings.

## Updating the baseline

1. Run `just bench` on a quiet machine and record the JSON.
2. If the new run improves on `benchmark.baseline.json`, replace it (commit SHA
   and values together).
3. Guard thresholds move only with owner review, recorded in
   [ADR 0007](../adr/0007-perf-slo-and-canary.md)'s revision log, in the same
   commit as the JSON change.
4. Never hand-edit measured values; rerun the benchmark instead.

## Privacy invariants

Benchmarks run on a fixture daemon in an isolated temporary home. Message
bodies exist only in memory; reports, logs, fixtures, and the fact store carry
references, sizes, and hashes only. A canary scan runs on every run and in
tests ([ADR 0006](../adr/0006-no-body-persistence-in-bench-artifacts.md)).
