# emo-bench

Benchmark harness for the five unified tools. It measures the same MCP/CLI
call path a Harness uses — never daemon internals — and enforces the
no-body-in-artifacts gate on every run.

## Responsibility

- Drive `list_channels`, `list_conversations`, `read_messages`,
  `send_message` (dry-run), and `desktop_status` through newline-delimited
  JSON-RPC `tools/call` into `emo-mcp::serve`, backed by an isolated
  fixture daemon ([emo-daemon](emo-daemon.md)) and the in-memory fake
  channels of [emo-testkit](emo-testkit.md).
- Produce p50/p95/p99/max per tool/path/limit variant, plus commit, OS/arch,
  sample count, and scenario. Output contains timings and metadata only.
- Compare runs against [docs/performance/perf-guard.json](../performance/perf-guard.json)
  SLOs and against a baseline/candidate pair for A/B deltas.
- Measure the full MCP request/response path, including JSON encoding, decoding,
  and parsing; SLOs use only this full-path timing.
- Fail closed on unknown/missing SLO keys and baseline/candidate schema, key, or
  p95 errors.
- Scan report JSON, temporary daemon artifacts, captured stdout/stderr, server
  logs, and baseline/candidate JSON for the canary and body-shaped keys. Send
  bodies stay in memory and their canary is scanned everywhere; one hit fails
  the run ([ADR 0006](../adr/0006-no-body-persistence-in-bench-artifacts.md)).

## Modes

| Mode | What it does | Where it runs |
| --- | --- | --- |
| offline | fixture daemon, credential-free | CI, every PR |
| online | real channels with owner test accounts | manual/daily; observation-only in this slice |
| e2e | real Harness end to end | manual; observation-only in this slice |

## Entry points

- `cargo run -p emo-bench -- --mode offline --samples 1000 --out docs/performance/benchmark.json`
- `just bench`, `just bench-guard`, `just bench-online`, `just bench-e2e`,
  `just perf` (see [docs/performance/README.md](../performance/README.md)).

## CLI options

`--mode`, `--samples`, `--out`, `--guard`, `--baseline`, `--candidate`,
`--scenario` (`five-tools` | `status` | `channels`), `--fail-on-regression`.

## Guarantees

- Offline mode needs no credentials, accounts, or network.
- Reports never contain message bodies; fixtures carry ids, timestamps, and
  sizes only. The canary scanner fails the run otherwise.
- Each run owns a unique temporary `EMO_HOME`; the user's daemon and accounts
  are untouched, and the home is deleted after the run.
- Send benchmarks are dry-run only, against a fake channel; real sends and the
  e2e round trip are recorded without thresholds in this slice.
- Thresholds follow the ratchet rule in
  [ADR 0007](../adr/0007-perf-slo-and-canary.md): tighten or hold only.
