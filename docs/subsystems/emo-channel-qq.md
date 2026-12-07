# emo-channel-qq

QQ adapter using only the official **QQ Bot (QQ 机器人)** OpenAPI v2 and the
official WebSocket gateway. It does not implement any personal-account,
reverse-engineered, or third-party protocol. The daemon connects outbound, so
there is no webhook URL, public address, or relay.

## Connection model

The adapter uses the two official QQ Bot flows:

1. `POST {token URL}` exchanges the app id and client secret for an app access
   token. The default token URL is
   `https://bots.qq.com/app/getAppAccessToken`.
2. `GET {api base}/gateway` returns a `wss://` gateway URL. The adapter connects,
   waits for `HELLO` (`op 10`), sends `IDENTIFY` (`op 2`) or `RESUME` (`op 6`),
   and waits for `READY`/`RESUMED`.

The default API base is `https://api.sgroup.qq.com`. The public documentation
site also shows `https://api.bot.qq.com`; both are official, so the base is
configurable with `EMO_QQ_API_BASE` rather than hard-coded in one place. A real
tenant must confirm which base its app uses.

`emo_channel_qq::from_env` performs no network I/O. Token acquisition, gateway
discovery, and the WebSocket start from `Channel::connect`, which the daemon
invokes only after it holds the exclusive per-home lock. A second `emo-daemon
run` with the same credentials therefore fails its lock attempt before touching
the platform.

The adapter requests only `GROUP_AND_C2C_EVENT` (`1 << 25`). That yields
`C2C_MESSAGE_CREATE` and `GROUP_AT_MESSAGE_CREATE` and avoids ordinary
group-wide traffic. There is no sharding; the bot identifies with shard `[0, 1]`.

## Inbound rules

- `C2C_MESSAGE_CREATE` uses `user:<author.user_openid>` and the author openid as
  the sender.
- `GROUP_AT_MESSAGE_CREATE` uses `group:<group_openid>` and
  `author.member_openid` as the sender. QQ only emits this event when the bot is
  @-mentioned, so mention gating is enforced by the platform event itself.
- `GROUP_MESSAGE_CREATE` and unknown event types are deliberately ignored.
- Events whose `author.bot` is true are dropped.
- A non-empty `content` is a text body. With no content, all-image attachments
  normalize to `MessageKind::Image`; other attachments normalize to
  `MessageKind::File`; no content and no attachments is `Unsupported`.
- Attachment `url` is a provider-signed HTTP(S) URL and is retained only as an
  `AttachmentRef` (`url`, `filename`, `content_type`, message id). The adapter
  never fetches it until the caller explicitly requests a download.
- Message `id` is required; duplicate ids are suppressed in memory. Repeated
  suppression logs use the `Seen N×` convention.
- RFC3339 event timestamps are parsed locally (with offsets and fractions); a
  missing or malformed timestamp falls back to receipt time.
- Sender identity is hashed; raw sender ids are not put in the envelope.
- Bodies and full event JSON are never logged.

The inbound queue is bounded at 1,024 events. A full queue drops the event with
a warning rather than growing without limit.

## Gateways, heartbeats, and reconnect

- `HELLO` supplies `heartbeat_interval`; the adapter clamps it to 5–120 seconds.
- Heartbeats use `op 1` with the last dispatch sequence. A missing heartbeat ACK
  (`op 11`) before the next interval triggers a resume reconnect.
- `op 7` reconnects with resume; `op 9` (invalid session) starts a fresh
  `IDENTIFY`.
- Close codes `4001`, `4002`, `4004`, `4010`–`4015`, `4914`, and `4915` are
  fatal and stop the gateway task. `4006`, `4007`, and `4900`–`4913` require a
  fresh identify. Other closes attempt resume.
- Retries use bounded exponential backoff (1, 2, 4, ... up to 30 seconds). A
  failed resume clears the resume state so the next attempt identifies fresh.
- Ping frames receive pong responses. Gateway frames are capped at 2 MiB.

## Outbound

Conversation ids must carry an explicit destination kind:

| Prefix | OpenAPI endpoint | Target |
| --- | --- | --- |
| `user:` | `POST /v2/users/{user_openid}/messages` | C2C `user_openid` |
| `group:` | `POST /v2/groups/{group_openid}/messages` | `group_openid` |

Raw openids are rejected rather than guessed. Path segments are percent-encoded,
so an openid cannot inject a different endpoint.

Text uses `msg_type: 0` with the plain `content`. Files use the two-step media
flow:

