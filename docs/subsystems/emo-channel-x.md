# X Direct Messages (`emo-channel-x`)

## Status and scope

This crate implements a local-only adapter for X Direct Messages using documented
X API v2 routes at `https://api.x.com`. It uses OAuth 2.0 Authorization Code
with PKCE and user-context access tokens. Implementation does not imply that a
particular app, account, subscription, or endpoint entitlement is available.

The HTTP client explicitly disables reqwest's automatic system/environment
proxies. `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, their lowercase variants, and
OS proxy configuration cannot reroute official X API credential- or body-bearing
traffic through an intermediary. Redirects remain disabled.

Enabled locally:

- Bounded polling of `GET /2/dm_events` with the documented pagination token.
- Reading conversation and participant event routes.
- Sending text to one participant or an existing conversation, only after a
  one-time, target-and-body-bound CLI confirmation.
- Bounded in-memory event-id dedupe and metadata-only ambiguous-send
  reconciliation. Emo never retries a send whose outcome is uncertain.

Disabled:

- Group creation, media upload/download, delete operations, X Activity API
  (XAA) streaming, and webhooks. Their semantics, entitlement, or compatibility
  with emo's constraints are not verified. A public webhook callback would
  violate the no-public-relay/no-cloud-relay design.

## OAuth and credentials

Configure the daemon environment; do not put secrets in the repository or a
plain-text config file. The original owning allocation returned for the access
token is zeroized after its normalized copy is produced, and the configured
copy is retained only in a zeroizing wrapper:

- `EMO_X_ACCESS_TOKEN`: user-context OAuth 2.0 bearer token.
- `EMO_X_CLIENT_ID`: public client id, needed to construct an authorization URL
  or exchange a code outside the adapter.
- `EMO_X_REDIRECT_URI`: exact registered callback URI.
- `EMO_X_USER_ID`: required numeric authenticated account id when an access token
  is configured. It binds the polling cursor to one account and unconditionally
  excludes that account's own sent events from inbound delivery.
- `EMO_X_READINESS`: owner-attested readiness marker; see below.
- `EMO_X_POLL_INTERVAL_SECONDS`: polling interval, 180–3,600 seconds (default
  180). The adapter issues at most one read request per cycle, so the default
  cadence is five requests per fifteen minutes before any explicit send.
- `EMO_X_MAX_RESULTS`: page size, 1–100 (default 50).

The OAuth scopes are exactly `dm.read`, `dm.write`, `tweet.read`, and
`users.read`. App-only bearer tokens are not sufficient for private DM reads or
writes. This slice does not request `offline.access`; access tokens expire and
must be renewed through a separately verified owner-operated authorization
flow. The helper constructs an RFC 7636 S256 PKCE authorization request and
code-exchange form, but it does not run a local callback server or store tokens.
The owner-operated flow is: generate a fresh `PkcePair` and unpredictable
`state`, open the generated authorization URL, verify the callback's `state`
exactly before accepting its code, exchange that code at the official token
endpoint using the generated form, then place the resulting user token into the
approved daemon environment/secret boundary. Do not paste authorization codes,
verifiers, or tokens into chat or logs. To revoke a grant, use the current
official X OAuth revocation procedure at `https://api.x.com/2/oauth2/revoke`;
emo does not retain or revoke tokens automatically.

## Readiness and live acceptance

`emo doctor` reports `ChannelInfo.readiness` separately from the connection bit:

- `missing_credentials`: no access token is configured.
- `implemented_but_unverified`: adapter code exists, but live access has not
  been verified (the default).
- `missing_entitlement`: the owner has recorded that the required product/API
  entitlement is missing. This is an owner-attested local fail-closed marker,
  not an automated or live entitlement check: it disables polling, preparation,
  validation, confirmed sending, and the advertised text-send capability, and no
  request may leave the process while it is set.
- `live_verified`: owner-attested only; set `EMO_X_READINESS=live_verified`
  after completing the acceptance steps below.

Readiness is a per-channel operational state, not a daemon-startup gate. An
unready X channel does not abort startup or unrelated channels; X polling,
preparation, validation, and sends still fail closed through the channel's
readiness checks. Invalid X configuration disables only X and emits a generic
warning without logging configuration values. A corrupt or unreadable X cursor
likewise leaves only X disconnected and does not abort startup of unrelated
channels.

