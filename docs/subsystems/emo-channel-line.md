# emo-channel-line

## Status and boundary

`emo-channel-line` is an **outbound-only, partial** official LINE Messaging API
slice. It implements the official push client, configuration, local readiness,
and a fail-closed receive state. The public low-level transport also implements the
official reply client, but the daemon cannot supply a verified reply token in
this slice and does not expose reply through CLI or MCP.

**Full item completion remains blocked until an owner-approved inbound path
exists.** LINE inbound normally requires a public HTTPS webhook. The owner has
paused public ingress and all cloud relays, so this crate adds no public
listener, TCP socket, tunnel, VPS reverse proxy, relay, or desktop/unofficial
fallback. A local mock server is test evidence only, not platform connectivity.

The channel id is `line` and the display name is `LINE`.

## Official facts used

Verified against LY Corporation's official LINE documentation:

- [Messaging API reference](https://developers.line.biz/en/reference/messaging-api/)
- [Messaging API no-JavaScript reference](https://developers.line.biz/en/reference/messaging-api/nojs/)
- [Send messages](https://developers.line.biz/en/docs/messaging-api/sending-messages)
- [Receive messages](https://developers.line.biz/en/docs/messaging-api/receiving-messages)
- [Verify webhook signatures](https://developers.line.biz/en/docs/messaging-api/verify-webhook-signature)
- [Channel access tokens](https://developers.line.biz/en/docs/basics/channel-access-token/)
- [Development guidelines](https://developers.line.biz/en/docs/messaging-api/development-guidelines/)

The implemented endpoints are:

- `POST https://api.line.me/v2/bot/message/push`
- `POST https://api.line.me/v2/bot/message/reply`

Requests use `Content-Type: application/json` and
`Authorization: Bearer {channel access token}`. The API base is not
configurable. Redirects are disabled, ambient/system and explicitly configured
proxies are disabled, responses are bounded to 64 KiB, and transport errors never
include response bodies, URLs, targets, tokens, or message text.

Push accepts a raw `userId`, `groupId`, or `roomId`. Reply accepts a
`replyToken`. Both requests contain one text message in this slice; LINE permits
up to five message objects, but emo does not expose batching. Outbound text is
limited to 5,000 UTF-16 code units, so astral characters count as two units.
Success requires HTTP 200 and a positive numeric `sentMessages[].id`; emo accepts
both the string id in LINE's OpenAPI schema and the numeric id shown in LINE's
no-JavaScript reference, and stores only that returned reference in task facts.
HTTP 400, 404, and 413 are treated as definitive request rejections; HTTP 401 is
an invalid or expired credential failure; HTTP 403 is a permission denial; and
HTTP 429 is rate limiting. Every other non-200 status, including gateway and
backend 5xx responses, is an unknown delivery outcome because the server response
alone cannot prove that the push was not accepted. No response body is included
in diagnostics.

Reply tokens are single-use and short-lived. LINE documents a one-minute limit
and says callers should not rely on that limit. Because receive is blocked, emo
has no authenticated source for a fresh token and the daemon rejects
`reply_to` rather than guessing, caching, or replaying one.

## Configuration

Set these environment variables in the daemon process. The repository contains
only their names, never values:

- `EMO_LINE_CHANNEL_ACCESS_TOKEN` — official channel access token, required for
  push.
- `EMO_LINE_CHANNEL_SECRET` — official channel secret, optional for push and
  required before any future inbound webhook signature verifier can be enabled.
- `EMO_LINE_SEND_CONFIRMATION_KEY` — owner-only HMAC-SHA256 key of at least
  32 bytes, required for every send approval. It is not a LINE credential and
  must be available to the daemon and to the owner approval terminal, never to
  an agent or MCP process.

A missing or short confirmation key makes LINE sends fail closed. The access
token and channel secret alone configure the adapter but do not authorize a
send. A secret without a token
fails closed. Missing both values disables LINE; empty, non-UTF-8, whitespace, or
oversized supplied values fail closed with content-free diagnostics. Values are
held in zeroizing secret storage and redacted from `Debug`. Configuration
parsing does not perform network I/O; channel construction happens before the
daemon lock, and no connection is opened by this slice.

The token is sent only to the pinned official `api.line.me` host. The optional
secret is retained only as a credential reference for future verification and is
not used to claim receive works. Push does not require the channel secret under
the official API contract.

## Send authorization and destinations

All sends still pass through the daemon's existing policy and sliding-window
budget. There is no auto-reply, forwarding, bulk send, or send-on-receive path.
LINE is deliberately stricter than the inherited policy: credentials alone never
authorize a send, and empty allowlists do not grant LINE access. The daemon
requires an exact `line` channel grant and an exact destination grant before it
charges budget or calls the adapter.

Every LINE send also requires daemon-enforced, operation-bound owner
confirmation. A direct IPC `send_message` for `line` is rejected after the
authorization gate but before decoding, recipient/content/channel checks, budget
charging, or adapter execution, including for a permanently allowlisted
destination. MCP and CLI therefore cannot bypass this boundary.

The confirmation flow is:

1. `prepare_line_send` validates the exact channel grant, destination, UTF-8
   text, 5,000 UTF-16-code-unit limit, and policy size limit. It stores a
   memory-only pending operation containing the full outbound bytes, their
   SHA-256 digest, a domain-separated operation digest, and a monotonic deadline,
   but returns only metadata to the caller. It does not charge budget or call the
   adapter.
2. The owner retrieves and inspects the exact destination and content, then runs
   `emo approve-line-send <operation_id>` with `EMO_LINE_SEND_CONFIRMATION_KEY`
   set and both stdin and stderr attached to visible interactive terminals. The
   preview escapes backslashes, controls, line separators, and Unicode 16.0
   format controls (General Category `Cf`, including ZERO WIDTH
   SPACE/JOINER/NON-JOINER and the reserved deprecated U+206A–U+206F formatting
   range).
   `emo send --channel line` uses the same
   prepare/inspect/confirm flow; non-interactive invocation returns metadata and
   leaves the body in the daemon. MCP returns `owner_confirmation_required` and
   cannot approve on the owner's behalf.
3. The owner terminal computes an HMAC-SHA256 proof over the unguessable
   operation id and operation digest. The digest binds channel `line`, operation
   kind `push-text-v1`, destination, and the full message bytes.
4. `confirm_line_send` validates the proof and atomically consumes the pending
   operation before any post-approval check. Current authorization, recipient and
   content validation, channel existence/capability, and only then budget charging
   and adapter execution occur in that order. Desktop text readiness remains
   authoritative inside the adapter so detailed desktop failures are preserved.
   If the exact channel or destination grant that authorized preparation is
   revoked or unavailable when confirmation arrives, the daemon returns the
   distinct `channel_authorization_revoked` IPC error, typed by clients as
   `EmoError::ChannelAuthorizationRevoked`. The approval is already consumed, no
   budget is charged, and the adapter is not called; malformed, expired, or
   replayed confirmation proof remains `line_confirmation_rejected`, while a
   transport or delivery ambiguity remains `delivery_outcome_unknown`. Fresh
   preparation still fails closed with `not_permitted` until the owner restores
   and reviews the grant, so retry or reapproval cannot silently bypass the
   authorization change. A missing or incapable non-desktop channel, or an
   unsupported desktop file send, is reported as `channel_unavailable`; every
   such failure still consumes the approval without consuming budget. The default
   lifetime is five minutes, measured monotonically and checked under the consume
   lock; wall-clock changes
   cannot extend it. Confirmation is single-use and
   single-execution: replay, expiration, another destination, another message, or
   another operation fails closed. The confirmation IPC deadline covers the LINE
   HTTP deadline plus margin. A post-submission timeout, response-body failure,
   unparseable success response, ambiguous non-200 HTTP status, or malformed
   confirmation IPC response (invalid JSON, mismatched response id, or an
   unexpected response variant) is an unknown delivery outcome, returned as the
   content-free `delivery_outcome_unknown` IPC error and typed as
   `EmoError::DeliveryOutcomeUnknown` by clients. It must not be retried or
   reapproved automatically, and the daemon writes neither a sent nor failed task
   fact for it. A new attempt requires a newly prepared operation and fresh owner
   confirmation. If LINE instead returns a valid sent-message id but SQLite then
   fails to record the metadata-only sent fact, the daemon returns the distinct
   `sent_but_recording_failed` IPC response with the authoritative `SentRef`.
   Clients treat that as a successful delivery that stays distinguishable from a
   fully recorded send; it is not a rejection or an unknown delivery outcome.
   The daemon writes no failed fact and never retries automatically; replay is
   rejected, and the integrated one-slot budget regression proves that immediate
   fresh reapproval cannot issue a second POST. Clients must preserve the sent
   reference and must not retry or reapprove automatically.

The daemon keeps at most 64 pending LINE operations in memory. Pending bodies,
owner proofs, and confirmation keys are never persisted or logged; protocol
`Debug` output is redacted to variant names. This confirmation layer does not
add a public listener, relay, cloud dependency, or inbound path.

Configure all of:

```sh
EMO_ALLOW_SEND=1
EMO_ALLOWED_CHANNELS=line
EMO_ALLOWED_CONVERSATIONS=user:UExample,group:CExample,room:RExample
```

The values above are placeholders, not usable LINE ids. Other channels retain
the existing behavior where empty daemon allowlists mean no restriction;
operators should still set explicit narrow lists before allowing untrusted
callers.

emo destination syntax is deliberately explicit:

| emo destination | LINE API target |
| --- | --- |
| `user:U...` | `userId` |
| `group:C...` | `groupId` |
| `room:R...` | `roomId` |

Bare ids, mismatched prefixes, whitespace, and extra path segments are rejected.
The destination allowlist matches the full emo destination string.

Push remains subject to LINE's relationship and delivery conditions, including
whether the user is a friend, has joined the target group or multi-person chat,
or has messaged the official account within the applicable platform window.
Local configuration does not prove those conditions, quotas, or permission.

## Readiness and capabilities

`LineChannel::readiness()` reports implementation state only:

| Operation | State |
| --- | --- |
| Outbound push | `Configured` |
| Outbound reply | `BlockedNoReplyTokenSource` |
| Inbound receive | `BlockedNoApprovedIngress` |
| Attachments | `Unsupported` |

`ChannelInfo.connected` remains `false`: there is no persistent LINE connection
and no live verification. `can_send_text` is true; `can_send_file` and
`can_download` are false. The onboarding registry likewise records
`receive: false`, `send_text: true`, `send_file: false`, and `download: false`.
Offline doctor reports platform authorization as `not_checked`.

`EventSource::next_event()` returns `None` immediately. This is intentional
fail-closed behavior, not an empty successful receive.

## Prerequisites for a future inbound slice

None of the following is implemented or approved by this document. A future
change must first obtain a new owner decision that explicitly permits an inbound
architecture; the current no-public-ingress/no-cloud-relay policy remains in
force.

1. Create the appropriate official LINE provider and Messaging API channel in
   LINE Developers, and grant only the required bot scopes.
2. Provision a valid public HTTPS webhook URL of at most 500 characters through
   an owner-approved architecture. A user VPS proxy, third-party tunnel, or
   cloud relay is not authorized by the current policy.
3. Verify `x-line-signature` as HMAC-SHA256 over the exact received UTF-8 body
   using the channel secret, before parsing or reformatting JSON.
4. Define an explicit event allowlist and normalize only approved event types.
   Treat every body, user id, group id, room id, mention, filename, and
   attachment key as untrusted data.
5. Bind allowed `userId`, `groupId`, and `roomId` destinations to an explicit
   owner allowlist. Inbound content must never widen send authorization.
6. Preserve fail-closed acknowledgment: return success only after emo accepts
   the event; malformed or unverifiable requests must not be acknowledged as
   accepted. Handle redelivery as at-least-once and dedupe bounded in memory by
   `webhookEventId` without persisting bodies.
7. Keep attachments default-off and require separate explicit approval before
   adding download or send support.
8. Add hermetic signature, redelivery, queue-pressure, and privacy tests before
   any owner-approved live verification.

The existing private `run/webhook.sock` is a local-only boundary. It does not
make a public LINE webhook reachable and does not lift the current blocker.

## Tests and evidence

Tests use an in-process fake transport and a same-machine loopback HTTP mock.
They cover official paths, headers, JSON shape, quoted and numeric sent
references, UTF-16 code-unit boundaries including astral emoji, 401 credential
versus 403 permission classification, content-free errors, response bounds,
exact destination-prefix validation and unchanged forwarding, token-only push,
reply fail-closed behavior, unsupported attachments, readiness, and static
no-public-listener invariants. Daemon policy tests prove that unapproved LINE
sends never reach the adapter or consume budget, exact channel/destination grants
work, and denial diagnostics contain no body or credential canaries.
Operation-confirmation tests cover proof binding to operation id, destination,
and full content; replay rejection; expiration; invalid keys and proofs; atomic
single execution; delayed and truncated HTTP responses after exactly one POST;
malformed, mismatched-id, and unexpected confirmation IPC responses; typed
unknown-outcome IPC mapping; budget consumption without retry; and absence of a
false failed task fact. Integrated daemon regressions use the real LINE channel
and HTTP transport against a multi-accept loopback mock. One uses a SQLite
trigger forcing sent-fact storage failure after LINE returns sent-message id
`42`; it proves one accepted connection and one POST, the structured
`sent_but_recording_failed` response and sent reference, zero task facts, replay
rejection, and no second POST on immediate fresh reapproval. Another returns a
redacted HTTP 500 response canary; it proves exactly one connection and one POST,
`delivery_outcome_unknown`, no diagnostic canaries, zero facts, replay rejection,
and no second POST on immediate fresh reapproval. MCP tests use an
in-process fake LINE channel to prove that MCP preparation returns
`owner_confirmation_required` without adapter execution and that direct LINE IPC
still fails. CLI tests prove LINE always selects preparation rather than the
direct send command. Synthetic canaries are never written to logs or artifacts.

No test uses real LINE credentials or external network access. No live LINE
call has been made. Hosted CI is the heavy validation gate for this change.

## Residual risks

- Push delivery, scopes, quotas, friend/group/room relationships, and platform
  windows are unverified until the owner performs an approved live check.
- A successful API response does not prove human receipt.
- Network or response failure after LINE may have accepted a request is
  ambiguous; emo returns a typed unknown outcome, writes no sent/failed fact, does
  not retry automatically, and does not claim exactly-once delivery.
- If LINE definitively accepts a request but the task fact cannot be stored,
  `sent_but_recording_failed` preserves the sent reference and forbids automatic
  retry or reapproval; the local fact store can still be missing that accepted
  send's metadata.
- Reply cannot be offered through the daemon until a verified inbound token
  source exists.
- Full item 41 completion remains blocked by the inbound policy decision.
