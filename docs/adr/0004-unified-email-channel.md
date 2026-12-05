# ADR 0004: Unified email channel with internal account adapters

- Status: Accepted (first-version implementation with injected IMAP/SMTP transports)
- Date: 2026-12-05

## Context

Email is a traditional cross-domain communication channel used for both personal
and work coordination. It maps cleanly onto emo's resident-daemon,
outbound-only, no-persistence architecture, and it needs no GUI automation,
webhook, public relay, or desktop focus.

Providers differ (Gmail, Outlook, generic IMAP providers), but users think in
terms of one channel: their mail. Splitting personal, enterprise, Gmail, and
Outlook mail into separate top-level channels would leak provider plumbing into
the product surface and multiply Harness-visible channels.

## Decision

1. **One user-visible channel.** emo exposes exactly one email channel: id
   `email`, display name “邮件”, `Envelope.source = "email"`. Personal email,
   enterprise email, Gmail, Outlook, IMAP, SMTP, and future provider APIs are
   internal account/transport details. `email:personal` and similar strings are
   never user-visible channel instances. `list_channels` returns at most one
   `email` entry.
2. **Internal accounts.** Each configured mailbox is an internal account record
   (endpoints, auth mode, allowed/from identity, watched folders, external
   recipient policy) inside the daemon. Harnesses see email conversations and
   identities, not vendor channels or account ids as selectors.
3. **Fail-closed identity.** With one configured account it is the implicit
   identity. With several, a send without an explicit `from` identity is
   denied; a mismatched identity is denied.
4. **Generic transports first.** The first version uses IMAP for inbound and
   SMTP submission for outbound behind injected session traits. TLS is
   mandatory (implicit TLS on IMAP 993 / submission 465; no cleartext
   fallback). OAuth2 is preferred; owner-provisioned app passwords are an
   explicit opt-in; an account's primary password (basic auth) is never
   supported. Gmail API and Microsoft Graph adapters may be added later behind
   the same channel.
5. **Inbound without side effects.** Inbound uses IMAP IDLE when advertised
   with a bounded polling fallback; only explicitly watched folders (default
   INBOX) are scanned; fetch uses `BODY.PEEK` and never sets `\Seen`;
   UIDVALIDITY/UID state stays in memory; duplicates dedupe by normalized RFC
   `Message-ID` (primary) and account+folder+UIDVALIDITY+UID (delivery key).
   Oversize or malformed messages fail closed.
6. **No persistence.** Message bodies, HTML, MIME bytes, attachment bytes,
   snippets, tokens, and secrets live only in daemon-process memory
   (`SecretBytes`, bounded ring). Nothing new is added to `emo-store`, logs, or
   test artifacts. Logs carry identifiers, hashes, sizes, and categories only.
7. **Bounded outbound surface.** Text send is enabled by default; attachments
   are disabled unless `EMO_EMAIL_ALLOW_ATTACHMENTS=1` and a send root are
   configured. Reply sets `In-Reply-To`/`References` from the in-memory thread.
   No auto-reply, auto-forward, auto-archive, auto-mark-as-read, reply-all, or
   forward in the first version. `bcc` is denied unless explicitly enabled.
8. **Explicit external confirmation.** Any send to an external recipient
   requires a short-TTL confirmation digest covering from, sorted to/cc/bcc,
   subject, reply target, body hash, and attachment names/hashes. Missing or
   mismatched confirmation denies. Failed sends record only a task fact with
   status `failed`.
9. **No desktop automation.** Email is a pure network channel. It never takes
   mouse, keyboard, focus, or the active window, and shares none of the
   desktop-connector machinery used by GUI channels.

## Consequences

- Harnesses address email through the common `list_channels`,
  `list_conversations`, `read_messages`, and `send_message` surface; email
  specifics live under a namespaced request object.
- Provider-specific capabilities that IMAP/SMTP cannot represent honestly are
  marked unsupported rather than approximated.
- Provider retention of mail on their servers is outside emo's promise, as in
  [ADR 0002](0002-no-message-storage.md).
- A future provider API adapter that needs push/webhook notifications would
  require a new ADR because it conflicts with the outbound-only rule.
