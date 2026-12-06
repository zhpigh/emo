# ADR 0004: Unified email channel with owner-authorized recipients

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
4. **Prepare, then deliver with a bound draft.** The first `send_message` call
   prepares the intent without contacting SMTP. The daemon returns an opaque
   `email:draft:` handle. A second call uses the same text/file bytes and uses
   the handle as both `conversation_id` and `email.draft`. Drafts expire after a
   short TTL (default 120 seconds, maximum 300), are consumed before network
   submission, and bind the resolved account, actual recipients, subject, thread
   parent, exact body hash, and actual attachment names and hashes. Missing,
   expired, reused, or mismatched drafts fail closed. The draft is a
   binding/replay-control mechanism, not an approval capability.
5. **Per-send owner approval with no forgeable provenance.** The daemon checks
   every resolved To/Cc/Bcc address against the sending account's owner-configured
   allowlist; an empty list denies all sends. The allowlist is a destination
   catalog, not per-send authorization. Every external send, including text-only
   and allowlisted mail, requires explicit per-send owner approval. The current
   architecture has no trustworthy human-provenance surface, so production
   approval is unavailable: direct Harness/CLI/raw IPC approval fails closed with
   the typed `human_approval_unavailable`, and no SMTP send or budget charge
   occurs. A TTY, typed confirmation phrase, caller-supplied string, or raw IPC
   caller is not proof of human approval. The future integration point is a
   separate owner-only broker/challenge surface whose secret is never returned
   through Harness-facing APIs. Its short-lived, single-use artifact must bind the
   exact operation, draft, account/identity, recipients, subject, body digest,
   sanitized attachment names/content hashes, parent metadata, and expiry.
   Changed content/recipients, expiry, cross-draft use, and replay fail closed;
   approval state is memory-only. A feature-gated in-process stub exists solely
   for deterministic network-free tests and is never a production approval path.
   The local IPC capability remains a same-user trust boundary, but socket access
   does not grant approval provenance.
6. **Opaque references and no mail fields in task facts.** Conversation, message,
   and draft ids are opaque and irreversible. Harness-visible `MessageView.email`
   is metadata only. SQLite task facts retain only normal opaque handles,
   sender hash, size, kind, timestamps, direction, and status, never mail fields,
   body, attachments, or credentials. Bodies, MIME, and pending
   intents remain in daemon-process memory.
7. **Bounded, side-effect-free inbound.** Only explicitly watched folders are
   scanned, defaulting to `INBOX`; duplicate folder entries are rejected. Fetch
   uses `BODY.PEEK` and never sets `\Seen`. A UIDVALIDITY change invalidates old
   UID/dedupe state before issuing UID commands in the new space. A transient
   connect, authenticate, select, poll, fetch, or IDLE failure after a successful
   cycle preserves the last committed UID cursor and delivery-dedupe state; the
   worker reconnects and retries from that cursor instead of replaying delivered
   mail. A deterministic per-message tagged `NO` to `UID FETCH` is different: the
   daemon records a bounded metadata-only quarantine key, skips that UID in the
   same UIDVALIDITY space, continues later UIDs, commits the cursor, and reports
   `degraded`; it never claims the quarantined message was delivered. Protocol,
   IO, timeout, malformed-response, and UID-mismatch failures remain transient
   poll errors and preserve the prior cursor. A poll that reports no forward
   progress while claiming backlog also
   preserves the prior committed state and fails the cycle. IDLE waits are
   bounded to 25 seconds with a bounded polling fallback. At most four folder
   workers run concurrently, each with independent reconnect/backoff, and
   shutdown signals and joins workers. `connected` means at least one watched
   folder has completed a successful poll cycle; a previously healthy folder is
   marked unhealthy after three consecutive failures. Metadata and thread caches
   are each capped at 2,048 entries and 4 MiB of conservatively accounted heap
   bytes; pending drafts are capped at 2,048 entries and 8 MiB. Eviction is
   deterministic oldest-first, replacement refreshes age, and an individually
   oversize pending draft is rejected rather than returning an unusable handle.
   Oversize or malformed mail fails closed.
