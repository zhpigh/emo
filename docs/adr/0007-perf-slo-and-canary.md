# ADR 0007: Initial performance SLOs and the canary gate

- Status: accepted
- Date: 2026-12-05

## Context

The benchmark harness ([ADR 0005](0005-performance-benchmark-harness.md)) needs
initial thresholds to guard against regressions before a measured baseline
exists. These are starting targets to open the RSI loop, not claims about
current performance. The authoritative numeric values live in
`docs/performance/perf-guard.json`; this ADR records why they exist and how
they may change.

## Decision

Current guard values (offline mode, hot path, full-path p95 in microseconds):

| Metric | Initial SLO |
| --- | --- |
| `desktop_status` hot p95 | ≤ 5 ms |
| `read_messages(1)` hot p95 | ≤ 25 ms |
| `list_conversations(20)` hot p95 | ≤ 25 ms |
| canary body-on-disk scan | 0 hits (hard gate) |
| `send_message` real send, e2e canary round trip | recorded, no threshold (first slice) |

First-slice offline measurements (macos-aarch64, 200 samples, 2026-12-05) were
well inside these targets: `desktop_status` ~0.4 ms, `read_messages(1)`
~0.35 ms, `list_conversations(20)` ~0.23 ms p95. The headroom is intentional:
the loop must catch regressions, not celebrate margin.

Rules:

1. Thresholds may only tighten or hold (ratchet). Loosening requires owner
   review, and this ADR's revision log must record the reason.
2. ADR numbers are documentation; `perf-guard.json` is authoritative. Every
   threshold change updates both in the same commit.
3. CI guards offline mode only. Online and e2e modes report baselines for later
   decisions and never block.
4. New SLOs are added when a measurement exists, not before.
5. Every shipped SLO key is validated on every guarded run. Unknown keys,
   missing report metrics, and missing/null p95 values fail closed.
6. Baseline/candidate comparison fails closed on missing or malformed files,
   metric-key mismatch, and missing/null p95 values. It never prints a pass
   after a comparison error.

## Revision log

- 2026-12-05: initial values from the performance RSI report §3.3; first-slice
  offline fixture measurements recorded, no threshold changes.

## Consequences

- A slow candidate can be blocked at PR time (`just bench-guard`) instead of
  after release.
- Thresholds measured on the fixture daemon say nothing about real-platform
  latency; online baselines will inform, but not automatically change, these
  SLOs.

## Security implications

The canary gate is part of the SLO set and inherits ADR 0006's rules: zero
tolerance for bodies in artifacts, enforced by the same run that measures
latency.
