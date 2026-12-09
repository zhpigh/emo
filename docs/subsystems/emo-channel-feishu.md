# emo-channel-feishu

Feishu/Lark self-built app adapter. Feishu (`feishu` / 飞书) is one of the six
owner-approved Stage 1 acceptance channels — WeChat, DingTalk, Feishu,
Telegram, WhatsApp Cloud, and Slack — together with one standard CLI / MCP /
Skill / custom-script access layer (see
[unified access](../unified-access.md)).

The repository implements more channels than Stage 1 requires, and each of them
is implemented and supported: the official
[DingTalk adapter](emo-channel-dingtalk.md), the official
[QQ Bot adapter](emo-channel-qq.md), the official
[Discord Bot adapter](emo-channel-discord.md), the official
[WeCom Intelligent Bot adapter](emo-channel-wecom.md), and the official
[Slack](emo-channel-slack.md) and [Telegram](emo-channel-telegram.md)
adapters, among the rest of
[the capability matrix](../channel-capability-matrix.md). Those extra channels
sit outside the Stage 1 acceptance scope; they are not missing, unimplemented,
or broken.

The supported personal WeChat path is the official Tencent iLink/ClawBot
opt-in beta channel, not desktop automation. The separate
[WeChat desktop connector](emo-channel-wechat-desktop.md) (macOS
Accessibility) is not a message channel and is not loaded by the daemon: it
never lists conversations, reads, or sends, and the daemon exposes no runtime
detection state for it. WeCom and
WeChat do not share configuration or credentials. Unofficial WeChat and QQ
personal-account protocols remain out of scope.

## Runtime boundary

The daemon uses only the explicitly installed and enabled [Feishu plugin](emo-plugin-feishu.md).
It exposes text events and same-chat text posts, not a native referenced reply,
file upload, or download. The attachment operations and resource scope below
belong to the underlying adapter crate, not the shipped plugin.

## Connection model

Receive events use Feishu's official WebSocket long-connection protocol through
the `feishu-ws` crate. The daemon connects outbound; there is no public callback
URL, domain, certificate, or relay. The transport handles protocol frames,
heartbeats, ordering, split frames, acknowledgements, and reconnects.

`emo_channel_feishu::from_env` only constructs the adapter and performs no
network I/O. The WebSocket starts from the `Channel::connect` hook, which the
daemon invokes only after it holds the exclusive per-home lock. A second
`emo-daemon run` with the same credentials therefore cannot displace the
resident long connection before its lock attempt fails.

The event handler synchronously validates and enqueues the event into a bounded
channel with `try_send`, then returns. The protocol acknowledgement is therefore
immediate (well under the 3-second requirement). If the in-process queue is
full, the event is dropped rather than blocking the ack.

## Inbound rules

- Accept only `im.message.receive_v1` events.
- Reject bot/app senders.
- Accept direct messages.
- In group chats, accept only messages whose mentions include the bot. If the
  bot open id is unavailable, group events are dropped (fail closed), so set
  `EMO_FEISHU_BOT_OPEN_ID` or grant bot-info access.
- Text bodies are retained as `SecretBytes`. File and image events retain only
  references (`file_key`, name, message id, type).
- Duplicate message ids are suppressed in memory. Repeated suppression logs use
  the `Seen N×` convention from `LESSONS.md`.
- Sender identity is hashed; raw sender ids are not put in the envelope.

## Outbound

The REST transport caches `tenant_access_token` until shortly before expiry and
supports:

- send text to a chat (`chat_id`),
- upload a file then send it,
- download a message resource for an explicit caller destination through a
  bounded stream capped at 32 MiB, so chunked responses cannot buffer without
  limit.

Downloads are capped at 32 MiB and reject a destination that already exists.
Filenames are sanitized for terminal safety before upload. Errors and logs do
not include bodies or the app secret.

## Owner-supplied requirements

The app owner must provide/perform all of the following outside this repo:

1. Create a Feishu **self-built application** and publish a version available
   to the intended users.
2. Enable **long-connection event subscription** (使用长连接接收事件), not a
   webhook URL.
3. Subscribe to the `im.message.receive_v1` event.
4. Grant and approve these scopes (minimum set):
   - `im:message.p2p_msg:readonly` — read direct messages sent to the bot
   - `im:message.group_at_msg:readonly` — read group messages that mention the bot
   - `im:message:send_as_bot` — send as the bot
   - `im:resource` — upload and download images/files
   Some tenants expose the broader `im:message` instead of separate read
   scopes; grant that only if the narrow scopes are unavailable.
5. Add the bot to any group where it should receive @-mentions.
6. Supply environment variables **out of band**. Never commit them:

   | Variable | Required | Meaning |
   | --- | --- | --- |
   | `EMO_FEISHU_APP_ID` | yes | App ID (`cli_...`) |
   | `EMO_FEISHU_APP_SECRET` | yes | App secret; read once, stored only in env |
   | `EMO_FEISHU_BOT_OPEN_ID` | recommended | Bot `open_id` used to filter @-mentions |
   | `EMO_FEISHU_DOMAIN` | no | Defaults to `https://open.feishu.cn`; only that host or `https://open.larksuite.com` for Lark international is accepted |

7. For file download, grant the app access to the message resource. For file
   send, ensure the bot can upload to the target chat.

If Feishu credentials are absent and no enabled plugin provides `feishu`, the
daemon simply does not load a Feishu channel; other configured channels still
load and all other functionality (doctor, CLI guidance, fake-channel tests)
still works. Tests never read real credentials and use recorded JSON fixtures
plus a mock transport.

## Format assumptions

Chat ids used by `send` are Feishu `chat_id` values (`oc_...`), as found in the
inbound envelope's `conversation_id`. User open ids are not chat ids.

## Tests

Fixture tests cover direct text, group file with mention filtering, bot/non-
message rejection, duplicate suppression, text/file send, safe filenames, and
download behavior.
