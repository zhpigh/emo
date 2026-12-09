# ADR 0018: Shared typed access layer and bounded daemon waits

- Status: Accepted
- Date: 2026-12-05

## Context

`emo-cli` and `emo-mcp` are two stateless adapters over the same resident
`emo-daemon`, but their request normalization, response mapping, and error
handling had diverged. In particular, CLI JSON output was not a stable contract,
and `recv --wait` was a client polling loop rather than a daemon operation.

The access layer must not become a second authority. Channel connections,
policy, destination allowlists, rate limits, attachment handling, and message
retention remain daemon responsibilities. Message bodies remain in memory only.

## Decision

### 1. `emo-api` owns shared use cases

Add the `emo-api` crate between the adapters and `emo-daemon`. It owns typed
requests and results for:

- daemon status,
- channel capability listing,
- message read,
- message send,
- daemon-side message wait,
- wait cancellation.

`emo-cli` and `emo-mcp` translate their surface-specific arguments into
`emo-api` types and translate those results back. `emo-daemon` does not depend
on `emo-api`, so there is no dependency cycle and the daemon remains the sole
policy authority.

`Application::send` performs only client-side shape/file-root handling. The
daemon still checks the global send switch, channel and destination allowlists,
message size, rate budget, and channel support before any send. The explicit
`emo send` command or MCP `send_message` call is the user-confirmation boundary;
neither adapter auto-sends in response to inbound content.

### 2. Stable CLI JSON envelope

The shared CLI operations emit one newline-delimited JSON envelope:

```json
{
  "ok": true,
  "data": { "kind": "wait", "messages": [], "timed_out": true },
  "meta": {
    "protocol": 1,
    "operation": "messages_wait",
    "request_id": "wait-0123456789abcdef"
  }
}
```

`data` and `error` are mutually exclusive. `meta.request_id` is generated once
per CLI invocation and is preserved even when daemon connection fails. The
`operation` value identifies the shared use case, not the adapter spelling.

JSON successes go to stdout. JSON failures go to stderr as an envelope with
`ok: false`, and stdout remains empty. This includes command-line parse failures,
which use `operation: "unknown"` and a generic diagnostic rather than echoing
untrusted argument values. Human-mode diagnostics also go to stderr. The
envelope protocol is currently `1`; incompatible changes require a version
bump.

### 3. Stable error codes and exit codes

Error codes are fixed identifiers. Messages are diagnostic prose and are not
part of the machine contract.

| `error.code` | Meaning | CLI exit code |
| --- | --- | --- |
| `invalid_input` | Invalid arguments or wait bounds | 2 |
| `policy_denied`, `unauthorized` | Daemon policy or capability rejection | 3 |
| `not_found`, `desktop_not_found` | Requested item or connector is absent | 4 |
| `timeout` | Client/daemon request deadline expired | 5 |
| `cancelled` | Active wait was cancelled | 6 |
| `message_too_large`, `rate_limited`, `waiter_limit` | A size, rate, or waiter bound was exceeded | 7 |
| `daemon_unavailable`, `daemon_stopping` | Daemon cannot serve or is shutting down | 8 |
| other codes | Unexpected internal, IPC, channel, or JSON failure | 1 |

Successful commands exit `0`. A wait deadline is a successful result
(`timed_out: true`), not exit code `5`.

### 4. Bounded `messages.wait`

`wait_messages` is a daemon IPC command. The daemon first checks the memory ring
using the requested conversation, `after` cursor, and limit. If no message
matches, the daemon waits on the ring generation watch until one arrives or the
deadline expires.

Bounds:

- at most `64` active waiters per daemon;
- `wait_id` must be 1 through 128 bytes and unique among active waiters;
- `timeout_ms` must be 1 through `300000`;
- result limit is clamped to 1 through 100;
- at most `128` requests may be in flight on one IPC connection.

A separate caller can cancel an active wait with `cancel_wait` and its
`wait_id`. Cancellation of an absent or completed wait returns
`cancelled: false`. Timeout returns `messages: []` and `timed_out: true`.

Waiters are registered in a daemon-wide bounded registry, tied to the connection
task that owns them, and removed when the terminal response is produced, the
client disconnects, or the connection is aborted. Daemon shutdown lets connection
tasks observe the shutdown signal and cancel their request, subscription, and
writer tasks before a bounded grace period expires. There are no persistent
waiter records and therefore no restart orphans.

### 5. Bounded `subscribe`

`subscribe` remains available for streaming clients, with explicit bounds:

- at most `64` subscribers per daemon;
- at most `64` queued events per subscriber;
- at most `128` queued responses per connection.

A subscriber that stops draining its queue is removed from the active
subscriber list when its queue fills. The server drains events that were already
enqueued before it emits `subscription_overflow` with the cursor of the last
message successfully queued for delivery. The notification cannot be dropped by
the full event queue. The subscription ends on overflow; the client can
resubscribe with that cursor as its new `after` value.

`after` is advisory resume metadata, not a replay request: the daemon does not
replay ring history. Messages published after removal and before the replacement
subscription is registered can be missed; a new subscription receives only
events published after registration.
Disconnected subscribers are pruned, and all subscription tasks are aborted on
daemon shutdown.

## Compatibility

- Existing human `setup`, `doctor`, `send`, and `recv` behavior is preserved.
- `send --text` remains accepted for compatibility. New automation should use
  `send --text-stdin`, which keeps the body out of argv and shell history.
- `recv --wait` now blocks inside the daemon instead of polling every 200 ms.
  `--timeout` is seconds and defaults to a one-second client-side minimum when
  `--wait` is supplied without an explicit value.
- `recv --wait-id` and `cancel-wait` are additive. Without `--wait-id`, the CLI
  generates an id.
- Shared CLI JSON commands move from ad-hoc output to the envelope in this ADR.
  `setup`, `doctor`, and desktop inspection commands retain their existing
  presentation and are outside the shared Phase 1 envelope.
- MCP `read_messages` and `send_message` result shapes remain compatible. The
  additive `wait_messages` and `cancel_wait` tools use the same `emo-api`
  operations as the CLI. MCP processes up to `64` requests concurrently, so a
  `cancel_wait` call can interrupt a `wait_messages` call on the same stdio
  connection.

## Consequences

- CLI and MCP now classify and return shared operations consistently.
- Automation has a versioned JSON contract and stable process exit status.
- A slow or vanished client cannot create an unbounded waiter or subscriber
  registry.
- Wait cancellation and overflow recovery require callers to retain a wait id
  or cursor, respectively; those values contain references only.
- No body, token, raw sender id, attachment key, or untrusted path is added to
  logs, task facts, or test artifacts by this change.