The marker is not an automated X entitlement check and must not be used to
claim support before evidence exists. It also does not verify account activity,
billing, XAA availability, or delivery. Exact live acceptance steps:

1. In the X Developer Console, verify an authorized app and user-context OAuth
   configuration with precisely the four scopes above.
2. Confirm the account/app product entitlement and current DM read/write
   pricing, quotas, limits, and any applicable cap in the Console. Documentation
   has conflicting read-quota descriptions: a current route table lists 15
   requests per 15 minutes per user, while a migration guide describes a shared
   300 GET / 15 minutes for three lookup routes. Treat response headers and
   `429` responses as authoritative; this adapter defaults to one poll every
   three minutes.
3. Verify a user-context token can read the expected account's DMs, then send
   only a harmless test message to an explicitly approved recipient using the
   two-step CLI flow. Confirm the returned event and reconcile an intentionally
   interrupted test only if its outcome is ambiguous.
4. Confirm observed Console billing. Published pricing indicates DM Event Read
   at $0.010/resource, DM interaction create at $0.015/request, and webhook
   received DM delivery at $0.010/event; whether “sent DMs are not billed” and
   the interaction with the 3-million post-read monthly cap are unclear and
   must be resolved before production use.
5. Only then may the owner set `EMO_X_READINESS=live_verified` and document the
   account/app evidence outside this repository. Never commit tokens or evidence
   containing private account information.

No live account, account activity, token, send, entitlement check, billing check,
XAA check, or delivery verification was used to build or locally validate this
adapter.

## CLI send confirmation

Use `user:<participant_id>` to address a participant and
`conversation:<dm_conversation_id>` for an existing conversation. Inbound
envelopes always advertise the latter form for both direct and group DMs, so
an observed conversation id can be passed directly to an authorized reply
without guessing a participant from group membership. For example:

```sh
emo send --channel x --to user:123456789 --text 'approved test message'
```

The first invocation does not send. It displays the target, body size, content
hash, approval id, short-lived confirmation code, and expiry. Review the
recipient and exact command, then repeat it with `--approval-id` and
`--confirmation-code` from that preview. The daemon binds the approval to the
exact target and body hash, consumes it once before network I/O, and expires it
after two minutes. The daemon's shared send-budget admission runs only after that
atomic consumption, so concurrent replays cannot double-charge or double-send.
If budget admission fails, the approval remains consumed and no send is attempted;
the operator must prepare a fresh approval. Send commands use a 45-second IPC
response deadline, longer than the adapter's 30-second HTTP deadline, so the CLI
receives the daemon's explicit sent, failed, or ambiguous outcome instead of a
generic client-side timeout. Do not forward confirmation codes or put them in
logs.

The MCP send tool does not expose approval creation or confirmation. X sends
through MCP fail closed; use the human CLI path. Existing direct-send channels
retain their current behavior.

If X accepts a confirmed send but the subsequent metadata-only task-fact write
fails, the daemon returns `sent_but_recording_failed` and the send still counts
as delivered. That SQLite write runs on a blocking worker rather than the async
executor. The one-time approval is already consumed, so the CLI prints the sent
reference and exits successfully rather than inviting a duplicate send; it does
not print a do-not-retry warning for this success path.

## Privacy, polling, and retries

Bodies are held only in bounded volatile memory and the request/response path;
application-owned response buffers, parsed body fields, attachment keys, and
serialized request bodies use zeroizing storage. DM text and attachment keys
are borrowed as raw JSON tokens and decoded into zeroizing storage so escapes do
not put decoded plaintext in parser scratch space. X problem details are not
decoded or displayed. There is no body persistence,
disk spool, payload logging, telemetry, or cloud relay. Dedupe ids and
ambiguous-send records are bounded and volatile. Ambiguous
records contain only target, body hash, body size, timestamp, and eventual event
id. The X platform itself may retain messages under its own policies.

