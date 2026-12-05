# Performance observability

How emo measures where time goes without ever recording a message body.

## Responsibility

- Define the segmentation scheme for latency: Harness decision → tool
  serialization/IPC → daemon routing → channel/platform → response parse.
  The benchmark measures the full tool-call span (serialization through
  response parse); per-stage spans are added as instrumentation lands.
- Set the logging rules for timing data: ids, sizes, hashes, and error codes
  only — never bodies, credentials, or full payloads (same rules as
  [emo-daemon](emo-daemon.md), [ADR 0002](../adr/0002-no-message-storage.md)).
- Feed [docs/performance/perf-backlog.md](../performance/perf-backlog.md):
  candidates are ranked by stage cost × call frequency.

## Rules

1. Every timing span carries a stable, content-free name
   (`tool`, `path`, `limit`); log lines use ids and byte counts only.
2. Instrumentation cost counts against the SLO it inflates:
   [desktop_status](../adr/0006-perf-slo-and-canary.md) has a 5 ms hot p95
   budget that already includes observable overhead, so instrumentation there
   must stay far below budget.
3. Quantiles come from [emo-bench](benchmark.md) runs, not ad-hoc timing in
   product code; the report is the single source for baseline deltas.
4. Trace output follows the same redaction contract as
   `MessageView`/`SecretBytes` debug formatting: plaintext is never rendered.
5. `perf-backlog.md` is generated from measured stage costs, not opinions;
   each entry names the metric and the slice it came from.

## Current state

This slice ships the measurement loop and artifact gate. Per-stage spans and
flame-graph generation are next-slice work tracked in
[perf-backlog.md](../performance/perf-backlog.md); until they exist, bottleneck
ranking uses whole-call p95/p99 from benchmark reports.
