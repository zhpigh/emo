# emo-channel-discord

Discord adapter using only the official **Discord Bot** Gateway and REST APIs.
It has no personal-account, self-bot, reverse-engineered, or third-party
protocol. The daemon connects outbound; there is no webhook mode, public
address, relay, telemetry, or desktop control.

See [ADR 0009](../adr/0009-discord-gateway-channel.md) for the design decision.

## Connection model

`emo_channel_discord::from_env` reads configuration without network I/O.
Networking starts in `Channel::connect`, which `emo-daemon` calls only after
acquiring the exclusive per-home lock. A second daemon with the same home fails
before opening a Discord socket.

The connector opens `wss://gateway.discord.gg` and completes this handshake:

1. Receive `HELLO` (`op 10`) and its heartbeat interval.
2. Send `IDENTIFY` (`op 2`) with the bot token, shard `[0, 1]`, and intents:
   `GUILDS` (`1 << 0`), `GUILD_MESSAGES` (`1 << 9`), `DIRECT_MESSAGES`
   (`1 << 12`), and normally `MESSAGE_CONTENT` (`1 << 15`).
3. Receive `READY` with a non-empty `session_id` and validate its
   `resume_gateway_url` as an official Discord Gateway endpoint.
4. Track every dispatch sequence, committing it to resume state only after the
   event is successfully inserted into the bounded channel queue.

Configuration never accepts a Gateway or API URL override. The public
`connect_session` function is a test seam for loopback WebSockets; production
configuration cannot reach it with an alternate endpoint. Socket establishment,
WebSocket upgrade, HELLO, and READY share one 20-second deadline; frames are
capped at 2 MiB. RESUME uses the validated READY endpoint with `v=10` and
`encoding=json` query parameters.

## Intents and scope

The default intents are 37377. Setting `EMO_DISCORD_MESSAGE_CONTENT=0` requests
only 4609, omitting the privileged Message Content Intent. Discord ordinarily
withholds `content` for messages without that intent (except cases such as DMs
and messages where the bot is mentioned); attachment-only events are currently
ignored.

`GUILD_MESSAGES` means the bot can receive guild text it has permission to view,
not merely messages that mention it. Owners must invite the bot only to guilds
where that is intended. The adapter uses one shard and does not attempt to
bypass Discord's sharding requirements.

## Inbound rules

- Only ordinary user-authored `MESSAGE_CREATE` text is normalized.
- Both guild text channels and DM channels use `channel:<channel_id>`.
- Messages with `author.bot`, `webhook_id`, a non-default message `type`, empty
  content, oversized content, or malformed snowflakes are dropped silently.
- Sender id is validated and hashed into the envelope. Raw ids and bodies are
  never logged. Message and mention ids remain references in the envelope.
- A valid `message_reference.message_id` becomes `reply_to`; mention ids are
  extracted. Reply references are not trusted as conversation destinations.
- Timestamp is derived locally from the Discord snowflake; no platform clock
  lookup is needed.
- Duplicate message ids are suppressed in memory with a bounded 2,048-entry
  cache. Repeated suppression uses the `Seen N×` log convention.
- A bounded 2,048-entry reply-target map binds received message ids to their
  original conversation, preventing a caller from reusing one conversation's
  reply reference in another.
- The event queue holds 1,024 events. Queue saturation forces a resumable
  reconnect so missed events can be replayed rather than silently lost.

Inbound bodies live only in `SecretBytes(Zeroizing<Vec<u8>>)` and the daemon's
bounded in-memory ring. No body or full event JSON is written to storage or
logs, including test artifacts. `GatewayEvent` and inbound `Debug` formatting
redact payloads.

## Heartbeats and recovery

- The server heartbeat interval is clamped to 1–120 seconds. Heartbeats carry
  the last dispatch sequence (`op 1`).
- `op 11` clears the pending ACK and schedules the next heartbeat. A missing ACK
  by the deadline triggers a resumable reconnect.
- `op 7` reconnects with the latest session id and sequence.
- `op 9` follows its `d` flag: resumable invalid sessions use `RESUME` (`op 6`);
  otherwise the next connection sends a fresh `IDENTIFY`.
- Close codes 4004 and 4010–4014 are fatal (authentication, sharding, version,
  or intents). Codes 4006, 4007, and 4009 require a fresh identify. Other closes
  attempt resume.
- Connection/session errors retry with exponential backoff from one second up
  to 30 seconds. DNS/TCP/TLS/WebSocket failures and handshake `op 9 d=true` retain
  session, sequence, and resume endpoint for the next RESUME. Only explicit
  new-session-required responses clear that state. The latest successfully
  enqueued sequence and session state survive disconnect and panic paths.