Polling is outbound HTTPS only. The implementation makes one event-list request
per cycle, defaults to 180 seconds, caps page size at 100, and alternates a
newest-page request with one backlog-page request. This prevents a long
newest-first `next_token` history walk from starving newly arriving DMs. The
initial newest page starts the backlog; after that backlog drains, another
backlog starts only when a full newest page is entirely newer than the durable
seen-event high-water mark. If a fresh or upgraded legacy cursor has no
high-water mark after its initial backlog has drained, a full newest page with
a `next_token` triggers one conservative overflow probe; the page establishes
the mark, so repeated seen history cannot restart the crawl. If a full newest
page has a `next_token` but no valid event-id boundary, polling stops without
advancing rather than silently skipping possible overflow or oscillating on an
unverifiable token. A full page containing any already observed id has room for
all unseen ids on that page and does not restart the crawl. Newest-page events
at or below the high-water mark are treated as already observed even after the
volatile dedupe window evicts them; backlog pages still deliver older history.
While an older backlog token remains active, the durable high-water mark does
not advance, so a newer newest-page overflow frontier cannot be lost when that
older backlog eventually drains. Newest events above the unchanged mark still
deliver, and after the backlog drains the next newest page can establish the
newer overflow token; a long backlog may therefore cause bounded replay rather
than skipped events.
A DM event response must contain the documented `data` array; a page missing it
is rejected as malformed without cursor advancement. Read requests select only
documented `dm_event.fields`:
`attachments,created_at,dm_conversation_id,event_type,id,participant_ids,sender_id,text`.
In particular, `dm_conversation_id`, `participant_ids`, and `sender_id` are event
fields; the latter two are also requested through `expansions` for the
corresponding User objects. Expansion-only requests do not populate the inline
identity fields consumed by the adapter. Event ids must be nonempty ASCII decimal
strings of at most 19 digits. A decodable event with a missing or unrecognized
`event_type` also fails the whole page before either polling lane advances;
ignoring it as metadata while using its id as a boundary could permanently hide
it. A decodable event with an invalid id fails the whole page before either
polling lane advances; skipping it individually could let valid
neighbors become cursor boundaries that permanently hide the invalid event. An
item that cannot be decoded also rejects the whole page before either polling lane
advances; replacing it with a placeholder would discard its raw id while valid
neighbors could still become cursor boundaries. A `MessageCreate` with a valid
numeric id but missing/invalid conversation, sender, or participant identity
likewise fails the page before either polling lane advances; every participant id
must be numeric. A present `created_at` value must be a valid RFC 3339 instant;
invalid calendar dates, times, offsets, or trailing data also fail the page rather
than becoming a fabricated envelope timestamp. Safe valid neighbors may already
have been delivered for these decodable malformed-page cases, but the malformed
event is never used as a cursor boundary and its page token is not persisted, so a
corrected page can be replayed after restart.

