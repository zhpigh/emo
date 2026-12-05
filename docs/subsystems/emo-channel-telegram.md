# emo-channel-telegram

Telegram adapter using only the **official Bot API**. It opens outbound HTTPS
`getUpdates` long polls; it has no webhook, public callback, inbound listener,
relay, personal-account API, or client protocol. It cannot read account history:
only updates Telegram delivers to the configured Bot are considered.

See [ADR 0008](../adr/0008-telegram-official-bot-api.md) for the decision.

## Connection model

1. `from_env` reads and locally validates `EMO_TELEGRAM_BOT_TOKEN`. No network
   I/O occurs during configuration or construction.
2. The daemon acquires its exclusive per-home lock before calling
   `Channel::connect`. A losing second daemon therefore cannot start a poll or
   displace the resident poller.
3. `connect` starts one sequential long-poll task:
   `POST https://api.telegram.org/bot<TOKEN>/getUpdates` with
   `allowed_updates=["message"]`, `limit=100`, and `timeout=30` seconds.
4. Offset advances to `max(update_id) + 1` only after the whole batch has been
   placed in memory. A full bounded queue applies backpressure instead of
   acknowledging and dropping updates. Shutdown interrupts both polling and
   queue waits.

Redirects are disabled. HTTP errors are reduced to numeric status/category;
server descriptions, response bodies, URLs, and underlying transport errors are
never surfaced because the request URL contains the token. Response bodies are
capped at 4 MiB. Credentials exist only in the daemon environment and a
zeroizing config value.

## Inbound rules

Only `message` updates with a positive `message_id`, a nonzero numeric chat id,
and nonempty `text` are normalized. A present `sender_chat` is handled first as
the sender identity; otherwise bot senders are rejected. This accepts anonymous
administrator messages even when Telegram supplies a synthetic bot-shaped `from`.
Supported chat types are `private`, `group`, and `supergroup`; channel posts,
edited messages, media, captions, service events, and all other update types are
ignored.

| Field | Normalization |
| --- | --- |
| `source` | `telegram` |
| `conversation_id` | `chat:<numeric_chat_id>`, or `chat:<numeric_chat_id>:topic:<topic_id>` when `message_thread_id` is present |
| `message_id` | Conversation id plus `:<message_id>` |
| `reply_to` | Exact conversation id plus `:<reply_to_message.message_id>` |
| sender | Numeric `from.id`, or the namespaced `sender-chat:<id>` when `sender_chat` is present; hashed by the envelope |
| timestamp | `date` Unix seconds converted to milliseconds; local time if absent |
| body | UTF-8 text in memory only, at most emo's 1 MiB limit |
| mentions | `mention` text slices or `text_mention` user ids; Telegram UTF-16 offsets are respected |
| attachments | None; media is not downloaded |

Forum topic identity is preserved end to end: topics in one supergroup have
different conversation ids, replies must match the destination topic, and sends
pass the topic as `message_thread_id`. A malformed element without an integer
`update_id` is skipped with a metadata-only warning instead of ending the event
source.

Update IDs are deduplicated in a bounded 2,048-entry in-memory set. Repeated
suppression logs use the `Seen N×` convention and contain only the numeric update
id. The queue is bounded at 1,024 raw updates. Bodies and raw update JSON are
never written to disk or logs; daemon restart clears all buffered updates.

Telegram group privacy mode still applies: the Bot receives commands/replies in
groups unless the owner disables privacy through BotFather. emo does not bypass
that control or request personal-account history.

## Outbound

Only text sends are implemented. Conversation targets require the explicit
`chat:<numeric_chat_id>` form, or `chat:<numeric_chat_id>:topic:<topic_id>` for
forum topics; bare ids and malformed ids are rejected. A reply reference must
use the exact same conversation as the destination, including its topic.
Requests call the official `sendMessage` endpoint with optional
`reply_parameters: {"message_id": ...}` and top-level `message_thread_id` for
topic sends. A missing reply target is an API error; emo does not silently turn
it into a new message.