- Ping frames receive pong responses. Shutdown stops the gateway and clears
  connected status.

These are protocol behaviors verified with mock/loopback transports, not a
claim of uninterrupted delivery under every platform failure.

## Outbound

Conversation ids must be `channel:<snowflake>`; bare ids are rejected. The
prefix deliberately means a Discord channel id for both guild text channels and
DM channels, not a WeCom-style `user:`/`group:` target.

Text sends use `POST https://discord.com/api/v10/channels/{channel_id}/messages`
with `Bot` authorization, a 20-second timeout, no redirects, and:

```json
{
  "content": "<in-memory text>",
  "allowed_mentions": { "parse": [] }
}
```

A validated, conversation-bound `reply_to` adds `message_reference` with
`message_id`, `channel_id`, `fail_if_not_exists: false`, and `type: 0`. This does
not make a missing referenced message fatal. Automatic mentions are disabled so
untrusted text cannot ping arbitrary users; mention behavior must be reviewed
before enabling it in a future design.

Text is limited to 2,000 Unicode characters; longer messages are rejected rather
than split or silently truncated. Outbound file sends and inbound media downloads
are not implemented in this slice and return explicit errors. Threads, message
edits, reactions, member history, voice, and presence are not used.

All sends still pass through the daemon's existing unified explicit confirmation
boundary. The adapter does not provide a separate confirmation bypass.

## Permissions and errors

The bot needs View Channels and Send Messages in destination guild channels;
some server moderation and role settings can additionally restrict delivery.
DM access requires an open bot DM conversation. emo does not bypass permissions,
invite itself, change roles, or retry a forbidden operation through another API.

HTTP errors expose no response body or request URL. They are reduced to status
and, where available, a numeric Discord error code:

- 401: rejected bot token.
- 403: missing channel/server permission.
- 404: unknown channel or referenced message target.
- 429: rate limited; no automatic queue retry in this slice.
- Other failures: sanitized transport/category or numeric Discord code.

Gateway errors likewise use fixed messages and numeric close codes. Tokens and
URLs never appear in IPC errors or logs.

## Owner-supplied requirements

Real-account verification has **not** been performed in this repository. The
owner must:

1. Create an application and bot in the official Discord Developer Portal.
2. Copy the bot token out of band. Never put it in the repository or a Harness
   config. Reset it immediately if exposed.
3. Enable **Message Content Intent** under Bot settings for ordinary guild text,
   or accept that most guild message content will be withheld.
4. Generate an invite with the minimum required bot permissions (normally View
   Channels and Send Messages), and add the bot only to approved guilds.
5. Confirm the bot can view the intended channels and that users can open a DM.
6. Set the environment of the process starting `emo-daemon`:

   | Variable | Required | Meaning |
   | --- | --- | --- |
   | `EMO_DISCORD_BOT_TOKEN` | yes, to enable | Official bot token; never logged |
   | `EMO_DISCORD_MESSAGE_CONTENT` | no | Defaults to true; accepts `1/true` or `0/false` |

7. Start with `emo doctor` and verify `discord` appears as configured. Check
   `EMO_ALLOWED_CHANNELS` and `EMO_ALLOWED_CONVERSATIONS` before allowing
   untrusted traffic; Discord destinations are `channel:<channel_id>`.
8. Confirm live guild/DM receipt, replies, permission failures, and reconnects
   in a test server before relying on the adapter.

Missing `EMO_DISCORD_BOT_TOKEN` starts no Discord channel. A malformed token or
message-content flag fails startup without echoing the value.

## Official references

- [Discord Developer Portal](https://discord.com/developers/applications)
- [Gateway API](https://docs.discord.com/developers/events/gateway)
- [Gateway identify and intents](https://docs.discord.com/developers/events/gateway#identifying)
- [Message Content Intent](https://docs.discord.com/developers/events/gateway#message-content-intent)
- [Create Message](https://docs.discord.com/developers/resources/message#create-message)
- [Allowed mentions reference](https://docs.discord.com/developers/components/reference#allowed-mentions-reference)

## Tests

`cargo test -p emo-channel-discord --all-features` covers configuration
redaction and validation, intents, destination validation, send/reply request
shape, mention suppression, HTTP error redaction, guild/DM fixture
normalization, malformed/bot/webhook/system rejection, dedupe, reply binding,
send limits, loopback IDENTIFY/sequence/RESUME, heartbeat recovery, resumable
reconnect, connector panic recovery, and queue-saturation replay.

`cargo test -p emo-testkit --test discord_canary --test discord_lock_order`
checks that a unique inbound/outbound canary does not appear in any isolated
file after restart, and that only the daemon holding the home lock connects.
All tests use synthetic tokens and local mocks; they require no real Discord
credentials or network access.
