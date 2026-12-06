# Lessons

## `Seen N×` convention

Use `Seen N×` for a repeated, harmless event that should be observable without
producing one log line per occurrence. Examples: a duplicate platform message
id, a retry with the same correlation id, or repeated suppressed heartbeats.

Rules:

1. Count only within the relevant in-memory scope and reset when that scope is
   intentionally recreated (for example daemon restart).
2. Never include the event body, secret, or full payload in the aggregate log.
3. Keep bounded counters and expiry so dedupe state cannot grow without limit.
4. If the event is not actually known to be a duplicate, say `retry` or
   `possible duplicate`; do not assert `Seen` prematurely.

Current use: Feishu suppresses duplicate `message_id` values and logs
`Seen {count}× duplicate Feishu event`; DingTalk suppresses duplicate `msgId`
values and logs `Seen {count}× duplicate DingTalk event`; QQ suppresses
duplicate event `id` values and logs `Seen {count}× duplicate QQ event`; WeCom
suppresses duplicate `msgid` values and logs `Seen {count}× duplicate WeCom
event`.

## Process test fixtures

- Seen 2×: the broken MCP server fixture failed the `initialize` assertion on
  Linux CI. A child that exits immediately can close stdin before the probe
  writes, so the probe may fail at the write rather than the response read.
  For a missing-response test, have the child read the request before exiting
  and assert the exact missing-response error.

## Test readiness

- **Seen 6×** across 200 full WeCom suite runs in the PR #13 review (4 at
  base, 2 at the reviewed head): a TCP accept was mistaken for a subscribed
  session. Wait for the channel's connected state before injecting a frame,
  and assert the expected reconnect before shutdown.
- **Seen 2×** in X PR #32 review: paused-clock polling regressions first
  asserted the advanced cursor instead of the persisted pre-request replay
  checkpoint, then clock advances were found to race the poller's next sleep
  registration. Assert the documented checkpoint semantics and advance only
  until the expected request is observed.

## YAML mutation validation

- **Seen 5×** in exact-head Harness reviews: validation accepted configuration that
  setup later mutated through root merges, document-root aliases, consumer-equivalent
  YAML 1.1 key collisions (including single-letter boolean aliases), or inherited
  includes. Validate the complete effective-configuration and mutation-observation
  path, including tagged roots,
  consumer key identities, and include-bearing ancestors, and add a hermetic
  no-write regression for every accepted shape that could propagate or override an
  insertion.

## SQLite shutdown and benchmark scans

Seen 2× or more: benchmark CLI tests failed before guard evaluation when the
canary scan raced with SQLite sidecar cleanup. Aborting the async waiter does
not stop a running `spawn_blocking` write. Stop taking new events, wait for
started writes before releasing the home lock, and keep the canary scan
fail-closed rather than skipping files that disappear.
