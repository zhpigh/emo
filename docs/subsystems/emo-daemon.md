# emo-daemon

`crates/emo-daemon` is the only resident process and the only owner of channel
connections.

## Startup

1. Create `$EMO_HOME` and `$EMO_HOME/run` with mode `0700`.
2. Take an exclusive lock on `run/daemon.lock`. A second daemon for the same
   home fails here, before it opens any channel connection.
3. Open `facts.db` (SQLite WAL) and ensure the task-fact schema exists.
4. Generate a fresh 32-byte capability token and write `run/capability` with
   mode `0600`.
5. Bind `run/emo.sock` with mode `0600`.
6. Call each channel's `connect` hook to open its outbound connection, now that
   the lock proves this process owns the home.
7. Start one pump per configured channel and accept IPC connections.

The lock guarantees a socket left by an earlier process is stale, so it is
removed before binding. Shutdown removes the socket and token. If channel
connection fails, every channel is shut down and the socket/token are removed
before `start` returns the error.

`emo-daemon run` also reads the send policy from the environment at startup:

| Variable | Meaning |
| --- | --- |
| `EMO_ALLOW_SEND` | `1`/`true` (default) or `0`/`false` global send switch |
| `EMO_ALLOWED_CHANNELS` | Optional comma-separated channel allowlist |
| `EMO_ALLOWED_CONVERSATIONS` | Optional comma-separated destination allowlist |

An empty allowlist means no restriction. Set these before exposing the daemon
to a Harness that reads untrusted channel messages.

## Ring

`BoundedRing` is protected by a mutex and stores `InboundMessage` values in
memory. It prunes on push by:

- maximum message count (default `1024`),
- maximum total body bytes (default `8 MiB`),
- TTL (default 10 minutes).

Read supports optional conversation filtering, an `after` message id cursor,
and an upper limit. Conversation listings contain references and counts, not
bodies. Restarting the daemon creates a new empty ring.

## IPC

Newline-delimited JSON over a Unix domain socket. Every request carries
`protocol: 1` and the capability token. The token comparison is constant time.
A wrong token or protocol receives `unauthorized` and the connection closes.

Commands: `ping`, `status`, `stop`, `list_channels`, `list_conversations`,
`read_messages`, `wait_messages`, `cancel_wait`, `send_message`, `subscribe`.

`wait_messages` checks the ring first, then waits on a message-generation watch
for a matching event or deadline. Conversation, `after`, and limit filters are
applied by the daemon. At most 64 waiters may be active; wait ids are 1..=128
bytes and unique while active; deadlines are 1..=300000 ms. A terminal timeout
returns an empty result with `timed_out: true`. `cancel_wait` returns whether an
active id was cancelled. Client disconnect and daemon shutdown remove waiters;
waiter state is never persisted.

`subscribe` registers an in-process subscriber filter. A subscription with a
conversation id receives only events for that conversation; a subscription
without one receives all events. There are at most 64 subscribers, each with a
64-event queue, plus a 128-response connection queue. A connection may have at
most 128 requests in flight. When a subscriber queue fills, the daemon ends the
subscription and emits an out-of-band
`subscription_overflow` carrying the cursor of the last successfully enqueued
event. Clients should resubscribe using that cursor as `after`; `after` is not a
history replay request. Disconnected subscribers are pruned.

## Message flow

Inbound:

1. Channel pump receives plaintext in `SecretBytes`.
2. Validate size against policy.
3. Persist a task fact (no body).
4. Push into the memory ring.
5. Publish to matching subscribers.
6. Log message id, conversation id, channel, size, and retention only.

Outbound:

1. Decode base64 IPC body into `SecretBytes`.
2. Check policy size, allowlists, and rate budget.
3. Delegate to the channel's text/file send.
4. Persist a sent/failed task fact (no body).
5. Log channel, conversation id, message id, and size only.

## Shutdown

`stop` or SIGTERM triggers the watch channel. The accept loop stops, channel
`shutdown` hooks run, and connection tasks get a bounded grace period to abort
their in-flight requests, subscriptions, and writer tasks. Slow clients that do
not finish are aborted before the lock/socket/token are released. The ring is
dropped with the process.

## Tests

`crates/emo-testkit/tests/daemon_e2e.rs` exercises the fake channel round trip,
restart behavior, token rejection, subscription filtering, and token rotation.
`emo-api/tests/wait.rs` covers server-side wait matching, timeout, cancellation,
client disconnect, daemon restart, waiter limits, and bounded subscription
overflow/cursor behavior. `canary.rs` scans the isolated home and log files for
plaintext.
