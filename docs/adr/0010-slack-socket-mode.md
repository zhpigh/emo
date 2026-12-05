# 0010: Slack uses official Socket Mode, not webhooks

- Status: Accepted
- Date: 2026-12-05

## Context

Stage 1 needs a Slack channel without a public endpoint, personal-account
automation, or message-history import. The existing daemon architecture already
supports one resident owner of outbound channel connections, stateless MCP/CLI
clients, in-memory bodies, and reference-only task facts.

Slack offers official Socket Mode for outbound receipt of events and the Web API
for bot sends. A webhook receiver would conflict with the outbound-only product
invariant. Desktop automation would require personal-account access and is not
appropriate for an official app integration.

## Decision

Implement Slack in an independent `emo-channel-slack` crate using the shared
`Channel`, `EventSource`, and `ChannelSender` traits.

- Receive only through an official AppsNet WebSocket opened with the app-level
  token. Validate the returned endpoint as `wss://wss.slack.com/ws`; never expose
  its signed query string in logs or errors.
- Require `hello` before reporting connected. Acknowledge every event envelope
  before bounded in-memory queueing. Deduplicate by Slack `event_id`.
- Reconnect after disconnect/read/connect failures with capped exponential
  backoff, and make shutdown interrupt retries.
- Send text through `chat.postMessage` with the bot token. Disable redirects,
  handle rate limits with bounded retries, and report success only after Slack
  returns a valid timestamp.
- Use typed `channel:<id>` and `user:<id>` destinations. Keep event ID to thread
  timestamp mappings bounded and metadata-only, and reject cross-conversation
  reply lookups.
- Keep credentials in zeroized environment-derived configuration and perform no
  network I/O during construction or parsing. Connect only after the daemon
  acquires its exclusive home lock.
- Persist no message bodies or event payloads and emit no telemetry. Do not add
  file sends or media downloads until their explicit privacy and confirmation
  requirements are designed.

## Consequences

Slack needs no public URL or personal login. Slack app creation, scopes, event
subscriptions, and bot invitations remain administrator work. Only new events
are received; there is no replay or history import. File/media operations remain
explicitly unsupported. Deterministic mock tests cover lifecycle, acknowledgement,
deduplication, queues, privacy, and lock order, while real workspace behavior still
requires manual verification with official credentials.

Related: [process model](0001-process-model.md),
[no message storage](0002-no-message-storage.md), and the
[Slack subsystem](../subsystems/emo-channel-slack.md).
