# ADR 0019: Offline email provider discovery contracts

- Status: Accepted
- Date: 2026-12-05

## Context

Email onboarding currently needs hand-written IMAP/SMTP settings. A future
"one-click" flow needs reviewed provider capabilities and a safe ordering of
discovery sources. The unified email channel (PR #8) is not merged into this
branch, and this slice must not depend on or claim its interfaces, OAuth
flows, or send semantics.

Remote discovery can expose the address or domain, be spoofed, and return
attacker-controlled endpoints. Credentials and tokens must never enter remote
discovery, CLI arguments, IPC, task facts, or logs.

## Decision

1. Keep registry, discovery, and preflight contracts in a new `emo-email-onboarding`
   crate with no network or credential-store implementation. It adds no
   user-visible channel; providers and accounts remain internal details of the
   single `email` channel.
2. Store provider profiles as versioned, non-secret, compiled-in data with
   source references and a level that never claims live account verification.
   Personal QQ/163 and their enterprise variants, including NetEase Enterprise
   and Tencent Exmail, stay separate profiles. Uncertain or secondary sources
   are explicitly labeled and require user confirmation. Potential endpoint
   capabilities are separate from implementation flags; no transport or probe
   executor is claimed by registry metadata.
3. Implement `discover_email` as a pure local function. Its address type masks
   the local part in `Debug`, `Display`, and serialization; malformed addresses
   fail without echoing the input.
4. Represent Exchange Autodiscover, provider autoconfig, DNS SRV, and ISPDB as
   disabled, TLS-required, domain-only, no-redirect policies. They are
   placeholders, not network clients, and cannot update a profile.
5. Define a `PreflightReport` with `NotAttempted`/`Failed` fail-closed defaults
   and a `ReadOnlyGuarantee` forbidding body fetch, `\Seen` mutation, and SMTP
   envelope commands. A future adapter takes credentials only through the
   existing `SecretBytes` daemon boundary; no OAuth or Keychain writer is added.
6. Provide `emo email discover <address>` as an offline CLI that never starts a
   daemon, uses no network, writes nothing to `EMO_HOME`, and prints only masked
   addresses. Accept `-` or an omitted positional address for stdin input to
   avoid argv exposure; direct positional input remains a documented residual
   privacy risk. Human output explicitly states that results are static registry
   hints, not live verified, and require user confirmation.
7. Do not convert provider profiles directly into transport configuration.
   Expose a fail-closed compatibility contract for the reviewed pre-integration
   transport model. `AuthorizationCode`, StartTLS on 587, port 994, and Proton
   Bridge local endpoints/TLS are unsupported until a later integration change
   implements explicit mappings and tests.

## Consequences

Users get local static provider hints immediately. True automatic discovery,
one-click OAuth, Keychain storage, transport mapping, and live read-only probes
need separate reviewed slices with real TLS/schema/redirect validation. Tests
are synthetic, network-free, and credential-free; they do not prove any provider
account works. Unsupported transport combinations fail closed rather than being
silently coerced into the current endpoint/auth model.
