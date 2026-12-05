# ADR 0008: Telegram uses only the official Bot API with outbound long polling

- Status: Accepted
- Date: 2026-12-05

## Context

emo needs a Telegram channel without weakening its one-daemon model,
no-message-persistence promise, outbound-only channel traffic, or local
send-confirmation boundary. Telegram personal-account clients and unofficial
protocols are out of scope. A webhook would require a public callback and add
inbound exposure that emo deliberately avoids.

## Decision

Implement `emo-channel-telegram` as an independent adapter over the official Bot
API only:

- Receive with `getUpdates` long polling over outbound HTTPS.
- Send text with `sendMessage`; do not implement media or personal-account
  access in this slice.
- Start polling only from `Channel::connect`, after the daemon owns its
  exclusive per-home lock.
- Use `chat:<numeric_chat_id>` conversation ids and chat-scoped message/reply
  references. Forum topics use `chat:<numeric_chat_id>:topic:<topic_id>`, and
  `sendMessage` carries `message_thread_id`; topics are never merged.
- Derive anonymous administrator identity from `sender_chat` before rejecting
  ordinary bot senders.
- Keep bodies only in bounded in-memory structures. Persist no updates, offset,
  bodies, or credentials. Deduplicate redelivered updates in memory.
- Pin requests to `https://api.telegram.org`, disable redirects, and redact all
  errors because the Bot token appears in URL paths.
- Honor Telegram 429 `retry_after` and use bounded exponential backoff for other
  failures.
- Preserve the daemon policy and explicit Harness send call; never auto-reply to
  inbound content.

## Consequences

No public address, certificate, webhook, relay, desktop automation, or personal
account is needed. The adapter receives only updates authorized for the Bot and
subject to Telegram's group privacy rules. Updates buffered but not consumed are
lost on daemon restart, as with other emo channels. Real-account behavior remains
unverified until an owner supplies a Bot token and confirms the documented flow.

See [the Telegram subsystem](../subsystems/emo-channel-telegram.md).
