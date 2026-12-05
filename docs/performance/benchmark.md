# emo-bench

Benchmark harness for the five unified tools. It measures the same MCP/CLI
call path a Harness uses — never daemon internals — and enforces the
no-body-in-artifacts gate on every run.

## Responsibility

- Drive `list_channels`, `list_conversations`, `read_messages`,
  `send_message` (dry-run), and `desktop_status` through newline-delimited
  JSON-RPC `tools/call` into `emo-mcp::serve`, backed by an isolated
  fixture daemon ([emo-daemon](../subsystems/emo-daemon.md)) and the in-memory
  fake channels of [emo-testkit](../subsystems/emo-testkit.md).
- Produce p50/p95/p99/max per tool/path/limit variant, plus commit, OS/arch,
  sample count, and scenario. Output contains timings and metadata only.
- Compare runs against [perf-guard.json](perf-guard.json) SLOs and against a
  baseline/candidate pair for A/B deltas.
- Measure the full MCP request/response path, including JSON encoding, decoding,
  and parsing; SLOs use only this full-path timing.
- Fail closed on unknown guard/SLO fields, unknown/missing SLO keys, empty
  metric maps, non-passing canary states, and baseline/candidate schema, key, or
  p95 errors. An explicit `--candidate` is the report checked against SLOs,
  rendered, and written to `--out`; A/B regressions also block by default.
- Scan report JSON, temporary daemon artifact names and contents, captured
  stdout/stderr, server logs, and baseline/candidate JSON for raw and base64
  canaries plus body-shaped keys. Directory names are scanned too; symlinks and
  special files fail closed without being followed, and missing artifact roots
  fail closed. Send bodies stay in memory and their canary is scanned everywhere;
  one hit fails the run
  ([ADR 0006](../adr/0006-no-body-persistence-in-bench-artifacts.md)).

## Modes

| Mode | What it does | Where it runs |
| --- | --- | --- |
| offline | fixture daemon, credential-free | local/operator-run; not currently enforced by CI |
| online | fixture-only skeleton; same credential-free fixture as offline, no real accounts or networks, real sends unsupported | manual/local; `just` recipe uses `status` scenario |
| e2e | fixture-only skeleton; same credential-free fixture as offline, no real Harness, accounts or networks, real sends unsupported | manual/local; `just` recipe uses `status` scenario |

## Entry points

- `cargo run -p emo-bench -- --mode offline --samples 1000 --out docs/performance/benchmark.json`
- `just bench`, `just bench-guard`, `just bench-online`, `just bench-e2e`,
  `just perf` (see [README.md](README.md)).

## CLI options

`--mode`, `--samples`, `--out`, `--guard`, `--baseline`, `--candidate`,
`--scenario` (`five-tools` | `status` | `channels`), `--fail-on-regression`.
Baseline/candidate mode always exits non-zero on regression, and an explicit
candidate is also checked against every configured SLO; `--fail-on-regression`
remains as a compatibility flag for SLO-only runs. The default full guard is
evaluated for `five-tools`; `status` and `channels` skip it unless `--guard` is
explicit.

## Guarantees

- Every mode uses the same credential-free fixture and needs no credentials,
  accounts, or network; `online` and `e2e` are skeleton-only compatibility paths.
- Reports never contain message bodies; fixtures carry ids, timestamps, and
  sizes only. The canary scanner fails the run otherwise.
- Each run owns a unique temporary `EMO_HOME`; the user's daemon and accounts
  are untouched. Once created, the home is removed on normal shutdown and on
  early returns, without scanning or retaining message bodies.
- `just bench-online` and `just bench-e2e` select `--scenario status`; direct
  `five-tools` runs in those modes reject `send_message` before any benchmark
  calls run. Partial scenarios skip the default full `perf-guard.json` because it
  requires the complete `five-tools` metric set; an explicit `--guard` still applies and fails
  closed on missing metrics. Offline send benchmarks are dry-run only, against a
  fake channel. Live send/e2e observation is unverified and unsupported, not
  recorded without thresholds.
- Thresholds follow the ratchet rule in
  [ADR 0007](../adr/0007-perf-slo-and-canary.md): tighten or hold only.
