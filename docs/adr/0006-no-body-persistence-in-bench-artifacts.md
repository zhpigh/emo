# ADR 0006: No message bodies in benchmark artifacts

- Status: accepted
- Date: 2026-12-05

## Context

Benchmarks run hundreds of tool calls and write reports, logs, and fixtures to
disk. ADR 0002's promise — emo 客户端不持久化消息 — would be quietly broken if
any of those artifacts captured a message body. A regression introduced by a
performance change (a new debug log, a verbose report field) must fail loudly,
not ship.

## Decision

1. Benchmark scenarios use a unique in-memory canary string. It travels through
   the same paths a message body would (ring reads, send bodies) but is never
   written to disk by the harness itself.
2. After every benchmark run, and in dedicated tests, artifact names and file
   contents are scanned for the raw canary, padded/unpadded base64 forms, and
   body-shaped JSON keys (`body`, `text`, `content`, `payload`). The scan
   boundary includes report JSON, the isolated temporary daemon home, captured
   stdout/stderr, in-memory server logs, and baseline/candidate JSON. Recursive
   scans include directory and file names, do not follow symlinks, and fail
   closed on symlinks, special files, or a missing, non-directory, or unreadable
   artifact root rather than treating an uninspectable entry as clean. Send
   request bodies remain in memory; their canary is included in every artifact
   scan, so a copied send body is detected. Zero hits is a hard gate: one hit
   fails the run with a non-zero exit code. The scanner reports paths and
   finding kinds, never body content, and redacts a canary embedded in a
   reported path.
3. `perf-guard.json` records `canary_disk_scan_max_hits: 0`. It is a gate, not
   an SLO; it is never loosened.
4. Scenario files contain no credentials. Every mode uses the credential-free
   fixture; the `online` and `e2e` skeletons do not read owner tokens, contact
   real accounts or networks, run a real Harness, or perform real sends.
5. Temporary benchmark homes are deleted after each run; they hold task facts
   (metadata only) and no bodies.

## Alternatives considered

- **Rely on code review:** a single verbose log line defeats it; the canary is
  mechanical.
- **Scan only the report file:** bodies can leak into logs, temp files, or the
  fact store; the scan covers all artifacts the run produces.

## Consequences

- Any feature that writes bodies to disk fails the benchmark immediately.
- Report formats must avoid body-shaped key names even for harmless values, or
  the scanner flags them; that is intended friction.

## Security implications

This ADR strengthens ADR 0002's invariant for the benchmark surface. It adds no
new capability and grants no new access.
