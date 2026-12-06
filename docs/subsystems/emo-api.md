# emo-api

`emo-api` is the typed application/capability layer shared by `emo-cli` and
`emo-mcp`. It contains no channel transport, credential handling, message store,
or policy decision. Those remain in the resident `emo-daemon`.

## Boundary

```text
emo-cli ──┐
          ├── emo-api ── local Unix-socket IPC ── emo-daemon ── channels
emo-mcp ──┘
```

The dependency direction is deliberate: adapters depend on `emo-api`, and
`emo-api` depends on `emo-core` plus `emo-daemon`. The daemon does not depend on
`emo-api`, so it cannot accidentally become a client of its own application
layer.

## Operations

`Application` normalizes and executes the shared use cases:

| Method | Result |
| --- | --- |
| `status` | Start time, memory-ring statistics, task-fact count, active waiters |
| `channels` | Configured channel capabilities |
| `read` | Recent in-memory messages matching conversation/cursor filters |
| `wait` / `wait_with_id` | Daemon-side wait for a match or deadline |
| `cancel` | Cancel an active wait by caller-supplied id |
| `send` | Explicit text/file send after client-side shape and file-root checks |

The daemon remains authoritative for the global send switch, channel and
destination allowlists, rate limits, attachment behavior, and channel support.
The explicit CLI command or MCP tool call is the send-confirmation boundary.

## JSON and errors

`emo-api` owns the stable CLI envelope, operation names, error codes, request-id
generation, and CLI exit-code mapping. See
[ADR 0011](../adr/0011-shared-access-layer.md) for the complete contract.

The envelope is emitted by the CLI adapter, not by MCP. MCP returns tool result
JSON and uses the same `error_code` values inside structured tool errors, so a
CLI and MCP caller can branch on the same classification.

## Wait behavior

`wait` sends `Command::WaitMessages` and holds one daemon-side waiter until a
matching ring message arrives, the deadline expires, another caller cancels the
wait id, the client disconnects, or the daemon stops. The daemon enforces 64
active waiters, a 1..=128-byte wait id, and a 1..=300000-ms timeout.

A deadline is a normal `WaitOutcome { messages, timed_out: true }`. Cancellation
and daemon shutdown are typed errors. Waiter slots are released before terminal
responses are queued, so a slow reader cannot pin the registry.

## Tests

`tests/wait.rs` uses a fake channel and a temporary `EMO_HOME` to cover immediate
matches, deadlines, conversation/cursor filtering, wake-up, cancellation,
client disconnect, daemon restart, waiter limits, and bounded subscription
overflow. The overflow cursor is advisory: messages published between overflow
removal and resubscription are not replayed and may be missed. Tests require no
channel credentials or network.
