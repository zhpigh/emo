# Performance: benchmarks, baselines, guards

The RSI loop: measure → locate the bottleneck → hypothesize → A/B → keep only
provable gains → update baseline and guard (tighten or hold only). See
[ADR 0004](../adr/0004-performance-benchmark-harness.md) for the decision and
[ADR 0006](../adr/0006-perf-slo-and-canary.md) for the current SLOs.

## Files

| File | Purpose |
| --- | --- |
| `perf-guard.json` | Authoritative guard thresholds (ratchet: tighten or hold only) |
| `benchmark.baseline.json` | Current baseline (commit SHA + measured quantiles; first-slice values) |
| `perf-backlog.md` | Ranked next-slice optimization candidates; deep work recorded, not started |

## Commands

```sh
just bench           # offline benchmark, writes docs/performance/benchmark.json (CI: recorded)
just bench-guard     # offline benchmark compared against perf-guard.json (CI: blocking)
just bench-online    # online mode (manual; observation-only in this slice)
just bench-e2e       # e2e mode (manual; observation-only in this slice)
just perf            # just check + bench-guard: the performance PR completion gate
```

`bench-online` and `bench-e2e` are skeletons in this slice: they use the same
credential-free fixture and print an observation-only notice. They never touch
real accounts, networks, or a user's desktop, and the CLI rejects real sends
outside offline mode.

Direct invocation:

```sh
cargo run -p emo-bench -- --mode offline --samples 1000 --out docs/performance/benchmark.json
cargo run -p emo-bench -- --mode offline --guard docs/performance/perf-guard.json --fail-on-regression
cargo run -p emo-bench -- --mode offline --baseline docs/performance/benchmark.baseline.json --fail-on-regression
```

## Reading a report

- Each row is one variant: tool, path (`hot`, `dry-run`), and limit. Values are
  microseconds measured through the MCP `tools/call` surface, so they include
  serialization and IPC, exactly what a Harness experiences.
- p95 is the guard metric; p50 shows typical, p99/max show tail behavior.
- `canary disk scan: pass` is required. `fail` means a body-shaped value
  reached an artifact: fix the leak, never re-run to make it pass.

## Updating the baseline

1. Run `just bench` on a quiet machine and record the JSON.
2. If the new run improves on `benchmark.baseline.json`, replace it (commit SHA
   and values together).
3. Guard thresholds move only with owner review, recorded in
   [ADR 0006](../adr/0006-perf-slo-and-canary.md)'s revision log, in the same
   commit as the JSON change.
4. Never hand-edit measured values; rerun the benchmark instead.

## Privacy invariants

Benchmarks run on a fixture daemon in an isolated temporary home. Message
bodies exist only in memory; reports, logs, fixtures, and the fact store carry
references, sizes, and hashes only. A canary scan runs on every run and in
tests ([ADR 0005](../adr/0005-no-body-persistence-in-bench-artifacts.md)).
