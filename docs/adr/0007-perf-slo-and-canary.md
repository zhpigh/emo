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
| `send_message` real send, e2e canary round trip | future owner-approved study; not implemented, observed or thresholded in this slice |

First schema-2 full-path offline measurements (macos-aarch64, 1000 samples,
2026-12-05) were well inside these targets: `desktop_status` ~0.34 ms,
`read_messages(1)` ~0.30 ms, and `list_conversations(20)` ~0.23 ms p95. The
headroom is intentional: the loop must catch regressions, not celebrate margin.

Rules:

1. Thresholds may only tighten or hold (ratchet). Loosening requires owner
   review, and this ADR's revision log must record the reason.
2. ADR numbers are documentation; `perf-guard.json` is authoritative. Every
   threshold change updates both in the same commit.
3. Offline mode is the only guarded mode. Benchmark guards are local/operator-run
   and not currently enforced by CI. Online and e2e modes are skeleton-only paths
   over the same credential-free fixture; their `just` recipes use the `status`
   scenario, while direct default `five-tools` runs reject `send_message` before
   any benchmark calls run. Partial scenarios skip the default full guard because
   it requires the complete `five-tools` metric set; an explicit `--guard` still applies and fails closed on
   missing metrics. They do not contact real accounts or networks, do not run a
   real Harness, and do not support real sends. Live send/e2e observation remains
   unverified and unsupported; any future live study needs separate owner approval
   and verified evidence before it can inform SLOs.
4. New SLOs are added when a measurement exists, not before.
5. Every shipped SLO key is validated on every guarded run. Unknown guard or
   SLO fields, unknown keys, missing report metrics, missing/null p95 values,
   and empty metric maps fail closed. Guard read/parse diagnostics are fixed
   categories with at most line/column; they never include the user-controlled
   path, unknown field name, or raw input snippet. A report passes only with an
   explicit passing canary scan and zero canary hits; failed or unexecuted
   scans never print a pass.
6. Baseline/candidate comparison fails closed on missing or malformed files,
   schema-1 reports, metric-key mismatch, empty metric maps, non-passing canary
   states, and missing/null p95 values. It never prints a pass after a
   comparison error.
7. An explicit `--candidate` is the effective report for SLO evaluation,
   rendering, and `--out`; a fresh passing run cannot mask its SLO violation.
   A/B comparison is blocking by default. A candidate p95 more than 10% above
   its baseline exits non-zero without requiring `--fail-on-regression`; that
   compatibility flag is needed only to make an SLO-only run blocking.
8. A benchmark fails if its in-process MCP server returns an error, panics, is
   cancelled, or exits abnormally during shutdown, including after the final
   response.

## Revision log

- 2026-12-05: initial values from the performance RSI report §3.3; first-slice
  offline fixture measurements recorded, no threshold changes.
- 2026-12-05: regenerated schema-2 full-path measurements and tightened
  fail-closed behavior for canaries, empty reports, A/B comparisons, schema
  migration, and MCP server shutdown; no threshold changes.
- 2026-12-05: reject unknown guard/SLO fields and apply explicit SLOs to an
  explicit candidate; no threshold changes.
- 2026-12-05: keep guard read/parse diagnostics free of untrusted paths, field
  names, and input snippets; no threshold changes.
- 2026-12-06: clarify that online/e2e modes are fixture-only skeletons and live
  send/e2e observation remains unsupported; no threshold changes.
- 2026-12-06: document safe `status` defaults for the skeleton recipes and clarify
  that benchmark guards are operator-run rather than CI-enforced; no threshold
  changes.
- 2026-12-06: skip the default full guard for partial scenarios unless `--guard`
  is explicit; explicit guards remain fail-closed and no thresholds change.

## Consequences

- A slow candidate can be blocked before release when an operator runs
  `just bench-guard`; this gate is not currently enforced by CI.
- Thresholds measured on the fixture daemon say nothing about real-platform
  latency. Live send/e2e observation remains unverified and unsupported; any
  future verified online baseline may inform, but not automatically change,
  these SLOs.

## Security implications

The canary gate is part of the SLO set and inherits ADR 0006's rules: zero
tolerance for bodies in artifacts, enforced by the same run that measures
latency.
