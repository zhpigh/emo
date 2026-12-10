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

## Stage 2 collaboration sessions

The daemon hosts the Stage 2 collaboration session authority. The contract
types and the deterministic reference model live in the `emo-collab` crate;
the daemon owns the runtime instance. `emo-api` re-exports the whole contract,
so `emo_api::SessionFacts` and friends keep working.

The normative decision is
[ADR 0017](../adr/0017-unified-collaboration-contract.md). PR #115 renumbered
the collaboration ADR to that path and introduced the ADR-numbering guard.

### Identity comes from the connection, never from the request body

Each actor is bound to a credential the client presents on the connection.
The daemon stores only the credential's digest, in memory, and writes the
plaintext to a `0600` file inside the `0700` `run/collab` directory. The
`actor` field in a request body is transport only: the daemon resolves the
acting identity from the presented credential, and refuses a request whose
transport actor names a different actor. A credential that identifies no actor
identifies nobody, and is refused rather than treated as the owner.

The owner credential is written to `run/collab/actor-<owner>` at startup. A
Harness credential is written to `run/collab/actor-<harness>` when the owner
enrolls it. Enrollment is owner-only. The credentials never cross IPC and are
never logged.

### Commands

| Command | Purpose |
| --- | --- |
| `collab` | Run one collaboration operation against the session authority |
| `collab_sessions` | Read the metadata of the sessions the bound actor may observe |
| `collab_put_payload` | Store one transient payload in daemon memory |
| `collab_attach_source` | Bind one inbound channel message body to a session |
| `collab_send` | Send one approved delivery |
| `collab_enroll` | Owner-only: enroll a Harness actor and bind it a credential |

### Bodies stay in memory

No collaboration body is written anywhere. `collab_put_payload` carries a
base64 body that the daemon decodes into a zeroizing buffer and hands to the
session authority; the payload expires with the contract's five-minute TTL and
is dropped on a daemon restart. `collab_attach_source` names an inbound message
by reference only: the daemon reads the body from its own inbound ring, so no
content crosses the socket in either direction. `collab_send` reads the body
from the transient payload, sends it, and drops it; the response carries the
delivery metadata, never the body.

### The delivery path reuses the daemon's destination binding

A delivery's conversation id is an opaque reference for some channels. The
collaboration send path therefore resolves it through the daemon's own
`resolve_destination`, exactly as the ordinary send path does, and applies the
conversation allowlist to the **resolved** target rather than to the opaque
reference. The channel check runs first, so a disabled channel cannot be used
to probe whether a contact reference is known.

A delivery also requires the owner's explicit approval and the owner's
explicit consumption of that approval before it can be sent. The check that
decides this runs **before** the channel adapter is called, and it decides
the whole authorization at once: the delivery is approved, the owner
consumed that approval, the approval is inside its TTL, and the body about
to be sent still carries the digest the approval is bound to. An approval
that was granted but never consumed is refused with `approval_required`, and
an approval that already authorized a send is refused with
`approval_replayed`; in both cases the message never reaches the channel.

The approval authorizes exactly one send. The daemon takes that one send
under the session authority's lock immediately before it calls the adapter,
so two overlapping sends of the same delivery deliver one message and
refuse the other. The channel's own per-send confirmation requirement still
applies: a collaboration delivery is not a bypass of it.

### Session state is memory only

The daemon's `emo-store` schema is unchanged. `task_facts` remains the only
user table, and its column set remains exactly the allowlist. The
collaboration metadata structs are guarded by
`crates/emo-store/tests/architecture.rs`, which fails if one of them gains a
body-carrying field.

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
daemon, and scans the isolated home and captured logs for the canary.
`crates/emo-daemon/tests/collab_e2e.rs` drives the collaboration contract over
the real IPC socket: it enrolls two distinct Harness actors against a real
channel conversation, completes a handoff across them, refuses an impersonating
transport actor, proves a collaboration body never reaches a written artifact,
and proves a delivery resolves its opaque destination before the allowlist
judgement.

`scripts/dev/verify-collaboration.sh` (`just verify-collaboration`) is the
one-command version of the same scenario. It starts a real daemon in a
temporary home, speaks the real IPC protocol over the real Unix socket with
the real capability token, and prints one evidence line per step with its
exit code. It needs no channel credentials and no network access. Plugin package, protocol, lifecycle, and privacy tests live in
`emo-plugin-host` and the reference plugin crates.
