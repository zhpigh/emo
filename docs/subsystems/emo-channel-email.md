# emo-channel-email

The unified **email** channel has exactly one user-visible channel id, `email`,
and display name “邮件”. Gmail, Outlook, personal mail, enterprise mail, IMAP,
SMTP, and provider APIs are internal account/transport details, never separate
top-level channels. Strings such as `email:personal` are not channel instances.
See [ADR 0004](../adr/0004-unified-email-channel.md).

Email is a pure network channel. It never uses mouse, keyboard, focus, active
windows, or any GUI-channel desktop-connector machinery.

## Production transports and authentication

`EmailChannel::new` constructs real IMAP and SMTP connectors backed by rustls
TLS. Production connections use implicit TLS with certificate and hostname
validation: IMAP on port 993 and SMTP submission on port 465. There is no
cleartext fallback and no primary-password/basic-auth mode.

The `ImapSession`/`SmtpSession` traits and `ImapConnector`/`SmtpConnector`
factories remain transport seams. In-memory mocks are used only by tests; they
are not the production transport. OAuth2 (`OAUTHBEARER`/`XOAUTH2`) is preferred.
An owner-provisioned app password is accepted only when the account explicitly
selects `auth_mode = app_password`.

OAuth access-token refresh is a transport concern, not channel policy. Any
refresh credentials, token endpoint, or provider-specific options belong in the
daemon's environment configuration behind that boundary; they must never enter
Harness configuration, task facts, logs, or mail metadata.

## Sending is a two-step reviewed operation

Email uses the common MCP `send_message` tool. A first call **prepares** an
intent and does not submit mail. The daemon returns an `EmailPreparation`:

```json
{
  "conversation_id": "email:draft:<random>",
  "confirmation": "email:approval:<random>"
}
```

The handles are opaque and server-owned. `<random>` is a cryptographically
random value, not an encoding of the mail fields.

### 1. Prepare

Call `send_message` with `channel = "email"`, either `text` or `file_path`, and
an `email` object. The `conversation_id` argument is required by the shared MCP
schema but is not a mail destination at this stage.

```json
{
  "channel": "email",
  "conversation_id": "email:prepare",
  "text": "Review this message before sending.",
  "email": {
    "from": "sender@example.invalid",
    "to": ["recipient@example.invalid"],
    "cc": [],
    "bcc": [],
    "subject": "Example subject",
    "thread": null,
    "attachments": []
  }
}
```

For a file, provide `file_path` instead of `text`. The path must remain inside
`EMO_SEND_ROOT`. If `email.attachments` is supplied, each `name:sha256` label
must match the actual file name and bytes selected by `file_path`; a caller
cannot substitute an unbound label.

### 2. Review and deliver

After reviewing the prepared intent, call `send_message` again with the
**identical** `text` or `file_path`, the returned draft as both
`conversation_id` and `email.draft`, and the returned approval as
`email.confirm`. Do not resend the original mail fields.

```json
{
  "channel": "email",
  "conversation_id": "email:draft:<returned-random>",
  "text": "Review this message before sending.",
  "email": {
    "draft": "email:draft:<returned-random>",
    "confirm": "email:approval:<returned-random>"
  }
}
```

SMTP submission occurs only on this second call. Preparation validates and
binds the intent; it neither contacts SMTP nor records a sent task fact.

### Approval guarantees

Every external recipient requires approval. In practice every email send has a
recipient and therefore requires approval. When
`EMO_EMAIL_ACCOUNT_<PREFIX>_EXTERNAL_RECIPIENTS` is nonempty, every actual
To/Cc/Bcc address must appear in that allowlist; when it is empty, there is no
recipient allowlist. A recipient allowlist or matching email domain never waives
approval. Email's random draft handles are not pre-listable in
`EMO_ALLOWED_CONVERSATIONS`; email delivery therefore uses the channel allowlist,
the bound per-account recipient allowlist, and approval instead.

The approval is random, server-owned, short-lived (default 120 seconds, maximum
300), and single-use. It is consumed before any SMTP network operation; even a
failed or mismatched delivery attempt requires a fresh preparation and review.
It is bound to all of the following:

- the resolved internal account and sending identity;
- the actual resolved To/Cc/Bcc recipients, including reply-derived recipients;
- the subject and thread parent;
- a SHA-256 hash of the exact body or file bytes;
- the actual sanitized attachment name or names and their SHA-256 hashes.

