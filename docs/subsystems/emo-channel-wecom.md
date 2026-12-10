# emo-channel-wecom

WeCom adapter using only the official **企业微信智能机器人 (WeCom Intelligent
Bot)** long connection. This is the independent `wecom` channel, display name
"企业微信", not the separate opt-in `wechat`/`微信` desktop channel. They share no
configuration, credentials, state, target parsing, docs, or status semantics.
The WeChat desktop connector for personal accounts (macOS Accessibility) is
not a message channel and is not loaded by the daemon: it never lists
conversations, reads, or sends, and the daemon exposes no runtime detection
state for it. The supported personal WeChat path is the official Tencent
iLink/ClawBot opt-in
beta. No personal-account protocol, Official Account callback, public URL,
webhook, relay, or inbound listener is implemented.

## Connection model

1. Open one outbound WebSocket to `wss://openws.work.weixin.qq.com` (default;
   configurable only as another absolute WSS URL).
2. Send `aibot_subscribe` with `body.bot_id` and `body.secret`.
3. Receive `errcode: 0` and then exchange message callbacks and commands over
   the same socket.

The subscribe frame is:

```json
{
  "cmd": "aibot_subscribe",
  "headers": { "req_id": "REQUEST_ID" },
  "body": { "bot_id": "BOTID", "secret": "SECRET" }
}
```

`BotID` and the long-connection `Secret` are **not** the callback-mode
`Token`/`EncodingAESKey`. The platform allows only one effective connection per
bot; a new subscription disconnects the old client and sends it a
`disconnected_event`.

`emo_channel_wecom::from_env` performs no network I/O. The subscribe handshake
starts from `Channel::connect`, which the daemon invokes only after it holds the
exclusive per-home lock. A second `emo-daemon run` with the same home therefore
fails before touching the platform. The single-connection rule also matches
emo's one-daemon-per-home model.

## Inbound rules

Only `aibot_msg_callback` commands are normalized. `aibot_event_callback`
events such as `enter_chat`, `template_card_event`, and `feedback_event` are
ignored; `disconnected_event` triggers a fresh subscription instead of being
delivered as a message.

| `msgtype` | Body normalization | Kind |
| --- | --- | --- |
| `text` | `text.content` | Text |
| `mixed` | all text `msg_item` contents joined by `\n`; image items become attachment refs | Text, or Image when only images |
| `image` | `image.url` as an attachment ref | Image |
| `file` | `file.url` as an attachment ref | File |
| `video` | `video.url` as an attachment ref | File |
| `voice` | `voice.content` (platform speech-to-text result) | Text |
| `stream` / `event` / unknown | dropped | — |

- `msgid` is required and is the dedupe key. Repeated suppression logs use the
  `Seen N×` convention and contain no body.
- Conversation ids are `user:<from.userid>` for single chat and
  `group:<chatid>` for group chat. A group callback without `chatid` is dropped.
- `create_time` is Unix seconds; it is converted to milliseconds. A missing or
  invalid value falls back to local receipt time.
- Text and mixed bodies are capped at emo's 1 MiB policy limit. Oversized
  callbacks are dropped.
- Sender identity is hashed in the envelope. Raw user ids are not logged.
- Bodies, media URLs, AES keys, and full callback JSON are never logged.
- The inbound event queue is bounded at 1,024 events. When it is full the
  gateway waits for room instead of acking and dropping an event; shutdown
  interrupts the wait.

### Media

Inbound image/file/video callbacks expose a provider URL that is valid for
about **5 minutes** and whose bytes are AES-256-CBC encrypted with the
callback's `aeskey`. This adapter normalizes the URL into an `AttachmentRef` but
does **not** download or decrypt media; `can_download` is false. A caller cannot
persist encrypted platform media through emo today.

## Outbound

Conversation ids require an explicit destination kind; raw ids are rejected so
a user id can never be routed as a group id:

| Prefix | `chatid` | `chat_type` |
| --- | --- | --- |
| `user:` | user `userid` | `1` (single) |
| `group:` | group `chatid` | `2` (group) |

Text is always sent as WeCom **markdown** for both passive replies and
proactive pushes, because emo sends plain Harness text rather than a stream.
Markdown content is capped at the documented 20,480 bytes. WeCom renders
markdown syntax; a Harness body containing `#`, `*`, or links will render
accordingly rather than as literal characters. No `text` msgtype exists for a
normal `aibot_respond_msg`.

### Passive reply

When `reply_to` names a message received on this process, the adapter sends a
passive `aibot_respond_msg`. The official "回复普通消息" section states that
`aibot_respond_msg` supports 流式消息、模板卡片、markdown、文件消息、语音消息、
图片消息和视频消息; its concrete request example uses `msgtype: stream`. emo
uses the documented supported `markdown` form for plain text:

```json
{
  "cmd": "aibot_respond_msg",
  "headers": { "req_id": "<callback req_id>" },
  "body": { "msgtype": "markdown", "markdown": { "content": "..." } }
}
```

The callback `req_id` is remembered in memory, keyed by `msgid`, in a bounded
2,048-entry map. Entries older than the documented 24-hour reply window are not
used. The map holds identifiers only. If the mapping is unknown or expired, the
adapter falls back to a proactive push, because the platform requires the
conversation entry that the destination prefix provides.

### Proactive push

For a new send, or a reply whose callback target is gone:

```json
{
  "cmd": "aibot_send_msg",
  "headers": { "req_id": "REQUEST_ID" },
  "body": {
    "chatid": "CHATID",
    "chat_type": 1,
    "msgtype": "markdown",
    "markdown": { "content": "..." }
  }
}
```

