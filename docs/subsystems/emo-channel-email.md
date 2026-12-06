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

## Owner-policy-bound preparation and delivery

Email uses the common MCP `send_message` tool. A first call prepares an intent
without contacting SMTP and returns an opaque, short-lived `email:draft:<random>`
handle. The handle is not an approval capability and cannot authorize delivery
outside the owner's per-account recipient policy.

The prepare call supplies the email metadata plus the message body through the
MCP tool. For files, `file_path` must remain inside `EMO_SEND_ROOT`; each
`name:sha256` attachment label must match the selected file's actual name and
bytes. The daemon binds the resolved account and identity, recipients, subject,
thread parent, body digest, and attachment labels/digests to the pending draft.

Delivery uses the returned handle as both `conversation_id` and `email.draft`.
It does not resubmit email fields; the daemon consumes the single-use draft
before sending. The owner-configured recipient allowlist is the authorization
boundary: every To/Cc/Bcc recipient must be explicitly allowlisted. An empty
allowlist fails closed and denies delivery. Text-only sends use this policy
without a per-send human step. Attachment sends additionally require an approval
artifact created only by the daemon after the local owner reviews metadata and
runs `emo email approve --draft <handle>` in an interactive terminal. MCP and
email request JSON have no approval field; the Harness cannot mint, transfer, or
satisfy approval. Harness UI confirmation is not a security boundary enforced by emo.

The owner-only IPC review returns account, From/To/Cc/Bcc, subject, body SHA-256,
sanitized attachment names/content hashes, and expiry, but never body, MIME, or
attachment bytes. Its `Debug` representation is redacted. Approval is bound to
the exact draft, account/identity, recipients, subject, body digest, attachment
labels/hashes, thread parent, expiry, and one delivery attempt. Changed content,
changed recipients, cross-draft approval, expiry, replay, and self-approval fail
closed. An unapproved attachment attempt does not consume the draft; the first
approved delivery attempt consumes it even if submission fails. Every successful
SMTP submission returns a unique daemon-generated `email:sent:<random>`
reference, derived from the generated message identity rather than SMTP status
text.

Drafts are short-lived (default 120 seconds, maximum 300), in-memory, and
single-use. They bind the resolved account and identity, actual recipients,
subject and thread parent, exact body SHA-256, and sanitized attachment names
and SHA-256 hashes. Missing, expired, reused, cross-draft, or mismatched handles
fail closed. Pending intents are cleared on daemon shutdown.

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
- Bcc is denied unless `EMO_EMAIL_ALLOW_BCC=1`; even when enabled, every Bcc
  recipient must be allowlisted and no Bcc header is emitted.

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

- Only explicitly watched folders are scanned; the default is `INBOX`. RFC 3501
  INBOX aliases such as `INBOX`, `inbox`, and `InBoX` are canonicalized to one
  `INBOX` identity at configuration and transport boundaries. Duplicate
  equivalent INBOX aliases and exact duplicate ordinary folder names are rejected.
  Other IMAP folder names remain case-sensitive, so `Archive` and `archive` may
  coexist and retain distinct identities. Sent, Drafts, and Trash are not watched
  unless explicitly configured.
- `UID FETCH` uses `BODY.PEEK[...]` and never sets `\Seen`.
- Production `UID SEARCH` queries at most 256 consecutive UID values at a time,
  bounded by the selected mailbox's high-water mark. Empty windows advance the
  in-memory cursor too. A folder yields after at most 16 windows per cycle, then
  resumes at the next UID. A malformed or oversized response is rejected.
- UIDVALIDITY and UID state is in memory only. When UIDVALIDITY changes, old
  folder/dedupe state is invalidated **before any UID command in the new UID
  space**, then the recent window is rescanned. A UIDVALIDITY change during a
  poll is treated as an error and reconnects rather than reusing stale state.
- Transient connect/authentication/select/poll failures preserve the last
  committed cursor and dedupe state after `SELECT` has proven the UID space. The
  worker reconnects from that cursor, so already delivered mail is not replayed.
  A no-progress response while backlog remains also preserves the prior committed
  state and fails the cycle. The UID 42-delivered/UID 43-failure regression covers
  this reconnect path.
- Cursor and dedupe state are deliberately not persisted. After a process restart
  the channel starts from UID 0 and performs a fresh provider-visible scan;
  delivery is at-least-once across restarts and an earlier message may appear
  again. This avoids persisting bodies or cursor history and is the documented
  restart trade-off.
- IDLE is used when advertised, with each wait bounded to 25 seconds. Polling
  uses `EMO_EMAIL_POLL_MS` (default 30000 ms). Reconnect backoff starts at one
  second, grows exponentially per folder, and is capped at 60 seconds.
