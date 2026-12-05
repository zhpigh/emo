# emo-email-onboarding

Offline capability registry and discovery contracts for email setup. This
crate is intentionally separate from the transport: it defines the single
`email` channel's future account metadata, never a new channel id.

## What exists in this slice

- A versioned, reviewed, non-secret `ProviderProfile` registry covering Gmail,
  Microsoft 365/Outlook.com, iCloud, 163, NetEase Enterprise, QQ, Tencent
  Exmail, Yahoo, Zoho, Fastmail, Proton Bridge, and generic IMAP/SMTP. Chinese
  personal and enterprise mailboxes are separate profiles.
- A pure `discover_email(address)` and `provider_for_domain(domain)` that only
  consult the built-in registry. No DNS, HTTP, IMAP, SMTP, OAuth, Keychain,
  filesystem, or daemon access exists in this crate.
- Fail-closed `RemoteDiscoveryPolicy` placeholders for Exchange Autodiscover,
  provider autoconfig, DNS SRV, and Mozilla ISPDB. Every policy is disabled,
  requires TLS (HTTPS for HTTP sources), queries only the domain, and forbids
  redirects. They are planning data, not network clients.
- A typed `PreflightReport` and `ReadOnlyGuarantee` for a future explicit
  read-only connectivity check. The default is `NotAttempted`/`Failed` with
  no body fetch, no `\Seen` mutation, no SMTP `MAIL FROM`/`RCPT TO`/`DATA`.
- A `SecretBytes`-shaped credential argument on `ReadOnlyPreflightAdapter`.
  Discovery itself never receives a credential. No credential store, Keychain
  writer, OAuth flow, token refresh, or real account login is implemented.

## CLI

`emo email discover <address> [--json]` prints local registry results only.
It masks the address in both human and JSON output, never starts a daemon,
makes no network request, and does not write to `EMO_HOME`. Unknown domains
fall back to the generic IMAP/SMTP profile and always require confirmation.

## Boundaries

- No sending, OAuth code exchange, token persistence, account registration,
  message body, MIME, or IDLE work lives here.
- Providers and accounts remain internal details of the single `email` channel
  (`email` / 邮件). This crate adds no channel selector.
- No remote discovery response can update a profile; remote steps are disabled
  until a separate, reviewed slice implements TLS/schema/redirect validation.
- `PrimaryPassword` profiles are display-only and can never be enabled.

## CLI output privacy

`EmailAddress` deliberately masks the local part in `Debug`, `Display`, and
serialized forms; the full normalized address is only exposed through
`EmailAddress::as_str()` for in-process consumers, which must not log it.

## Status

Registry entries describe static, published settings and source references.
They are **not** live account verification. No real provider account,
password, authorization code, OAuth token, or enterprise tenant was used.
The separate, still-unmerged channel work owns transport and send semantics;
this slice does not change or claim those interfaces.

## Owner-supplied requirements

Real provider login, OAuth PKCE, Keychain broker wiring, HTTPS autodiscover,
DNS SRV, ISPDB, and a live read-only IMAP/SMTP probe remain owner-supplied
manual steps for a later slice. This crate's tests are synthetic and
network-free.
