# emo-daemon

`crates/emo-daemon` is the only resident process and the only owner of channel
connections.

## Startup

1. Create `$EMO_HOME` and `$EMO_HOME/run` with mode `0700`.
2. Take an exclusive lock on `run/daemon.lock`. A second daemon for the same
   home fails here, before it opens any channel connection. The lock is
   released explicitly on shutdown, not by closing the descriptor, so the home
   is immediately available to a replacement daemon.
3. Open `facts.db` (SQLite WAL) and ensure the task-fact schema exists.
4. Generate a fresh 32-byte capability token and write `run/capability` with
   mode `0600`.
5. Bind `run/emo.sock` with mode `0600`.
6. Inside the lock, validate enabled plugin packages and construct the channel
   set: configured host-native adapters are built from the daemon environment,
   plugin-backed channels (Feishu, WeCom) come from enabled plugins, and the two
   sets are merged. A channel id supplied by both paths fails startup instead of
   loading twice. No plugin child is started and no outbound channel connection
   is opened here.
7. If Webhook ingress is configured, bind the private `0600` Unix-domain socket
   `run/webhook.sock` and start its bounded in-memory event pump. No TCP host or
   port is configurable. The Xiaohongshu GET-handshake handler is registered
   from its Webhook connection profiles.
8. Start one pump per configured channel and accept IPC connections. A channel
   pump starts its plugin child lazily on the first receive/send request.

The lock guarantees a socket left by an earlier process is stale, so it is
removed before binding. Shutdown removes the IPC socket, token, and Webhook
socket. If the Webhook listener closes unexpectedly, the daemon marks it
unavailable, stops the Webhook pump, shuts down channel connections, removes
runtime socket state, and degrades connection diagnostics. If channel connection
fails, every channel is shut down and the socket/token are removed before
`start` returns the error.

`emo-daemon run` also reads the send policy from the environment at startup:

| Variable | Meaning |
| --- | --- |
| `EMO_ALLOW_SEND` | `1`/`true` to explicitly enable sending; `0`/`false` or unset (default) denies sending |
| `EMO_ALLOWED_CHANNELS` | Optional comma-separated channel allowlist |
| `EMO_ALLOWED_CONVERSATIONS` | Optional comma-separated destination allowlist |
| `EMO_LINE_SEND_CONFIRMATION_KEY` | Owner-only LINE operation confirmation key, at least 32 bytes |

Empty allowlists add no narrowing but never enable sending. Set the global
opt-in and explicit allowlists before exposing the daemon to a Harness that
reads untrusted channel messages.

An empty allowlist means no restriction for existing channels. LINE is stricter:
the daemon requires an exact `line` channel grant and an exact destination grant,
even when both lists would otherwise be empty. It also requires
`EMO_LINE_SEND_CONFIRMATION_KEY` (at least 32 bytes), loaded into daemon memory
at startup and shared only with the owner approval terminal. Direct LINE
`send_message` requests are rejected after authorization but before decoding,
budget charging, or channel lookup. A `prepare_line_send` request returns an
expiring, memory-only operation; `confirm_line_send` requires an HMAC-SHA256 proof
bound to operation id and the operation digest, then atomically consumes the
operation before post-approval authorization, request/channel checks, budget, and
the adapter path. Missing or incapable channels report `channel_unavailable`
before budget charging; desktop text readiness remains adapter-authoritative so
detailed desktop failures are preserved. The default expiry is five minutes, and
the pending registry is bounded to 64 operations. MCP cannot confirm. Set explicit
grants before exposing the daemon to a Harness that reads untrusted channel
messages.

