# emo-channel-email

The unified **email** channel: exactly one user-visible channel id `email`,
display name “邮件”. Gmail, Outlook, personal mail, enterprise mail, IMAP,
SMTP, and provider APIs are internal account/transport details, never separate
top-level channels; strings like `email:personal` are not user-visible channel
instances. See [ADR 0004](../adr/0004-unified-email-channel.md).

The first version is a pure network channel: IMAP inbound, SMTP submission
outbound, TLS mandatory. It never touches desktop automation — no mouse,
keyboard, focus, or active-window interaction — and uses none of the
desktop-connector machinery of GUI channels.

## Transport seams

`ImapSession`/`SmtpSession` traits plus `ImapConnector`/`SmtpConnector`
factories define the protocol surface. The first version ships in-memory mock
implementations only; all tests are credential-free and network-free. A
concrete TLS adapter is added behind the same traits and must:

- use implicit TLS (IMAP 993, submission 465) with certificate and hostname
  validation; STARTTLS may be accepted only after successful negotiation, and
  there is no cleartext fallback;
- prefer OAuth2 (OAUTHBEARER/XOAUTH2); support app passwords only when the
  owner explicitly configures `auth_mode = app_password`; never support an
  account's primary password (basic auth).

## Inbound

- IMAP IDLE (when advertised, restarted before the 29-minute server-terminate
  bound) with a bounded polling fallback (default 30 s, configurable
  `EMO_EMAIL_POLL_MS`, jittered exponential backoff capped at 60 s on failure).
- Only explicitly watched folders are scanned; the default is `INBOX`. Sent,
  Drafts, Trash are never auto-watched.
- `UID FETCH` with `BODY.PEEK[...]`; `\Seen` is never set. UIDVALIDITY/UID
  state is in-memory only; a UIDVALIDITY change discards old state and rescans
  the recent window.
- Dedupe: normalized RFC `Message-ID` is the stable message identity; the
  delivery key is account + folder + UIDVALIDITY + UID. Repeat suppression
  logs use the `Seen N×` convention with identifiers only.
- Oversize (over emo's 1 MiB policy limit) and malformed MIME fail closed.
- Bodies live only in `SecretBytes` inside the bounded ring. Attachments
  become sanitized `AttachmentRef` names; no bytes are downloaded. `can_download`
  is false in the first version.
- No auto actions: no auto-reply, auto-forward, auto-archive, auto-mark-as-read,
  or label changes.

## Outbound

- SMTP submission with envelope and RFC 5322 headers built from the request.
- Reply uses the in-memory thread reference and parent `Message-ID` to set
  `In-Reply-To`/`References`. The original body is never quoted automatically.
- Reply-all, forward, and `bcc` are denied in the first version (`bcc` may be
  explicitly enabled by owner policy and then still needs confirmation).
- Attachments are disabled unless `EMO_EMAIL_ALLOW_ATTACHMENTS=1` and a send
  root are set; `send_file` reads only inside the root and rejects symlink
  escapes, and the confirmation must enumerate names and hashes.
- **Fail-closed identity**: with one configured account it is implicit; with
  several, a send without an explicit `from` identity is denied, as is a
  mismatched identity. Internal account ids are never accepted as selectors.
- **External confirmation**: every send is treated as external; it requires a
  short-TTL digest token (default 120 s, max 300 s) covering from, sorted
  to/cc/bcc, subject, body hash, and attachment names/hashes. Missing,
  expired, or mismatched confirmation denies.
- Failed sends record only a task fact with status `failed`; the error path
  logs an error category, never body, token, or recipient-list text.

## Metadata

`Envelope.source` is `email`. Conversation and message ids are opaque
(`email:conv:<hash>`, `email:msg:<hash>`). `MessageView.email` carries
metadata only: account id, folder, UIDVALIDITY/UID, RFC Message-ID, thread id,
from/to/cc/reply-to header addresses, subject, has-attachments, sanitized
attachment names, and an optional identity hint. It never carries body text,
HTML, MIME bytes, snippets, attachment bytes, raw provider JSON, credentials,
or tokens. Every metadata string is untrusted data.

## Configuration

Configuration is environment-only, read by `emo-daemon run`; docs list names,
never values:

- `EMO_EMAIL_ACCOUNTS`: comma-separated internal account ids (e.g.
  `acct_personal,acct_work`). Absent or empty means the channel is
  unregistered.
- Per account `<PREFIX>` (uppercase account id):
  `EMO_EMAIL_ACCOUNT_<PREFIX>_IMAP_HOST`,
  `EMO_EMAIL_ACCOUNT_<PREFIX>_SMTP_HOST`,
  `EMO_EMAIL_ACCOUNT_<PREFIX>_AUTH_MODE` (`oauth2` or `app_password`),
  `EMO_EMAIL_ACCOUNT_<PREFIX>_CREDENTIAL` (token or app-password secret),
  `EMO_EMAIL_ACCOUNT_<PREFIX>_FROM` (sending identity), optional
  `EMO_EMAIL_ACCOUNT_<PREFIX>_WATCH_FOLDERS` (default `INBOX`), optional
  `EMO_EMAIL_ACCOUNT_<PREFIX>_EXTERNAL_RECIPIENTS`.
- `EMO_EMAIL_ALLOW_ATTACHMENTS` (`0/1`, default `0`),
  `EMO_EMAIL_ALLOW_BCC` (default `0`),
  `EMO_EMAIL_CONFIRM_TTL_SECONDS` (1–300, default 120),
  `EMO_EMAIL_POLL_MS` (250–300000, default 30000).

Credentials stay in the daemon's environment only; they are never written to
Harness configs, logs, test fixtures, or the repository.

## Tests

All tests use mocks; no credential or network is required:

- unit tests for endpoint/TLS policy, single- and multi-account channel
  identity, fail-closed identity, oversize/malformed handling, confirmation
  digest binding, bcc/attachment defaults, name sanitization, and mock
  transport flow (`crates/emo-channel-email/src/tests.rs`);
- a canary that pushes a unique string through inbound parse, ring, and
  outbound send, then scans `EMO_HOME`, SQLite, token, and captured logs to
  prove nothing persisted (`crates/emo-testkit/tests/email_canary.rs`);
- multi-account isolation tests asserting one channel and per-identity sends
  (`crates/emo-testkit/tests/email_multi_account.rs`);
- store architecture and docs index gates continue to pass unchanged.

## Unverified

No real mailbox was used: IDLE expiry behavior, provider-specific SASL
support, OAuth refresh flows, and Sent-folder side effects need confirmation
with owner credentials before live deployment.
