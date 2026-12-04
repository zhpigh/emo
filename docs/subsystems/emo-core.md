# emo-core

`crates/emo-core` is the dependency-light domain crate. It defines the shared
vocabulary and the redaction primitives used by every process.

## Types

- `Envelope`: `source`, `conversation_id`, `message_id`, `timestamp`,
  `sender_hash`, `kind`, `size`, `reply_to`, `mentions`. There is deliberately
  no body field.
- `InboundMessage`: envelope, `SecretBytes` body, attachment references.
- `OutboundMessage`: channel, conversation, `SecretBytes` body, reply target.
- `SentRef`, `MessageView`, `ChannelInfo`, `ConversationInfo`.
- `EventSource`, `ChannelSender`, `Channel`: outbound-only channel interfaces.
- `Policy` and `RateBudget`: size, channel/conversation allowlists, and sliding
  send budgets.
- `EmoError` and `EmoResult`.

## Plaintext discipline

`SecretBytes` wraps `Zeroizing<Vec<u8>>`, hashes explicitly when a correlation
value is needed, and prints only `<redacted>` plus a length. `MessageView` has a
manual `Debug` implementation that redacts `text` and zeroizes the text when
dropped. `InboundMessage` and `OutboundMessage` use `SecretBytes`, so their
derived debug output is also redacted.

Hashes are metadata, not encryption. A hash can still correlate known
plaintext; do not log hashes of low-entropy secrets or bodies.

## Tests

Unit tests cover envelope field allowlists, size validation, redaction, policy
allowlists, and sliding budgets. `tests/docs_index.rs` enforces documentation
coverage and the exact README promise wording.