When configured through `EMO_LINE_CHANNEL_ACCESS_TOKEN`, LINE registers an
outbound-only host-native adapter after the exclusive lock is acquired. It performs no connection or live verification during construction,
reports `connected: false`, and its `EventSource::next_event()` immediately
returns `None`, so the daemon pump exits without creating inbound events or
spinning. Text sends still pass through the same policy/budget path with the
stricter LINE grant and can only use explicit LINE push targets; `reply_to` is
rejected. This is not a connected LINE receive channel. See
[emo-channel-line](emo-channel-line.md).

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
New CLI/MCP clients require `desktop_contract: "wechat_detection_only_v1"`
in a correlated Pong on the same connection before sending an operational
request. Stop remains available to the operator for the legacy protocol;
`stopping` acknowledges the request, not process exit or lock release. See
[the same-home migration procedure](emo-channel-wechat-desktop.md#upgrade-an-existing-home).

Commands: `ping`, `status`, `stop`, `list_channels`, `list_connections`,
`connection_status`, `list_conversations`, `read_messages`, `prepare_email`,
`review_email`, `approve_email`, `wait_messages`, `cancel_wait`,
`send_message`, `prepare_send`, `send_message_confirmed`, `prepare_line_send`,
`get_line_send_pending`, `confirm_line_send`, `subscribe`, `desktop_status`,
`list_desktop_conversations`, `read_desktop_conversation`,
`wechat_login_start`, `wechat_login_status`, `wechat_logout`.

Owner-only WeChat iLink login commands: `wechat_login_start` returns the QR
content and an opaque login id, `wechat_login_status` runs one official long
poll and returns a redacted state, and `wechat_logout` revokes and zeroizes
the in-memory session. The bot token never crosses IPC. These commands are
authorized by the channel opt-in alone, not by the send policy, because a
login is not an outbound action; sending keeps its own separate fail-closed
authorization and per-send confirmation boundary. Each login status poll
consumes the same sliding-window budget as the other blocking channel calls.

`wait_messages` checks the ring first, then waits on a message-generation watch
for a matching event or deadline. Conversation, `after`, and limit filters are
applied by the daemon. At most 64 waiters may be active; wait ids are 1..=128
bytes and unique while active; deadlines are 1..=300000 ms. A terminal timeout
returns an empty result with `timed_out: true`. `cancel_wait` returns whether an
active id was cancelled. Client disconnect and daemon shutdown remove waiters;
waiter state is never persisted.
`connection_status`, `list_conversations`, `read_messages`, `send_message`,
`prepare_line_send`, `get_line_send_pending`, `confirm_line_send`, `subscribe`,
`wechat_login_start`, `wechat_login_status`, `wechat_logout`.

`subscribe` registers an in-process subscriber filter. A subscription with a
conversation id receives only events for that conversation; a subscription
without one receives all events. There are at most 64 subscribers, each with a
64-event queue, plus a 128-response connection queue. A connection may have at
most 128 requests in flight. When a subscriber queue fills, the daemon ends the
subscription and emits an out-of-band
`subscription_overflow` carrying the cursor of the last successfully enqueued
event. Clients may resubscribe using that cursor as advisory `after` metadata;
`after` is not a history replay request, and events published between removal
and replacement registration can be missed. Disconnected subscribers are pruned.

## Message flow

Inbound:

1. Channel pump asks its plugin for the next event, or the private Unix-socket
   Webhook pump receives a verified, normalized in-memory event from an installed
   adapter. The plugin host starts its child lazily, validates the bounded frame,
   decodes the body into `SecretBytes`, and deduplicates the message id across
   child restarts.
2. Validate size against policy.
3. Persist a task fact (no body).
4. Push into the memory ring.
5. Publish to matching subscribers.
6. Log message id, conversation id, channel, size, and retention only.

Webhook ACK is returned after verification and successful daemon acceptance,
including task-fact storage, ring retention, and subscriber publication. The
dedup entry is committed only for that accepted result; rejection, downstream
failure, or timeout rolls it back for a safe retry. Queue full returns `429`;
policy rejection returns `403`; and unavailable daemon, listener, profile,
adapter, verifier, or acceptance path returns `503`. The gateway must not
translate any failure into platform success.

Outbound:

1. Decode base64 IPC body into `SecretBytes`.
2. Check policy size, allowlists, and rate budget.
3. Delegate to the channel's text/file send.
4. Persist a sent task fact on success, or a failed task fact only for a
   definitive channel failure (no body). If the channel definitively accepted the
   send but sent-fact storage fails, return `sent_but_recording_failed` with the
   authoritative `SentRef`, write no failed fact, and never retry automatically.
   If the exact LINE channel or destination grant is revoked or unavailable after
   preparation, confirmation returns `channel_authorization_revoked`, clients map
   it to `EmoError::ChannelAuthorizationRevoked`, and the consumed approval
   neither charges budget nor calls the adapter. Malformed, expired, or replayed
   proof remains `line_confirmation_rejected`; fresh preparation fails closed
   until the owner restores and reviews the grant. An indeterminate delivery
   outcome writes neither fact; LINE confirmation returns
   `delivery_outcome_unknown`, clients map it to
   `EmoError::DeliveryOutcomeUnknown`, and no automatic retry or reapproval occurs.
   `sent_but_recording_failed` is a success outcome that stays distinguishable on
   the wire and is never retried automatically; replay remains rejected, and the
   integrated one-slot budget regression proves that immediate fresh
   confirmation cannot issue a second POST. For ambiguous LINE
   HTTP statuses, including 5xx, or malformed confirmation IPC responses, clients
   likewise return the typed unknown outcome rather than a definitive rejection.
5. Log channel, conversation id, message id, and size only.

## Shutdown

`stop` or SIGTERM triggers the watch channel. The accept loop stops, the
Webhook listener and pump stop, and channel `shutdown` hooks run concurrently.
Plugin children receive best-effort graceful shutdown and are then terminated
and joined before the daemon lock is released; an independent child handle
covers a stuck request lock. Connection tasks get a bounded grace period to
abort their in-flight requests, subscriptions, and writer tasks; slow clients
that do not finish are aborted. Pending blocking store work finishes before
runtime files are released, then the lock/socket/token are released. The
Webhook queue and ring are dropped with the process; neither is spooled to disk.

The home lock belongs to its open file description, not to the process. A child
that inherits the locked descriptor across `fork` holds a duplicate of that
description for as long as it is between `fork` and `exec`. The daemon
therefore unlocks the description explicitly when it releases the home.
Closing the descriptor alone would leave the lock held while such a duplicate
exists, and the next daemon for the same home would be refused with
`emo-daemon is already running for this home`.

## Tests

`crates/emo-testkit/tests/daemon_e2e.rs` exercises the fake channel round trip,
restart behavior, token rejection, subscription filtering, and token rotation.
`emo-api/tests/wait.rs` covers server-side wait matching, timeout, cancellation,
client disconnect, daemon restart, waiter limits, and bounded subscription
overflow/cursor behavior. `canary.rs` scans the isolated home and log files for
plaintext. `crates/emo-testkit/tests/webhook_canary.rs` sends a unique body
through HTTP over the private Webhook Unix socket, verifies memory-ring delivery,
restarts the daemon, and scans the isolated home and captured logs for the canary.
`canary.rs` scans the isolated home and log files for plaintext. A daemon unit
regression combines the real LINE transport with a loopback HTTP mock and a
SQLite failure trigger to prove post-success fact-storage failure returns the
sent reference, writes no fact, and never issues a second POST on replay or
immediate reapproval.
`crates/emo-testkit/tests/webhook_canary.rs` sends a unique body through HTTP
over the private Webhook Unix socket, verifies memory-ring delivery, restarts the
daemon, and scans the isolated home and captured logs for the canary. Plugin
package, protocol, lifecycle, and privacy tests live in `emo-plugin-host` and
the reference plugin crates.