- At most four folder workers hold IMAP work permits concurrently. Each folder
  has independent reconnect/backoff, so one silent mailbox cannot starve the
  others. `connected` is true while at least one watched folder has completed a
  successful poll cycle; after three consecutive failures a previously healthy
  folder no longer contributes to connected status. Shutdown signals every
  worker, logs out, and waits briefly for tasks to finish.
- Public `email:msg:<hash>` identity is derived from account + folder +
  UIDVALIDITY + UID, so duplicate RFC `Message-ID` copies in different folders or
  UID slots remain distinct for rings and exact reply resolution. RFC
  `Message-ID` remains thread metadata only. Delivery suppression uses the same
  transport-copy coordinates.
- Each bounded snapshot requires a valid `UIDNEXT`; missing or malformed
  `UIDNEXT` fails the poll closed. There is no unbounded `UID FETCH *` fallback.
- Inbound MIME is parsed in memory: quoted-printable and base64 text bodies are
  decoded, multipart bodies are walked with bounded depth/part counts, and
  attachment disposition/name metadata is retained without extracting bytes.
- Oversize mail (over emo's 1 MiB policy limit) and malformed MIME fail closed.
  Address-list splitting respects quoted display names containing commas and
  rejects an unterminated quoted name rather than inventing recipients. Thread
  derivation uses the first `References` Message-ID when present and otherwise
  falls back to `In-Reply-To`, then the message's own RFC Message-ID. Raw MIME
  must be UTF-8; valid non-UTF-8 8-bit MIME is currently rejected before transfer
  decoding rather than mis-decoded. Supporting that encoding requires a bounded
  byte-oriented MIME parser and is deferred; this is a compatibility limit, not
  a relaxation of the fail-closed boundary.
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
Metadata and thread-target caches are each bounded to 2,048 entries and 4 MiB of
conservatively accounted heap bytes; pending drafts are bounded to 2,048 entries
and 8 MiB. Accounting includes both key copies, hash/order containers, vector
capacity, and string capacity. Eviction is deterministic oldest-first;
replacement refreshes an entry's age, and an individually oversize pending draft
fails closed with `MessageTooLarge`. Metadata and thread targets are not retained
when an individual value exceeds the byte cap. The delivery-dedupe set remains
bounded to 2,048 transport-copy keys.

Subscription events and ring reads share the same metadata-only snapshot captured
when the daemon accepts the message. Its serialized JSON bytes count toward the
ring's existing byte budget and are evicted with the message by ring count,
byte, or TTL eviction; there is no independently retained metadata map. Nothing
email-specific is added to SQLite. Task facts contain only the normal opaque
handles, sender hash, size, kind, timestamps, direction, and status; they never
contain from/to/cc/bcc, subject, thread parent, body, attachments, or
credentials. Error logs contain categories and identifiers, not recipient-list
text, subjects, bodies, or tokens.

## Plugin-v1 integration boundary

Email is intentionally not represented by the item-88 plugin-v1 Harness
packaging descriptors. That manifest has a closed empty configuration schema,
static empty credential/environment lists, only the `harness.plan` capability,
and disabled attachments. It cannot represent dynamic
`EMO_EMAIL_ACCOUNT_<PREFIX>_*` credential names selected at daemon startup,
two-step pending drafts, attachment bytes, or daemon-owned single-use owner
approval. Email stays on the native channel, MCP/CLI, and local IPC approval
path. A future plugin-v1 integration must extend its contract before carrying
email and must not weaken those host behaviors to fit the current descriptor.
ADR 0004 is reserved for the email decision (performance ADRs start at 0005);
plugin work must link to [ADR 0004](../adr/0004-unified-email-channel.md) and take
the next free ADR number rather than reuse or renumber it.

## Configuration

Configuration is environment-only and read by `emo-daemon run`. Documentation
lists names, never credential values. Credentials stay in the daemon process
environment only. Run `emo doctor --offline --channel email` for a
side-effect-free readiness report; it applies the same pure account validation
as daemon startup, rejects empty account selections and non-Unicode watched
folders, and validates email credentials and OAuth client settings for the same
empty/whitespace/non-Unicode failures as startup. It never retains or prints
values and never contacts a provider.

| Variable | Meaning |
| --- | --- |
| `EMO_EMAIL_ACCOUNTS` | Comma-separated internal account ids. Absent, empty, or whitespace-only means the email channel is not registered; a nonblank value with no account ids is invalid. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_IMAP_HOST` | Required IMAP host; implicit TLS port 993. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_SMTP_HOST` | Required SMTP submission host; implicit TLS port 465. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_AUTH_MODE` | Required: `oauth2` or explicit `app_password`. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_CREDENTIAL` | Required OAuth2 access token (or refresh token when refresh is configured) or app-password secret for the selected mode. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_FROM` | Required sending identity for the account. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_DEFAULT_IDENTITY` | Optional `0/1`; default `0`. At most one account may be the explicit default. A single account is implicit regardless. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_WATCH_FOLDERS` | Optional comma-separated folders; default `INBOX`. Case-variant INBOX aliases are accepted and canonicalized to `INBOX`; duplicate equivalent aliases are rejected. Ordinary folder names remain case-sensitive. Non-Unicode values fail startup. |
| `EMO_EMAIL_ACCOUNT_<PREFIX>_EXTERNAL_RECIPIENTS` | Owner-configured, comma-separated recipient allowlist. Every To/Cc/Bcc address must appear in it. Unset or empty denies all sends. |
| `EMO_EMAIL_ALLOW_ATTACHMENTS` | `0/1`; default `0`. File sends also require `EMO_SEND_ROOT`. |
| `EMO_EMAIL_ALLOW_BCC` | `0/1`; default `0`. |
| `EMO_EMAIL_CONFIRM_TTL_SECONDS` | Draft TTL, 1–300 seconds; default 120. The environment variable retains its legacy name. |
| `EMO_EMAIL_POLL_MS` | Polling interval, 250–300000 ms; default 30000. |
| `EMO_EMAIL_IMAP_USERNAME` | Required IMAP login username for OAuth2 or app-password authentication; missing or invalid values fail startup. |
| `EMO_EMAIL_SMTP_USERNAME` | Required SMTP authentication username; missing or invalid values fail startup. |
| `EMO_EMAIL_OAUTH_TOKEN_URL` | Optional HTTPS OAuth2 refresh-token endpoint. When set, account credentials are treated as refresh tokens. Redirects, URL credentials, query strings, and fragments are rejected. |
| `EMO_EMAIL_OAUTH_CLIENT_ID` | Required when the refresh endpoint is set. |
| `EMO_EMAIL_OAUTH_CLIENT_SECRET` | Optional confidential-client secret for the refresh grant. |
| `EMO_EMAIL_OAUTH_SCOPE` | Optional OAuth2 scope sent with the refresh grant. |

`<PREFIX>` is the uppercase account id with non-alphanumeric characters replaced
by underscores. Account ids that sanitize to the same prefix are rejected before
any account environment is read, so two mailboxes can never silently share one
credential or identity. The current account schema has no custom-port variable: the
production transport uses the validated implicit-TLS ports above. OAuth settings
are global daemon-only environment configuration because the production
connectors are shared by all internal accounts; use accounts whose authentication
is compatible with that shared provider configuration. When any account selects
OAuth2, invalid global OAuth settings fail production startup with redacted
errors instead of silently degrading to an unavailable provider. Without
`EMO_EMAIL_OAUTH_TOKEN_URL`, the OAuth2 credential must already be a valid access
token. Refresh responses are bounded; emo-owned form, response accumulator, and
parsed-token buffers wipe on release. This does not guarantee wiping inside
third-party HTTP/TLS, operating system, or provider buffers. Provider error
responses never enter emo errors or logs.

## Residual security and operational risks

These are explicit limits, not claims that the corresponding risks are solved:

- **Same-user raw IPC:** the local IPC capability is a same-user trust boundary.
  A process running as the daemon user that can access the socket and capability
  can invoke authorized daemon commands, including the email approval path.
  Attachment approval therefore protects against the Harness-facing API, not a
  compromised same-user process; OS user isolation remains the outer boundary.
- **Unbounded IPC queues:** the pre-existing daemon IPC response writer and
  subscriber fan-out use unbounded channels. Email does not introduce or remove
  that behavior. A slow or malicious local subscriber can still cause memory
  growth; bounding those queues is separate daemon-wide work.
- **Non-zeroized metadata and response chunks:** message bodies, account
  credentials, emo-owned OAuth form/response accumulators, and parsed tokens use
  wiping buffers, but ordinary Rust metadata strings and third-party HTTP/TLS
  response chunks are not guaranteed to be zeroized. Copies can remain in
  allocator or dependency buffers after release.
- **Per-container MIME part limits:** the 256-part limit applies independently to
  each multipart container, not as one global count across all nested
  containers. Depth, raw-message size, and decoded text limits still bound the
  parser, but the aggregate number of MIME parts can exceed 256.
- **Programmatic endpoint port cross-pairing:** environment configuration pins
  IMAP to 993 and SMTP to 465, but the public `Endpoint` validator accepts either
  port for either transport. A programmatic `EmailConfig` can therefore
  cross-pair those ports and pass validation. Production environment startup is
  not affected; protocol-specific endpoint types or validation remain future
  hardening work.
- **Text-only send approval:** text-only external sends rely on the owner's
  prior per-account recipient allowlist and do not require a fresh per-send human
  approval. Attachment sends add the daemon-owned approval step, but this does
  not turn text-only delivery into a per-send confirmation flow.

## Tests and unverified deployment items

All automated tests require neither provider credentials nor external network.
In-memory mocks cover one-channel multi-account identity, fail-closed resolution,
draft binding/replay denial, owner allowlist enforcement, reply derivation,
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
