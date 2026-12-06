# emo-testkit

Credential-free test infrastructure.

## FakeChannel

`FakeChannel` implements the real `Channel` traits. `FakeChannel::new()` returns
the channel and a `FakeInjector`. Tests inject fully-formed inbound messages or
text, and observe outbound records.

`OutboundRecord` stores only kind, byte length, reply target, reference, and a
hash of the body. It never stores plaintext. Downloads write deterministic fake
bytes to a caller-chosen destination and record references.

## Tests built on it

- `daemon_e2e.rs`: send/receive, task facts, restart clears ring and rotates
  token, unauthorized token, subscription routing, redacted debug. It also
  asserts that the home is released deterministically: a replacement daemon
  acquires the same home immediately after shutdown, even while a child parked
  between `fork` and `exec` holds a duplicate of the locked descriptor, and
  repeated start/stop cycles never leave the home locked.
- `canary.rs`: sends a unique string through receive and send, restarts, writes
  captured tracing output to an isolated log, and recursively scans user,
  runtime, database, temp, and log files. Any occurrence fails the test.
- `dingtalk_canary.rs`: runs the same restart-and-scan invariant through the real
  DingTalk adapter with a fake Stream connector and fake HTTP transport. The
  fake transport records only send count, size, and body hash.
- `qq_canary.rs`: runs the same restart-and-scan invariant through the real QQ
  Bot adapter with a fake gateway connector and fake HTTP transport.
- `discord_canary.rs`: runs the same restart-and-scan invariant through the real
  Discord adapter with a fake gateway connector and fake REST transport.
- `discord_lock_order.rs`: asserts a daemon that loses the exclusive home lock
  never opens the Discord gateway, while each lock owner connects exactly once.
- `qq_lock_order.rs`: asserts a daemon that loses the exclusive home lock never
  opens the QQ gateway, while each lock owner connects exactly once.
- `telegram_canary.rs`: exercises real Telegram send/receive with a fake
  transport, then restarts and scans isolated files and logs for plaintext.
- `telegram_lock_order.rs`: asserts only exclusive lock owners start Telegram
  polling and a losing daemon makes zero requests.
- `slack_canary.rs`: exercises real Slack send/receive with a fake AppsNet
  connector and HTTP transport, then scans isolated files and logs for plaintext.
- `slack_lock_order.rs`: asserts only exclusive lock owners start Slack Socket
  Mode and a losing daemon makes zero connector calls or HTTP requests.
- LINE crate tests: an in-process recording transport verifies push requests,
  destination mapping, metadata-only sent references, reply rejection, and
  fail-closed receive. Same-machine loopback mock servers verify the official
  push/reply paths, JSON shapes, bearer/header handling, bounded responses, and
  redacted failures. Architecture tests inspect production source for listener,
  network-override, and capability violations. None contacts LINE or requires
  real credentials.
- `viber_canary.rs`: exercises real Viber outbound authorization with a fake
  transport, then restarts and scans isolated files and logs for plaintext.
- `viber_lock_order.rs`: asserts Viber readiness runs only after an exclusive
  daemon lock and a losing daemon makes zero account-info calls.
- `prompt_injection.rs`: injects `PROMPT_INJECTION_FIXTURES` and asserts they
  round-trip as opaque message data without execution.

These tests need no channel credentials and no network. Feishu, DingTalk, QQ,
and Discord and Telegram parsing use recorded JSON fixtures in their respective
crate fixture directories.

## Canary scope

The canary deliberately scans an isolated `EMO_HOME` rather than the whole user
home. That keeps it deterministic and avoids flagging unrelated files that
happen to contain the marker. It covers the files emo itself can create:
database, WAL/SHM, token, socket path metadata, guide/config not written during
this test, and captured daemon logs.
