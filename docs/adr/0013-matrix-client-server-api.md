# ADR 0013: Matrix uses the official Client-Server API

- Status: Proposed
- Date: 2026-12-06

## Context

Matrix integration must preserve emo's single resident daemon, outbound-only
network model, references-only persistence, and explicit send authorization.
Matrix provides an official Client-Server API with access-token authentication
and `/sync` long-polling. The adapter must not add a public webhook, relay,
listener, telemetry, message-body storage, desktop automation, or an unofficial
account protocol.

## Decision

Implement Matrix as an independent `emo-channel-matrix` adapter. Read an
owner-supplied access token from `EMO_MATRIX_ACCESS_TOKEN`, require a validated
HTTPS homeserver base URL in `EMO_MATRIX_HOMESERVER`, poll through
`GET /_matrix/client/v3/sync` with an explicit receive-room filter, and filter
received timelines locally as defense in depth. Keep the sync cursor
and a bounded event-ID dedupe set in memory only. Use `whoami` to obtain the
authenticated user and exclude that user's events. Send only `m.room.message`
text through the official room send endpoint, only after both explicit send
enablement and a send-room allowlist permit the destination. Use a stable
transaction ID across bounded retries.

Fail closed on invalid configuration, malformed responses, invalid cursors,
authorization failures, `timeline.limited` responses, and excessive response or
event counts. A repeated `next_batch` can be valid when nothing changed and uses
bounded backoff instead of terminating the channel. Redact credentials, response
bodies, request targets, and message text from diagnostics. Attachments, file
sends, downloads, replies, public webhooks, and auto-reply/forward behavior are out
of scope for this slice.

## Consequences

- The owner must supply a Matrix access token, an HTTPS homeserver, and explicit
  room IDs; the daemon does not log in, register accounts, or discover rooms.
- The sync cursor and dedupe set are not durable. After restart, initial sync has
  no `since` token, so recent events may replay. Delivery is at-least-once for
  events observed by sync, not exactly-once and not a gap-free offline-backlog
  guarantee.
- Busy rooms or restrictive homeserver limits may require operator tuning; this
  slice bounds responses to 4 MiB and 1,024 timeline events per sync. It does not
  backfill limited timelines, so it can expose a gap instead of silently claiming
  complete offline delivery.
- Automated tests use synthetic body-free fixtures, injected transports, and a
  loopback-only mock HTTP server. They require no real credentials or network.
- Live homeserver compatibility and account authorization have **not** been
  verified by this implementation.

## Official references

- Matrix Client-Server API: <https://spec.matrix.org/latest/client-server-api/>
- Synchronization: <https://spec.matrix.org/latest/client-server-api/#sync>
- Sending room messages:
  <https://spec.matrix.org/latest/client-server-api/#put_matrixclientv3roomsroomidsendmroommessagetxnid>
- Identifier grammar:
  <https://spec.matrix.org/latest/appendices/#user-identifiers>

See the [Matrix subsystem](../subsystems/emo-channel-matrix.md).
