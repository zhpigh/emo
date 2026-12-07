# Plugin performance comparison plan

Status: **plan only; no benchmark results are claimed for this change.**

The architecture decision is based on isolation and independent distribution,
not on an assumed performance win. Process startup, JSON serialization, and
separate RSS are expected costs. Measure them before optimizing the protocol or
reconsidering the mechanism.

## Builds to compare

Use the same machine, Rust toolchain, target, and profile. Record both
lockfiles; the plugin arm necessarily adds host/plugin crates and dependencies,
so compare shared dependency versions explicitly rather than claiming the two
commits have identical lockfiles.

| Arm | Source | Channel loading |
| --- | --- | --- |
| Static baseline | PR base `e9f58181abb287f9823ac441e5e13b157113867f` (`master`) in a separate clean worktree | Channel adapters linked into `emo-daemon` |
| Process plugins | This branch | `emo-daemon` plus independently built `emo-plugin-*` executables |

Do not reuse or delete another active worktree. Create a new temporary worktree
for the baseline. Keep `CARGO_BUILD_JOBS=2` unless a coordinator explicitly
allocates a heavier slot.

```sh
# In each clean source tree; these are heavy commands and require a slot.
CARGO_BUILD_JOBS=2 cargo build --release -p emo-daemon -p emo-cli -p emo-mcp
CARGO_BUILD_JOBS=2 cargo build --release \
  -p emo-plugin-feishu -p emo-plugin-wecom -p emo-plugin-codex
```

## Metrics and method

### Binary size

Record byte size and stripped size for `emo-daemon`, `emo-cli`, `emo-mcp`, and
each plugin. Also record the total installed byte size for the same enabled
feature set.

```sh
wc -c target/release/emo-daemon target/release/emo-cli target/release/emo-mcp
wc -c target/release/emo-plugin-feishu target/release/emo-plugin-wecom
strip -x -o /tmp/emo-daemon.stripped target/release/emo-daemon
wc -c /tmp/emo-daemon.stripped
```

Report host binary delta and total-package delta separately. A smaller daemon
alone is not a complete size comparison.

### Cold start

Use a fresh `EMO_HOME` with no channel credentials and measure daemon startup to
the first successful `ping`. Repeat at least 30 times; report median, p95, and
standard deviation. Then enable a fixture channel plugin that performs no
network I/O and measure time to first successful protocol response.

```sh
/usr/bin/time -l target/release/emo-daemon run --home /tmp/emo-perf-home
# In another terminal, poll `emo --home /tmp/emo-perf-home doctor`.
```

The fixture must emit synthetic metadata only. Never use a real channel,
credential, or message body for a benchmark.

### Idle RSS

After startup settles, sample daemon and plugin RSS separately with `ps -o
rss= -p <pid>`. Compare:

1. daemon with no enabled plugins;
2. daemon with one enabled but unused channel plugin (must remain lazy and have
   no child);
3. daemon with one idle fixture plugin child;
4. all three reference plugins installed, with channels disabled.

Report the sum, not only the daemon number, so process isolation is not
miscounted as free memory.

### Message latency

Use a deterministic loopback fixture plugin and the real host protocol. Measure
round-trip host request to valid response for:

- `channel.next_event` timeout;
- one synthetic text event;
- `channel.send_text` against a recording fake transport.

Run at least 1,000 iterations after warm-up. Report median, p95, p99, and
throughput. Keep payload size fixed and synthetic. Compare against the same
fixture behavior through the static adapter arm where feasible. Do not compare
a network channel's internet latency to a local protocol microbenchmark.

## Reproducibility controls

- Pin commit, Rust version, target triple, macOS/Linux version, CPU, and memory.
- Disable telemetry (emo has none) and avoid concurrent builds or tests.
- Use release builds and publish both `Cargo.lock` files with the results.
- Record raw samples and commands with the result; do not publish only a mean.
- Treat crash/restart tests separately from steady-state latency.
- Re-run after changes to frame limits, serialization, process reuse, or restart
  policy.

## Acceptance guidance

The first slice should not regress ordinary channel I/O beyond a small,
repeatable local-protocol overhead. If idle RSS or cold start is unexpectedly
high, first verify that disabled and unused plugins truly have no child.
Optimize only after measurements identify the cost; do not trade away process
isolation or the no-persistence invariant for an unmeasured improvement.