1. `POST /v2/{users|groups}/{openid}/files` with `file_type`, `file_name`,
   base64 `file_data`, and `srv_send_msg: false`.
2. `POST /v2/{users|groups}/{openid}/messages` with `msg_type: 7` and
   `media.file_info` from the upload response.

File type is inferred from the sanitized filename: png/jpg/jpeg → image,
mp4 → video, silk → voice, everything else → file.

Direct `file_data` uploads are capped at **5 MiB**, which is the current
official whole-file limit. Larger outbound files require URL or multipart
upload; emo does not add a public file relay, so they are rejected with a clear
error. The platform requires a specific `file_type` for some extensions; a real
tenant must confirm the mapping and limits.

When `reply_to` is present, text and media sends include `msg_id` and a fresh
`msg_seq` (cycling 1–1000). QQ treats this as a passive reply, which is valid
for 60 minutes and has per-message reply-count limits (4 for C2C and 5–50 for
groups depending on the API version). Reusing the same `msg_id` + `msg_seq`
pair fails, so the adapter increments the sequence per send.

Inbound attachment downloads read the provider-signed URL through a bounded
stream capped at 32 MiB. Downloads reject an existing destination and remove a
partial file if writing fails. Transport errors strip request URLs so app
secrets, access tokens, and signed download queries cannot reach logs or IPC.

## Owner-supplied requirements

Real-tenant verification has **not** been performed in this repository. The
implementation follows the official QQ Bot API, but the app owner must supply
credentials and confirm the flow in their tenant:

1. Register a bot on the official QQ Bot platform (QQ 开放平台) and create an
   app. Do not use a personal-account protocol or an unofficial SDK.
2. Enable the **group and C2C** message event capability for the bot.
3. Add the bot to any group where it must receive messages, and @-mention it in
   that group. C2C messages require the user to open the bot conversation.
4. Supply environment variables **out of band** to the daemon process. Never
   commit them:

   | Variable | Required | Meaning |
   | --- | --- | --- |
   | `EMO_QQ_APP_ID` | yes | Bot app id |
   | `EMO_QQ_CLIENT_SECRET` | yes | Bot client secret |
   | `EMO_QQ_API_BASE` | no | Defaults to `https://api.sgroup.qq.com`; only the official HTTPS host is accepted |
   | `EMO_QQ_TOKEN_URL` | no | Defaults to `https://bots.qq.com/app/getAppAccessToken`; only the official HTTPS host and path are accepted |

5. Confirm which API base and token URL the app's console currently issues.
6. Confirm the bot can send C2C messages to a user openid and group messages to
   a group openid, and that passive replies work with `msg_id`/`msg_seq`.
7. Confirm the current direct-upload limit and `file_type` mapping for the file
   types you intend to send.

If credentials are absent, the daemon starts with no QQ channel and all other
functionality still works. If only one of the two required variables is set,
startup fails rather than silently running without QQ. Tests never read real
credentials and use recorded event fixtures plus fake transport and gateway
connectors.

## Format assumptions and API constraints

- Openids are opaque per bot/app. A user openid from one app must not be assumed
  to work in another.
- The gateway URL is discovered per connection and may change; it is never
  cached across reconnects.
- QQ's event `timestamp` is an RFC3339 string, not Unix milliseconds. The
  adapter parses it without adding a date-time dependency.
- The API base and token URL are separate services and are configured
  separately.
- Webhook mode is intentionally not implemented: it would need a public
  address and would violate emo's outbound-only process model.
- Unofficial QQ personal-account protocols are out of scope. The WeChat channel
  is served by the separate opt-in `emo-channel-wechat-desktop` macOS AX
  connector, not by any QQ adapter. WeCom is a separate official Intelligent Bot
  channel. Unofficial WeChat personal-account protocols are never implemented.

## Tests

Unit tests cover recorded C2C and group fixtures, image/file classification,
bot/unknown/malformed event rejection, mention extraction, timestamp parsing,
safe filenames, duplicate suppression, text and file send shape (including
reply `msg_seq`), destination parsing, download behavior, gateway frame
decoding, close-code classification, reconnect with resume state, retry after
connection failure, and that construction performs no connection.

`emo-testkit` adds:

- `qq_canary.rs`: receives and sends a unique canary through a fake QQ channel,
  restarts the daemon, and scans every isolated file and the captured log for
  plaintext.
- `qq_lock_order.rs`: asserts a daemon that loses the home lock never opens the
  QQ gateway, while each lock owner connects exactly once.
