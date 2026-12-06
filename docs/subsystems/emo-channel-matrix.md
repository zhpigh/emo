# emo-channel-matrix

Official Matrix Client-Server API adapter (`matrix`, display name `Matrix`) using
an owner-supplied access token, a validated HTTPS homeserver, and bounded outbound
`/sync` long-polling. The daemon owns the connection. There is no public webhook,
cloud relay, listener, telemetry, scraping, desktop automation, or live account
call in the automated tests. See [ADR 0013](../adr/0013-matrix-client-server-api.md).

## Runtime behavior

- `from_env` reads local configuration only and performs no network access.
  `connect` runs after the daemon acquires its home lock, calls the official
  `account/whoami` endpoint with bounded retries for transient failures, starts
  outbound `/sync` long-polling, and applies an explicit receive-room filter to
  each request. Received timelines are also filtered locally as defense in depth.
- Initial sync omits `since`. Later requests use the previous response's
  `next_batch` as `since`, with a bounded 30-second long-poll timeout and bounded
  exponential backoff for retryable failures.
- The sync cursor and a 2,048-entry event-ID dedupe set are memory-only. Restart
  begins without a cursor, so recent events may replay. Delivery is at-least-once
  for events observed in sync timelines, not exactly-once and not a durable,
  gap-free offline-backlog guarantee.
- Responses are limited to 4 MiB and 1,024 timeline events per sync. The request
  filter sets a positive per-room event budget so the combined timeline stays
  within that bound. A repeated `next_batch` is valid when nothing changed and
  causes bounded backoff rather than termination. Malformed responses, room-key
  mismatches, invalid references, invalid cursors, authorization failures, and
  oversized pages fail closed with redacted diagnostics. When present, `rooms`
  and `rooms.join` must be objects and every joined-room value must be an object;
  absent optional containers remain valid. Every returned `timeline.limited`
  must be present and a JSON boolean. These shape checks fail closed before
  cursor advancement or event delivery.
- This slice does not implement timeline backfill. If the homeserver reports
  `timeline.limited: true`, the adapter stops without advancing the cursor or
  delivering that incomplete batch. This can expose a timeline gap, so delivery
  remains an at-least-once best effort for complete sync batches, not a durable,
  gap-free backlog guarantee.
- Only `m.room.message` events with `msgtype: m.text` are delivered. Redacted
  events, unsupported message types, empty or oversized text, events from other
  rooms, and events sent by the authenticated user are excluded. Envelopes hold
  references and metadata only.
- Sends use the official
  `PUT /_matrix/client/v3/rooms/{roomId}/send/m.room.message/{txnId}` endpoint.
  Sending requires both `EMO_MATRIX_SEND_ENABLED=true` and an explicit
  `EMO_MATRIX_SEND_ROOMS` allowlist that is a subset of receive rooms. A single
  transaction ID is reused across bounded retries so retransmission is
  idempotent. Matrix limits a complete canonical event, including server-added
  metadata and signatures, to 65,536 bytes. Because this endpoint submits only
  message content, the adapter bounds the serialized JSON content to 57,344
  bytes, reserving a conservative 8 KiB for the event envelope; oversized sends
  are rejected before transport invocation.
- File sends, attachment downloads, reply formatting, auto-reply, and forwarding
  are unsupported. MCP `file_path` calls for `matrix` fail closed.
- Redirects are disabled. HTTP requests, connection setup, response sizes, queue
  capacity, retry counts, and rate-limit delays are bounded; rate-limit delays
  are clamped to a positive minimum. Malformed or absent retry metadata uses a
  bounded positive fallback rather than permitting immediate retries.
  Diagnostics never include access tokens, request targets, response bodies, or
  message text.

## Configuration

- `EMO_MATRIX_ACCESS_TOKEN`: required access token supplied by the owner. It is
  held in zeroizing memory and never written to configuration files or logs.
- `EMO_MATRIX_HOMESERVER`: required HTTPS homeserver base URL, for example
  `https://matrix.example.org`. Userinfo, query strings, fragments, non-root
  paths, insecure schemes, and port zero are rejected.
- `EMO_MATRIX_ROOMS`: required comma-separated list of 1 to 128 unique Matrix
  room IDs, for example `!room:example.org`. Room IDs are case-sensitive and must
  include the leading `!`.
- `EMO_MATRIX_SEND_ENABLED`: optional `0/1/true/false`, default `false`.
- `EMO_MATRIX_SEND_ROOMS`: optional comma-separated send-room allowlist. It must
  be non-empty when sending is enabled and every entry must also appear in
  `EMO_MATRIX_ROOMS`.

Credentials and message bodies stay in memory only. Never put credentials in the
repository, shell history, logs, fixtures, benchmark artifacts, or task facts.

## Owner-supplied requirements

1. Create or select a Matrix account for the daemon and issue an access token
   through the homeserver's official account tooling.
2. Supply the token through `EMO_MATRIX_ACCESS_TOKEN` in the daemon environment.
3. Supply the account's HTTPS homeserver base URL through
   `EMO_MATRIX_HOMESERVER`.
4. Join the account to each intended room and add the exact case-sensitive room
   IDs to `EMO_MATRIX_ROOMS`.
5. If sends are required, explicitly enable them and add only approved send rooms
   to `EMO_MATRIX_SEND_ROOMS`; daemon send policy must also allow the destination.
6. Verify access and delivery against the real official homeserver before relying
   on it operationally. Automated tests require no real credentials or network.

Live homeserver compatibility, room membership, token authorization, and delivery
have **not** been verified by this implementation.

## Privacy and limits

emo does not persist Matrix message bodies. The Matrix homeserver and connected
clients control platform-side retention; emo makes no claim about that storage.
The initial-sync replay and bounded dedupe set mean consumers must tolerate
duplicates after restart and must not treat the adapter as an exactly-once queue.
High-volume rooms can trigger `timeline.limited` or exceed the response/event
budget and pause the sync loop; operators should review homeserver limits and
reduce receive-room load if that occurs.

## Official references

- Client-Server API: <https://spec.matrix.org/latest/client-server-api/>
- `GET /sync`:
  <https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3sync>
- `GET /account/whoami`:
  <https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3accountwhoami>
- `PUT /rooms/{roomId}/send/m.room.message/{txnId}`:
  <https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3roomsroomidsendmroommessagetxnid>
- Matrix identifiers: <https://spec.matrix.org/latest/appendices/>
