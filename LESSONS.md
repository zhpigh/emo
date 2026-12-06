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

## Test readiness

- **Seen 6×** across 200 full WeCom suite runs in the PR #13 review (4 at
  base, 2 at the reviewed head): a TCP accept was mistaken for a subscribed
  session. Wait for the channel's connected state before injecting a frame,
  and assert the expected reconnect before shutdown.

## SQLite shutdown and benchmark scans

Seen 2× or more: benchmark CLI tests failed before guard evaluation when the
canary scan raced with SQLite sidecar cleanup. Aborting the async waiter does
not stop a running `spawn_blocking` write. Stop taking new events, wait for
started writes before releasing the home lock, and keep the canary scan
fail-closed rather than skipping files that disappear.

## Releasing a flock home lock

Seen 2× or more: a second `start()` on one home failed with `emo-daemon is
already running for this home` after the first daemon had already shut down.
A `flock` lock belongs to its open file description, so a child that inherits
the locked descriptor across `fork` keeps the lock alive for as long as it is
between `fork` and `exec`. Closing the descriptor does not release it. Unlock
the description explicitly before closing it, and assert that a replacement
owner acquires the home immediately after shutdown.

Two traps when testing this. `Command::spawn` returns only after the child
has exec'd, so a child parked in `pre_exec` needs its own thread plus a
handshake byte, and the caller must release the child before joining that
thread. And a test that parks the child in `pre_exec` inherits *every*
descriptor the parent has open, so the parent must not hold descriptors that
the test asserts on afterwards.