8. **Constrained replies and attachments.** Replies use only the in-memory
   thread parent for `In-Reply-To`/`References`; caller-supplied RFC Message-IDs
   are not reply targets. The retained `References` chain is bounded to 32 ids
   and 4 KiB, each id is at most 512 bytes, and control/whitespace-injected ids
   are discarded while valid later ids remain. Recipients come from `Reply-To`,
   otherwise non-self `From`; there is no implicit To/Cc reply-all, and explicit
   To/Cc are preserved.
   Attachments and Bcc default off. Allowed file sends are confined to
   `EMO_SEND_ROOT`, encoded as base64 MIME in memory, and never extracted to
   disk. Every external send requires the per-send owner approval in decision 5.
   There is no inbound attachment download.
9. **No desktop automation or automatic mail actions.** Email never takes mouse,
   keyboard, focus, or the active window. It does not auto-reply, auto-forward,
   auto-archive, auto-mark-as-read, or change labels.

## Consequences

- Harnesses use the common `list_channels`, `list_conversations`,
  `read_messages`, and two-step `send_message` surface. Email-specific fields
  live under the `email` request object.
- External email delivery is intentionally blocked until an owner-provenance
  broker is integrated; text-only and allowlisted sends are not exempt. Draft
  preparation and metadata-only review remain available, but no forgeable
  terminal, string, or IPC approval path is preserved.
- UID cursor, dedupe, quarantine, metadata, thread, pending-draft, and approval
  state are memory-only. After a daemon/process restart there is no durable cursor or body
  history to resume from, so the channel performs a fresh provider-visible scan.
  Delivery is therefore at-least-once across restarts: a message delivered before
  the restart may be delivered again. This is the explicit trade-off for never
  persisting message bodies, MIME, credentials, or cursor/dedupe state.
- A failed or uncertain SMTP submission cannot be retried with the consumed
  draft; the caller must prepare a fresh intent and consider the risk of a duplicate.
  Every successful submission returns a unique daemon-generated sent reference,
  independent of repeated SMTP status text.
- Provider-specific behavior that IMAP/SMTP cannot represent honestly is marked
  unsupported rather than approximated. Provider retention remains outside
  emo's promise, as in [ADR 0002](0002-no-message-storage.md).
- Email CLI metadata and bodies use bounded stdin framing rather than argv, so
  recipients, subjects, attachment metadata, credentials, tokens, and bodies do
  not appear in process listings. Daemon message reads use exact serialized
  8 MiB page bounds: individually oversized messages are omitted intact with
  `overflow` and `next_cursor`, never truncated into ambiguous partial JSON.
  Oversized encoding is rejected by the shared line encoder.
- Automated tests require no provider credentials or external network. Mock
  transports cover deterministic channel behavior; loopback TLS tests exercise
  the real rustls IMAP/SMTP connectors and certificate validation. No live
  provider credentials or live-provider integration test was available, so
  provider-specific SASL/OAuth refresh, IDLE behavior, Sent-folder side effects,
  and provider limits remain unverified deployment items.
- The item-88 plugin-v1 manifest used by the independent Harness packaging
  descriptors cannot faithfully represent email. Its closed empty config schema,
  static empty credential/environment lists, `harness.plan`-only capability, and
  disabled attachments cannot express dynamic `EMO_EMAIL_ACCOUNT_<PREFIX>_*`
  credential names, two-step pending drafts, attachment bytes, or separate
  owner-provenance approval. Email therefore remains on the native channel,
  MCP/CLI, local IPC review, and future owner-only broker path; plugin-v1
  integration must extend the
  contract before it can carry email and must not weaken these boundaries to fit
  the current descriptor. ADR 0004 is reserved for this email decision (the
  performance ADR sequence starts at 0005), so plugin-v1 work must link to this
  ADR and take the next free ADR number rather than reuse or renumber 0004.