An approval cannot be computed or minted from request content. Missing,
expired, reused, cross-draft, or mismatched handles fail closed. Pending intents
and approvals exist only in daemon memory and are cleared on shutdown.

## Identity and replies

- With one configured account, `from` may be omitted. With multiple accounts,
  it may be omitted only when exactly one explicit default identity exists.
  With multiple accounts and no default, `from` is required. Unknown,
  mismatched, or duplicate/ambiguous identities fail closed; internal account
  ids are not public selectors.
- `email.thread` accepts an opaque inbound conversation reference for the latest
  retained target, or an `email:msg:<hash>` reference to bind the reply to that
  exact message's parent and recipients. The daemon uses the in-memory target to
  set `In-Reply-To` and `References`; it never accepts a raw RFC `Message-ID`
  from the caller as the reply target.
- When `To` is omitted for a reply, recipients are derived from `Reply-To` when
  present, otherwise from `From`, excluding the sending identity. Original `To`
  and `Cc` are never used as implicit reply destinations. An empty result fails
  closed and requires an explicit `To`.
- There is no reply-all. Explicit `To` and `Cc` are preserved; implicit replies
  do not copy the original Cc list.
- Bcc is denied unless `EMO_EMAIL_ALLOW_BCC=1`, and enabling it never removes
  approval.

## Attachments and file handling

Attachments are disabled unless both `EMO_EMAIL_ALLOW_ATTACHMENTS=1` and
`EMO_SEND_ROOT` are set. File sending reads only a canonical path inside the
send root and rejects symlink escapes.

A file's raw bytes, including non-UTF-8 binary data, travel in memory and are
base64-encoded into a MIME attachment for SMTP. emo never decodes an attachment
onto disk, creates an extraction directory, or logs its bytes. Inbound attachment
downloads are unsupported; inbound attachment references contain sanitized
metadata only.

## Inbound IMAP

- Only explicitly watched folders are scanned; the default is `INBOX`. Sent,
  Drafts, and Trash are not watched unless explicitly configured.
- `UID FETCH` uses `BODY.PEEK[...]` and never sets `\Seen`.
- UIDVALIDITY and UID state is in memory only. When UIDVALIDITY changes, old
  folder/dedupe state is invalidated **before any UID command in the new UID
  space**, then the recent window is rescanned. A UIDVALIDITY change during a
  poll is treated as an error and reconnects rather than reusing stale state.
- IDLE is used when advertised, with each wait bounded to 25 seconds. Polling
  uses `EMO_EMAIL_POLL_MS` (default 30000 ms). Reconnect backoff starts at one
  second, grows exponentially per folder, and is capped at 60 seconds.
- At most four folder workers hold IMAP work permits concurrently. Each folder
  has independent reconnect/backoff, so one silent mailbox cannot starve the
  others. Shutdown signals every worker, logs out, and waits briefly for tasks
  to finish.
- A normalized RFC `Message-ID`, when present, determines message identity;
  otherwise account/folder/UIDVALIDITY/UID is used. Delivery suppression uses
  account + folder + UIDVALIDITY + UID.
- Inbound MIME is parsed in memory: quoted-printable and base64 text bodies are
  decoded, multipart bodies are walked with bounded depth/part counts, and
  attachment disposition/name metadata is retained without extracting bytes.