The user must have messaged the bot in that conversation before a proactive push
is accepted. The platform does not return a message id for long-connection
commands, so `SentRef.message_id` reports the adapter's own `req_id`. That value
contains no content or credentials.

File sends, media uploads, streaming replies, template cards, welcome replies,
and card updates are not implemented. `send_file` returns a clear error and
`ChannelInfo.can_send_file` is false.

## Keepalive, reconnect, and errors

- A `ping` command is sent every 30 seconds. A missing response before the next
  interval reconnects.
- After any close or error the adapter reconnects with bounded exponential
  backoff (initial delay, then 1, 2, 4, ... capped at 30 seconds) and sends a
  fresh `aibot_subscribe`. There is no resume primitive.
- A `disconnected_event` callback also causes a fresh subscription.
- Commands wait in a bounded 64-entry queue. Each waits at most 20 seconds for
  its matching `headers.req_id` response.
- WebSocket frames are capped at 2 MiB.
- Shutdown stops the gateway task and closes the socket. `shutdown` waits up to
  3 seconds.
- Gateway, frame, and command errors never include the full frame, markdown
  body, callback URL, bot secret, or signed media URL. Server `errmsg` values
  are not surfaced; only numeric `errcode` values are reported.

## Owner-supplied requirements

Real-tenant verification has **not** been performed in this repository. The
implementation follows the official long-connection documentation, but the bot
owner must supply credentials and confirm the flow:

1. Use a **WeCom enterprise** tenant. The `wecom` channel does not serve the
   separate opt-in `wechat` consumer channel.
2. Create an Intelligent Bot (智能机器人) and enable **API 模式 → 长连接** in the
   bot console. Do not configure callback mode for the same bot; the two receive
   modes are mutually exclusive.
3. Copy the bot's **BotID** and long-connection **Secret**. Do not use the
   callback `Token`/`EncodingAESKey`.
4. Make the bot visible to the intended users and groups. The exact console
   label for visibility/eligibility depends on the tenant and was not verified.
5. Supply environment variables **out of band** to the daemon process. Never
   commit them:

   | Variable | Required | Meaning |
   | --- | --- | --- |
   | `EMO_WECOM_BOT_ID` | yes | Intelligent Bot `BotID` |
   | `EMO_WECOM_BOT_SECRET` | yes | Long-connection `Secret` |
   | `EMO_WECOM_WS_URL` | no | Defaults to `wss://openws.work.weixin.qq.com`; only the official WSS host on port 443 with an empty/root path is accepted, with no credentials, query, or fragment |

6. Confirm the bot receives single-chat text and group @-mention text
   callbacks, and that replies using the callback `req_id` succeed.
7. Confirm proactive `aibot_send_msg` markdown pushes to a user who has already
   messaged the bot, and to a group.

If both credentials are absent, the daemon starts without WeCom and all other
functionality still works. Setting only one fails startup rather than silently
running without the channel.

## Quotas and limitations

| Item | Documented value |
| --- | --- |
| Effective long connections per bot | 1 |
| Recommended heartbeat | 30 seconds |
| Reply window after a message callback | 24 hours |
| Replies + proactive pushes per conversation | 30/minute and 1,000/hour combined |
| Markdown content | at most 20,480 bytes |
| Incoming media URL validity | about 5 minutes |
| Temporary uploaded media validity | 3 days |
| Incoming file/video callback size | up to 100 MB (not downloaded by emo) |
| Streaming reply completion | 10 minutes (not implemented) |
| Welcome/card-update reply | 5 seconds (not implemented) |
| Upload chunk / session limits | not implemented |

The platform enforces these quotas; emo does not pre-empt the per-conversation
rate limit. The daemon's global send budget is not a WeCom-specific quota
implementation, and no local retry or 429 handling is implemented. A rejected
command surfaces only its numeric `errcode`.

## Unverified items

- No real WeCom tenant or Intelligent Bot credentials were used; no live
  end-to-end call was made.
- Console eligibility, labels, gray-rollout behavior, and whether a given tenant
  exposes **API 模式 → 长连接** were not verified.
- Exact error codes for invalid credentials, quota exhaustion, and expired
  reply windows are not documented in the reviewed material.
- Consumer WeChat accounts are served by a separate `wechat` channel and are not
  served by this bot type; treat this adapter as enterprise WeCom only.
- Whether `create_time` is always present on `aibot_msg_callback` was not
  confirmed; the adapter falls back to receipt time.
- Group media callbacks are documented as mapped to AI-assistant sessions; emo
  accepts any group callback that includes `chatid`.

## Tests

Unit tests in the crate cover recorded text, group mixed text/image, media and
voice normalization, event/unknown/malformed rejection, dedupe and reply-target
metadata, passive versus proactive send targets, destination validation,
markdown size limits, config validation and secret redaction, frame decoding,
disconnect detection, reconnect and shutdown, and two in-process loopback WSS
tests. The loopback tests use the real outbound connector and exercise
subscribe, ping keepalive, passive reply over the same socket, frame-capable
tungstenite framing, and reconnect after `disconnected_event`.

`emo-testkit` adds:

- `wecom_canary.rs`: receives and sends a unique canary through a fake WeCom
  channel, restarts the daemon, and scans every isolated file and the captured
  log for plaintext.
- `wecom_lock_order.rs`: asserts a daemon that loses the home lock never opens
  the WeCom gateway, while each lock owner connects exactly once.

## Official documentation

- Long connection: <https://developer.work.weixin.qq.com/document/path/101463>
- Receive messages: <https://developer.work.weixin.qq.com/document/path/100719>
- Receive events: <https://developer.work.weixin.qq.com/document/path/101027>
- Passive replies: <https://developer.work.weixin.qq.com/document/path/101031>
- Proactive pushes: <https://developer.work.weixin.qq.com/document/path/101138>
