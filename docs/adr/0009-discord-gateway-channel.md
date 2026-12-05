# ADR 0009: Official Discord Bot Gateway and REST channel

- Status: accepted
- Date: 2026-12-05

## Context

emo's stage-1 channel model requires an official adapter for Discord. A resident
daemon must own the connection, use outbound traffic only, keep message content
in memory, and preserve the daemon's explicit send-confirmation boundary. A
personal-account client, webhook listener, or public relay would violate these
constraints. Discord's official Bot API supports both guild and DM text through
a Gateway WebSocket and authenticated REST requests.

## Decision

1. Add the independent `emo-channel-discord` crate, registered as `discord` in
   the daemon. Reuse `Channel`, `EventSource`, `ChannelSender`, `Envelope`, and
   `SecretBytes`; do not add a second process or client-side connection.
2. Read `EMO_DISCORD_BOT_TOKEN` and optional `EMO_DISCORD_MESSAGE_CONTENT` only.
   Missing token disables the channel; malformed values fail startup. There is
   no endpoint override, so configuration cannot redirect credentials.
3. Start at `wss://gateway.discord.gg` and send through
   `https://discord.com/api/v10`. Validate READY's `resume_gateway_url` against
   official Discord Gateway hosts, retain it for RESUME with `v=10` and
   `encoding=json`, and never accept userinfo, custom paths, or config overrides.
   Use `HELLO`, `IDENTIFY`, heartbeat `op 1`, heartbeat ACK `op 11`, dispatch
   sequence tracking, `RESUME`, and `op 7` reconnect. Use shard `[0, 1]`, `GUILDS`,
   `GUILD_MESSAGES`, `DIRECT_MESSAGES`, and, by default, the privileged
   `MESSAGE_CONTENT` intent. Commit a dispatch sequence only after queue insertion;
   transport/handshake failures retain resume state unless Discord explicitly
   requires a new session.
4. Start networking only in `Channel::connect`, after the daemon acquires its
   exclusive per-home lock. A losing daemon must never open a Discord socket.
5. Normalize only ordinary user-authored `MESSAGE_CREATE` text in guilds and
   DMs. Drop bot, webhook, system, attachment-only, and malformed events. Keep
   event queues, dedupe ids, and reply-target maps bounded. On queue saturation,
   reconnect and resume instead of silently continuing with lost events.
6. Use `channel:<channel_id>` as the sole send destination for both guild text
   channels and DMs. Reject raw ids and cross-conversation replies. Send plain
   text with `POST /channels/{channel_id}/messages`, including
   `message_reference` only for an authorized reply and disabling automatic
   mentions. Enforce Discord's 2,000-Unicode-character text limit, not a UTF-8
   byte limit.
7. Never persist or log bodies, complete event payloads, tokens, or URLs from
   errors. Sanitize HTTP failures to status and numeric Discord error codes.
   Discord permission failures remain permission failures; do not bypass them.
8. Test with loopback WebSockets, scripted sessions, mock transports, and
   recorded fixtures. Add daemon canary and lock-order integration tests.

## Consequences

- Owners must create an official bot, invite it to guilds, grant View Channels /
  Send Messages where needed, and enable Message Content Intent for ordinary
  text. Without that privileged intent, Discord generally withholds `content`.
- The single shard is suitable only for an unsharded bot; larger deployments
  require a deliberate future sharding design, not silent bypassing of limits.
- Files, inbound media downloads, threads, edits, reactions, and member history
  are outside this slice and fail explicitly rather than being approximated.
- No real Discord tenant has been verified in this repository. Tests establish
  protocol shape and privacy invariants, not live permissions or API behavior.
- Discord retains messages under its own policies. The emo promise remains
  **emo 客户端不持久化消息**, not a claim about Discord or backups.