- Oversize mail (over emo's 1 MiB policy limit) and malformed MIME fail closed.
- There are no auto-replies, auto-forwards, auto-archives, auto-mark-as-read, or
  label changes.

## Metadata, retention, and task facts

`Envelope.source` is `email`. Inbound conversation and message ids are opaque
(`email:conv:<hash>` and `email:msg:<hash>`); draft ids are random
`email:draft:<random>` handles. They cannot be reversed into addresses,
subjects, provider message ids, or other mail fields.

`MessageView.email` is a metadata-only view containing the account id, folder,
UIDVALIDITY/UID, RFC Message-ID, thread id, header addresses, subject,
has-attachments flag, sanitized attachment names, and optional identity hint.
It never contains body text, HTML, MIME bytes, snippets, attachment bytes, raw
provider JSON, credentials, or tokens. Every metadata string is untrusted data.

Bodies and MIME bytes remain in `SecretBytes` and the bounded in-memory ring.
The metadata, thread-target, and delivery-dedupe caches are each bounded to 2048
entries. Nothing email-specific is added to SQLite. Task facts contain only the
normal opaque handles, sender hash, size, kind, timestamps, direction, and
status; they never contain from/to/cc/bcc, subject, thread parent, body,
attachments, or approval handles. Error logs contain categories and identifiers,
not recipient-list text, subjects, bodies, or tokens.

## Configuration

Configuration is environment-only and read by `emo-daemon run`. Documentation
lists names, never credential values. Credentials stay in the daemon process
environment only.

| Variable | Meaning |
| --- | --- |
| `EMO_EMAIL_ACCOUNTS` | Comma-separated internal account ids. Absent or empty means the email channel is not registered. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_IMAP_HOST` | Required IMAP host; implicit TLS port 993. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_SMTP_HOST` | Required SMTP submission host; implicit TLS port 465. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_AUTH_MODE` | Required: `oauth2` or explicit `app_password`. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_CREDENTIAL` | Required OAuth2 access token (or refresh token when refresh is configured) or app-password secret for the selected mode. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_FROM` | Required sending identity for the account. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_DEFAULT_IDENTITY` | Optional `0/1`; default `0`. At most one account may be the explicit default. A single account is implicit regardless. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_WATCH_FOLDERS` | Optional comma-separated folders; default `INBOX`. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_EXTERNAL_RECIPIENTS` | Optional comma-separated recipient allowlist. When nonempty, every To/Cc/Bcc address must appear in it; empty means no allowlist. It never waives approval. |
| `EMO_EMAIL_ALLOW_ATTACHMENTS` | `0/1`; default `0`. File sends also require `EMO_SEND_ROOT`. |
| `EMO_EMAIL_ALLOW_BCC` | `0/1`; default `0`. |
| `EMO_EMAIL_CONFIRM_TTL_SECONDS` | Approval TTL, 1–300 seconds; default 120. |
| `EMO_EMAIL_POLL_MS` | Polling interval, 250–300000 ms; default 30000. |
| `EMO_EMAIL_IMAP_USERNAME` | Required IMAP login username for OAuth2 or app-password authentication. |
| `EMO_EMAIL_SMTP_USERNAME` | Required SMTP authentication username. |
| `EMO_EMAIL_OAUTH_TOKEN_URL` | Optional HTTPS OAuth2 refresh-token endpoint. When set, account credentials are treated as refresh tokens. Redirects, URL credentials, query strings, and fragments are rejected. |
| `EMO_EMAIL_OAUTH_CLIENT_ID` | Required when the refresh endpoint is set. |
| `EMO_EMAIL_OAUTH_CLIENT_SECRET` | Optional confidential-client secret for the refresh grant. |
| `EMO_EMAIL_OAUTH_SCOPE` | Optional OAuth2 scope sent with the refresh grant. |

`<PREFIX>` is the uppercase account id with non-alphanumeric characters replaced
by underscores. The current account schema has no custom-port variable: the
production transport uses the validated implicit-TLS ports above. OAuth settings
are global daemon-only environment configuration because the production
connectors are shared by all internal accounts; use accounts whose authentication
is compatible with that shared provider configuration. Without
`EMO_EMAIL_OAUTH_TOKEN_URL`, the OAuth2 credential must already be a valid access
token. Refresh responses are bounded, token-bearing buffers are zeroized, and
provider errors never enter emo errors or logs.

## Tests and unverified deployment items

All automated tests require neither provider credentials nor external network.
In-memory mocks cover one-channel multi-account identity, fail-closed resolution,
preparation/approval binding, single-use approval, reply derivation,
Bcc/attachment defaults, binary MIME encoding, oversize/malformed envelopes,
UIDVALIDITY invalidation, bounded scheduling, reconnect/backoff, and end-to-end
flow. Loopback TLS tests exercise the real rustls IMAP/SMTP connectors, including
certificate-chain/hostname rejection and IDLE cancellation. The email canary
checks that unique mail content does not reach `EMO_HOME`, SQLite, token files,
or captured logs. Store architecture and docs-index/link gates also apply.

**No live provider credentials or live-provider integration test was available.**
Provider-specific SASL/OAuth refresh behavior, IDLE termination, Sent-folder side
effects, and deployment-specific provider limits remain unverified and must be
checked with owner-supplied credentials before live deployment.