Text must be valid UTF-8 and contain 1..=4,096 Unicode characters, matching
Telegram's text-message limit. Link previews are disabled. The normal daemon
policy and explicit Harness send call remain the send-confirmation boundary;
receiving a message never triggers an automatic reply. File sends and media
downloads return clear errors, and `ChannelInfo` advertises both capabilities as
false.

## Reconnect, offset, and rate limits

- Network failures, non-2xx responses, and malformed responses trigger bounded
  exponential reconnect backoff: 1, 2, 4, ... seconds, capped at 30 seconds.
- HTTP 429 uses Telegram's JSON `parameters.retry_after` (or the `Retry-After`
  header when JSON is unavailable). The task waits for that interval before
  polling again; it does not spin or retry inside a single request.
- Successful batches reset backoff and preserve the latest confirmed offset.
  Telegram may redeliver an unacknowledged batch; the in-memory dedupe set
  suppresses repeats while the process remains running. Restart intentionally
  starts without an offset or dedupe history and may see redeliveries again.
- Poll requests have a 45-second HTTP timeout (30-second long poll plus margin).
- Shutdown signals the task and waits up to three seconds. There is one poller
  per channel, and `connect` is idempotent.

The queue is not persisted, so updates not yet consumed are lost on process
termination. This is consistent with emo's no-message-persistence contract.

## Owner-supplied requirements

Real-account behavior has **not** been verified. The owner must:

1. Create a Bot with Telegram's official BotFather and obtain its token.
2. Supply `EMO_TELEGRAM_BOT_TOKEN` out of band to the process starting
   `emo-daemon`; never commit it. A missing token disables this channel. An
   invalid token fails local validation without contacting Telegram.
3. Ensure the Bot is allowed to receive the intended private/group messages.
   Group privacy mode and Bot visibility are Telegram-side settings.
4. Confirm private text, group command/reply text, anonymous-admin text,
   forum-topic isolation and sends using `chat:<id>:topic:<topic_id>`, and
   proactive sends using `chat:<id>` with the real account.
5. Confirm token revocation, bot permissions, quota errors, and actual
   `retry_after` values in the owner's environment.

No optional API-base override is accepted: production requests are pinned to
`https://api.telegram.org`, preventing accidental credential forwarding to a
configurable host. Tests inject a mock transport and never call Telegram.

## Quotas and limitations

Telegram enforces Bot API quotas independently. emo does not claim to implement
a complete per-chat or global quota scheduler. A `sendMessage` rejection is
returned to the caller; inbound 429 handling follows `retry_after`. The adapter
does not implement media, files, stickers, commands, inline mode, webhooks,
Telegram-specific formatting, update persistence, or personal-account access.

## Tests

Deterministic crate tests cover recorded private/group, two-topic forum, and
anonymous-administrator fixtures, UTF-16 mention extraction, chat/topic-scoped
message and reply ids, anonymous sender identity, bot/media/channel rejection,
bounded queue behavior, update deduplication, malformed-update skipping, strict
destination parsing, topic-aware send parameters, send validation, offset
advancement, 429 delay handling, reconnect, redacted HTTP errors, and
construction/connect separation. No test requires a token or network.

`emo-testkit` adds:

- `telegram_canary.rs`: sends and receives a unique canary through the real
  channel with a fake transport, restarts the daemon, and scans every isolated
  file plus captured logs for plaintext.
- `telegram_lock_order.rs`: proves only lock owners poll Telegram and a losing
  daemon makes zero requests.

## Official documentation

- Bot API: <https://core.telegram.org/bots/api>
- `getUpdates`: <https://core.telegram.org/bots/api#getupdates>
- `sendMessage`: <https://core.telegram.org/bots/api#sendmessage>
- Long polling: <https://core.telegram.org/bots/api#getupdates-long-polling>
- BotFather: <https://core.telegram.org/bots#botfather>
