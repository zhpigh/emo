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
6. Validate enabled plugin packages and construct channel objects. No plugin
   child is started and no outbound channel connection is opened here.
7. Start one pump per configured channel and accept IPC connections. A channel
   pump starts its plugin child lazily on the first receive/send request.

The lock guarantees a socket left by an earlier process is stale, so it is
removed before binding. Shutdown removes the socket and token. If channel
connection fails, every channel is shut down and the socket/token are removed
before `start` returns the error.

`emo-daemon run` also reads the send policy from the environment at startup:

| Variable | Meaning |
| --- | --- |
| `EMO_ALLOW_SEND` | `1`/`true` explicit opt-in; unset or `0`/`false` denies sending (default) |
| `EMO_ALLOWED_CHANNELS` | Optional comma-separated channel allowlist |
| `EMO_ALLOWED_CONVERSATIONS` | Optional comma-separated destination allowlist |

Empty allowlists add no narrowing but never enable sending. Set the global
opt-in and explicit allowlists before exposing the daemon to a Harness that
reads untrusted channel messages.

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
`read_messages`, `send_message`, `subscribe`.

`subscribe` registers an in-process subscriber filter. A subscription with a
conversation id receives only events for that conversation; a subscription
without one receives all events. Disconnected subscribers are pruned.

## Message flow

Inbound:

1. Channel pump asks its plugin for the next event. The host starts the child
   lazily, validates the bounded frame, decodes the body into `SecretBytes`, and
   deduplicates the message id across child restarts.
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

`stop` or SIGTERM triggers the watch channel. The accept loop stops and channel
`shutdown` hooks run. Plugin children receive best-effort graceful shutdown and
are then terminated and joined before the daemon lock is released; an independent
child handle covers a stuck request lock. Subscribers are aborted, the
lock/socket/token are released, and the ring is dropped with the process.

## Tests

`crates/emo-testkit/tests/daemon_e2e.rs` exercises the fake channel round trip,
restart behavior, token rejection, subscription filtering, and token rotation.
`canary.rs` scans the isolated home and log files for plaintext. Plugin package,
protocol, lifecycle, and privacy tests live in `emo-plugin-host` and the
reference plugin crates.