The daemon persists a bounded, content-free cursor at
`$EMO_HOME/run/x-poll-cursor.json` (or the selected home's `run` directory). It
contains only a schema version, the authenticated user id, the next polling
lane, an opaque pagination token, a backlog-initialized flag, and the highest
numeric event id observed. Cursor load and atomic save filesystem work runs on
blocking workers rather than Tokio async workers. The file and its atomic
temporary file are owner-only (`0600`) inside the private run directory. It never contains message
bodies, attachment data, sender metadata, or a seen-message ledger.

Transient failures retain the current lane and token so unread backlog pages are
not skipped. Corrupt, oversized, user-mismatched, or explicitly rejected cursors
stop polling rather than resetting to the newest page. Before load, save,
request-token access, or mutation, the only valid uninitialized state is the
untouched cursor: next lane `Newest`, no backlog token, and no high-water mark.
An uninitialized cursor with a backlog token, a high-water mark, or a backlog
request is rejected; any backlog request without a token is also rejected. Those
impossible states could otherwise hide unread history. Cursor-write failure also
stops polling.
After each successful request, emo persists the request position as a one-page
replay checkpoint, not the advanced result position, and only after
the volatile event queue has been observed empty. If queued pages remain, the
previous durable checkpoint is retained. A restart therefore replays from a
position no later than those queued pages instead of advancing past them merely
because they were enqueued. Dedupe remains in memory only: restart may replay
recent events, and a crash after dequeue but before daemon acceptance can still
lose the single in-flight event. This is best-effort at-least-once polling, not a
durable delivery ledger or an exactly-once guarantee.

The adapter honors `retry-after` and pauses only for exhausted rate-limit windows.
When multiple windows are exhausted, it waits for the latest future reset among
them, because every exhausted quota must permit another request. That backoff
replaces the normal polling interval for the next request; the adapter does not
add another full interval after the rate-limit wait.
A future XAA stream/webhook mode remains disabled until current Console
availability, entitlement, pricing, and a design compatible with no public
callback are verified.

There is no documented idempotency key or exactly-once send guarantee. A
connection failure known to precede transmission is classified as not sent; a
timeout (including HTTP 408), in-flight failure, HTTP 5xx response, or successful
response with invalid conversation/event ids is ambiguous because X may have
accepted the DM before the failure. Emo does not retry it. It registers
metadata-only pending state before network I/O, so an own event observed while
the send response is still in flight can reconcile the attempt. A definite
failure removes that pending state; an ambiguous failure retains it. While a
matching target/body outcome remains unresolved, another identical send is
rejected rather than allowed to produce an event that could falsely reconcile
the earlier attempt. Participant and conversation target forms conservatively
conflict when the body and authenticated user match, because they may address
the same direct conversation even though no local mapping between those forms
is available. Expired unresolved records are pruned using the same
bounded window, so this conflict does not block sends forever. Event ids returned
by later confirmed sends are retained in a bounded in-memory exclusion set and
cannot reconcile an earlier ambiguous attempt. If the bounded reconciliation
buffer is full, a new send fails closed rather than evicting an unexpired
unresolved attempt. Cancelling a send future marks its in-flight record as no
longer active, so the unknown outcome remains available for reconciliation but
can expire normally instead of blocking identical sends forever.
Emo then looks for an event sent by the authenticated user within a bounded
window: its timestamp may be no more than one second before the attempt (to
account for API timestamp precision) and no more than two configured polling
intervals plus 60 seconds after it. With the supported 180–3,600 second interval,
that gives a bounded 420–7,260 second post-attempt window. Newest and backlog
reads alternate and each cycle performs at most one read, so a send just after a
newest read may not be observable until the newest read two intervals later;
this window covers that worst-case polling schedule. Participant targets
reconcile only against direct one-to-one events containing exactly the
authenticated user and target participant; group conversations do not qualify.
The event must also match the target and body hash during polling.
Reconciliation remains best effort: poll failures, rate-limit backoff,
cursor-stop conditions, or other scheduling interruptions can still prevent
observation before expiry. It is not proof of exactly-once delivery, and emo
never retries the ambiguous send.

## Plugin v1 migration seam

The X crate implements the unified host `Channel` interface, but the daemon
does not statically link adapters: it loads channels only through installed
runtime plugins. X is therefore staged. Its credential environment variables
are detected at startup and reported as an unbacked staged adapter, and no X
traffic flows until a runtime plugin wrapper is installed. A channel plugin
must be an independently installed artifact, disabled by default, started on
demand as a versioned NDJSON subprocess, and governed by the daemon's existing
policy and explicit send authorization. This lane does not add X's plugin
runtime or couple `emo-core` to one.

The adapter's future plugin capability mapping is `channel.receive_text` plus
`channel.send_text` with `send_scope: conversation`; sending remains off unless
the daemon explicitly authorizes it. The v1 `attachments: false` constraint
matches this adapter's disabled media support. A future manifest may declare
only credential environment-variable names (never values) and review metadata
for `api.x.com` and the OAuth authorization host `x.com`; `network_domains` is
not an OS firewall. The plugin host must continue to keep bodies transient and
must not persist or log them. Until that migration is implemented, the crate is
not an independently installable plugin and must not be described as one.

## Official references

The API base, route paths, scopes, OAuth endpoints, quotas, and pricing above
were verified against the official X developer documentation for this adapter
slice on 2026-12-06. The DM event field and expansion selectors were checked
against the [X API Public Workspace DM event examples](https://www.postman.com/xapidevelopers/x-api-public-workspace/http-request/34902927-ca747f93-37c2-4c2e-83b5-d6ce07de620b)
and the [X API v2 call builder](https://developer.twitter.com/apitools/api?endpoint=%2F2%2Fdm_conversations%2Fwith%2F%7Bparticipant_id%7D%2Fdm_events&method=get).
Recheck the X Developer Console and current official docs before enabling a live
integration because availability and commercial terms can change.
