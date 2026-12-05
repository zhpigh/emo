# emo-channel-slack

Official Slack Socket Mode receive channel (`slack`, display name `Slack`) and
Slack Web API text sender. This crate contains no desktop automation, webhook
server, public relay, history export, telemetry, or message persistence.

## Runtime architecture

`emo-daemon` constructs the adapter from environment variables without network
I/O, acquires its exclusive per-home lock, and only then calls `Channel::connect`.
The daemon remains the sole owner of the AppsNet WebSocket; MCP and CLI are
stateless Unix-socket clients.

Receive path:

1. The app-level token calls `apps.connections.open` over HTTPS.
2. The returned URL must be `wss://wss.slack.com/ws`; signed query strings are
   never logged or included in errors. HTTP redirects are disabled.
3. The AppsNet socket must deliver `hello` before the channel is marked connected.
4. A frame with an `envelope_id` enters a bounded in-memory queue first and is
   acknowledged only after successful insertion.
5. A full queue leaves the event unacknowledged and closes the session without
   logging or persisting it, allowing Slack to redeliver it after capacity frees.
6. Socket errors, `disconnect` frames, and acknowledgement failures reconnect
   with capped exponential backoff. Backoff resets only after a successful event
   exchange, not on `hello`. Shutdown interrupts retries and pending writes.

Send path uses `chat.postMessage` with the bot token. HTTP 429 and Slack
`ratelimited` responses receive one bounded retry. A `SentRef` is returned only
after Slack confirms `ok: true` and supplies a valid `ts`.

## Configuration

Set these only in the environment that starts `emo-daemon`:

- `EMO_SLACK_APP_TOKEN`: app-level token beginning `xapp-`.
- `EMO_SLACK_BOT_TOKEN`: bot token beginning `xoxb-`.

Both absent disables Slack. Partial, empty, or malformed configuration fails at
startup. Secrets are zeroized on drop and redacted in `Debug`.

Destinations are explicit and typed:

- Channel: `channel:<channel_id>` (for example `channel:C012ABC`).
- Direct message: `dm:<app_dm_id>` (for example `dm:D012ABC`). This is Slack's
  app-DM conversation id from the inbound event, not the sender's `U...` id.
- Bare IDs, names such as `#general`, `user:<user_id>`, and URLs are rejected.

`reply_to` accepts an inbound event ID known to the same conversation, or a
valid Slack timestamp. Event IDs are deduplicated and mapped to timestamps in a
bounded metadata-only table. Threaded inbound messages use `thread_ts` when
present; replies use it as `thread_ts`.

## Normalization and limits

Only text-bearing `message` and `app_mention` events are accepted. Bot messages,
hidden messages, edits, deletions, other subtypes, unsupported event types, and
malformed payloads are ignored. Slack's `&lt;`, `&gt;`, and `&amp;` entities are
decoded; `<@U...>` mentions are copied as metadata even when followed directly
by punctuation. DM conversations preserve Slack's app-DM id as
`dm:<app_dm_id>`, channels as `channel:<channel_id>`.

- Text send limit in this adapter: 40,000 UTF-8 bytes.
- Inbound event queue: 1,024 frames.
- Dedupe and reply maps: 2,048 entries each.
- WebSocket frame limit: 2 MiB.
- File sends and inbound media download are explicitly unsupported.
- Only events delivered after this process connects are available; `emo recv`
  reads the current memory ring and never recovers pre-restart history.

All bodies, IDs, mention data, signed URLs, and tokens are treated as untrusted.
Errors and logs omit frame payloads, message bodies, credentials, and URLs.

## Owner-supplied requirements

Administrator work in the Slack app dashboard cannot be automated by emo:

1. Create a Slack app and enable **Socket Mode**.
2. Generate an app-level token with `connections:write`.
3. Add a bot user and install the app into the intended workspace.
4. Subscribe to the message events needed by the deployment. To receive channel
   text only at explicit mentions, use `app_mention`; `message.channels` broadens
   delivery to channel messages.
5. Grant the minimum bot scopes, including `chat:write` for sending and the
   corresponding read/history scopes required by the chosen event subscription
   (for example `channels:history`, `groups:history`, or `im:history`). DM replies
   use the inbound app-DM `D...` id and do not require a user-id lookup.
6. Invite the bot to the intended channels. Slack's app configuration and
   workspace policies still govern what the app can observe.
7. Set `EMO_SLACK_APP_TOKEN` and `EMO_SLACK_BOT_TOKEN` for the daemon, restart it,
   and run `emo doctor` / `list_channels`.

No public URL, personal-account login, or message-history import is required.
Real-workspace Socket Mode handshakes, event subscriptions, scopes, rate limits,
thread delivery, and Web API sending have **not** been verified with real Slack
credentials in this repository.

## Verification

Focused deterministic tests use injected connectors, sessions, and transports:
configuration redaction and token validation, text/thread/mention normalization,
app-DM routing, malformed and bot-event rejection, deduplication, send completion,
post-enqueue ack ordering, queue-overflow redelivery, acknowledgement timeout and
shutdown, exponential reconnect backoff, `hello` state, and daemon lock ordering.
The testkit canary exercises receive/send/restart and scans daemon files for the
plaintext canary. These tests require neither credentials nor network access.

See [Socket Mode ADR](../adr/0010-slack-socket-mode.md) and the
[security boundaries](../security.md).
