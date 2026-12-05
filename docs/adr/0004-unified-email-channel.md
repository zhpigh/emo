# ADR 0007: Unified email channel with reviewed sends

- Status: Accepted
- Date: 2026-12-05

## Context

Email is a cross-domain communication channel for personal and work
coordination. It fits emo's resident-daemon, bounded-memory,
no-message-persistence architecture without GUI automation, webhooks, public
relays, or desktop focus.

Providers differ, but users think in terms of one mail channel. Splitting
personal, enterprise, Gmail, and Outlook mail into top-level channels would leak
provider plumbing into the product surface. Mail sends also carry a distinct
risk: a Harness can be steered by untrusted content to disclose information or
send it to a new recipient. A digest that a caller can compute from request
fields does not establish that a person reviewed the actual resolved message.

## Decision

1. **One user-visible channel.** emo exposes exactly one email channel: id
   `email`, display name “邮件”, and `Envelope.source = "email"`. Mailboxes,
   sending identities, IMAP/SMTP endpoints, and future provider APIs are
   internal account/transport details. `email:personal` and similar strings are
   never channel instances.
2. **Real production transports.** `EmailChannel::new` uses rustls TLS IMAP and
   SMTP connectors. Implicit TLS with certificate and hostname validation is
   mandatory on IMAP 993 and submission 465; there is no cleartext fallback.
   Injected session traits remain test seams, and mocks are test-only. OAuth2 is
   preferred; app passwords are explicit opt-in; primary-password/basic auth is
   unsupported. OAuth refresh belongs behind the transport boundary with
   daemon-only environment configuration (`EMO_EMAIL_OAUTH_TOKEN_URL`,
   `EMO_EMAIL_OAUTH_CLIENT_ID`, optional `EMO_EMAIL_OAUTH_CLIENT_SECRET`, and
   optional `EMO_EMAIL_OAUTH_SCOPE`). Refresh endpoints must be HTTPS, redirects
   are disabled, and token-bearing buffers are zeroized.
3. **Fail-closed identity.** One account is implicit. With multiple accounts,
   `from` may be omitted only when exactly one explicit default identity exists;
   otherwise it is required. Unknown, mismatched, duplicate, or ambiguous
   identities are denied. Internal account ids are not Harness selectors.
4. **Prepare, then deliver after approval.** The first `send_message` call
   contains the mail intent and prepares it without contacting SMTP. The daemon
   returns `EmailPreparation { conversation_id: "email:draft:<random>",
   confirmation: "email:approval:<random>" }`. After review, a second call uses
   the same text/file bytes and only `email { draft, confirm }`, with
   `conversation_id` equal to the draft handle. This is the only path that
   submits mail.
5. **Server-owned, bound, single-use approval.** Approval handles contain
   cryptographically random values and cannot be minted from request content.
   They expire after a short TTL (default 120 seconds, maximum 300), are
   consumed before network submission, and bind the resolved account, actual
   recipients, subject, thread parent, exact body hash, and actual attachment
   names and hashes. Missing, expired, reused, or mismatched approval fails
   closed. Every external recipient requires approval. A nonempty configured
   recipient allowlist must contain every actual To/Cc/Bcc address; an empty
   allowlist imposes no recipient restriction. Allowlists and matching domains
   never waive approval.
6. **Opaque references and no mail fields in task facts.** Conversation, message,
   and draft ids are opaque and irreversible. Harness-visible `MessageView.email`
   is metadata only. SQLite task facts retain only normal opaque handles,
   sender hash, size, kind, timestamps, direction, and status, never mail fields,
   body, attachments, credentials, or approval handles. Bodies, MIME, and pending
   intents remain in daemon-process memory.
7. **Bounded, side-effect-free inbound.** Only explicitly watched folders are
   scanned, defaulting to `INBOX`. Fetch uses `BODY.PEEK` and never sets `\Seen`.
   A UIDVALIDITY change invalidates old UID/dedupe state before issuing UID
   commands in the new space. IDLE waits are bounded to 25 seconds with a
   bounded polling fallback. At most four folder workers run concurrently, each
   with independent reconnect/backoff, and shutdown signals and joins workers.
   Metadata, thread, and dedupe caches are each capped at 2048 entries. Oversize
   or malformed mail fails closed.
8. **Constrained replies and attachments.** Replies use only the in-memory
   thread parent for `In-Reply-To`/`References`; caller-supplied RFC Message-IDs
   are not reply targets. Recipients come from `Reply-To`, otherwise non-self
   `From`; there is no implicit To/Cc reply-all, and explicit To/Cc are preserved.
   Attachments and Bcc default off. Allowed file sends are confined to
   `EMO_SEND_ROOT`, encoded as base64 MIME in memory, and never extracted to
   disk. There is no inbound attachment download.
9. **No desktop automation or automatic mail actions.** Email never takes mouse,
   keyboard, focus, or the active window. It does not auto-reply, auto-forward,
   auto-archive, auto-mark-as-read, or change labels.

## Consequences

- Harnesses use the common `list_channels`, `list_conversations`,
  `read_messages`, and two-step `send_message` surface. Email-specific fields
  live under the `email` request object.
- A failed or uncertain SMTP submission cannot be retried with the consumed
  approval; the caller must prepare and review a fresh intent.
- Provider-specific behavior that IMAP/SMTP cannot represent honestly is marked
  unsupported rather than approximated. Provider retention remains outside
  emo's promise, as in [ADR 0002](0002-no-message-storage.md).
- Automated tests require no provider credentials or external network. Mock
  transports cover deterministic channel behavior; loopback TLS tests exercise
  the real rustls IMAP/SMTP connectors and certificate validation. No live
  provider credentials or live-provider integration test was available, so
  provider-specific SASL/OAuth refresh, IDLE behavior, Sent-folder side effects,
  and provider limits remain unverified deployment items.
- A future provider API adapter requiring push/webhook notifications would need
  a new ADR because it conflicts with the outbound-only architecture.
