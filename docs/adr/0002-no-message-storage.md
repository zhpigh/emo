# ADR 0002: Never persist message content

- Status: accepted
- Date: 2026-12-04

## Context

emo is a bridge to platforms that already store messages. The useful, honest
promise is narrower than “the platform does not store messages”:

> emo 客户端不持久化消息。

To make that promise testable, storage must be designed so there is nowhere to
put a body even if a caller supplies one.

## Decision

1. Inbound plaintext lives in `SecretBytes(Zeroizing<Vec<u8>>)`.
2. The daemon ring is bounded by message count, total bytes, and TTL. It exists
   only in process memory. Restarting the daemon empties it.
3. `emo-store` persists task facts only: message id, source, conversation id,
   sender hash, direction, status, size, kind, and timestamp. The table has no
   body, text, content, payload, or raw-message column.
4. Logs contain identifiers, sizes, hashes, and status. They never contain
   plaintext, credentials, or full event payloads. Debug formatting of
   `SecretBytes` and `MessageView` redacts plaintext.
5. Debug/audit output defaults to IDs only. The explicit message-reading path
   may return bodies to an authorized Harness because that is the product
   function, but it does not write them to disk.
6. Architecture tests fail if the persisted column allowlist changes or if a
   content identifier appears in the schema. A canary test sends a unique
   string through a fake channel, restarts the daemon, and scans the isolated
   user, temp, database, token, and log files for it.

## Consequences

- `emo recv` cannot replay messages that have expired from the ring or were
  present before a restart.
- Task history can answer “was this message handled?” but never “what did it
  say?”.
- A future feature that wants message history requires a new ADR and an
  explicit product decision; it cannot be added as a quiet schema migration.
- Attachments are downloaded only when a caller asks, to a caller-chosen path.
  That is explicit data handling by the caller, not background persistence.

## Explicit non-claims

emo does not claim that Feishu, DingTalk, QQ, Discord, WeCom, WeChat, the operating
system, or backups do not retain messages. Those are outside this client's
control.
