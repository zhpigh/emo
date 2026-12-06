# emo-channel-bilibili

Fail-closed review of official Bilibili surfaces. This crate is deliberately not
registered with `emo-daemon` and does not implement a live `Channel`, network
transport, callback listener, or credential parser. Its capability model remains
all false until an owner-approved and implemented messaging path exists.

## Current capability state

| Capability | State | Why |
| --- | --- | --- |
| Receive messages | **Blocked** | Main Open Platform has no documented chat/DM receive API; the documented webhook events are authorization and video lifecycle events. Live Open Platform danmaku is a separate, owner-gated integration, not enabled here. |
| Send text | **Blocked** | No official main Open Platform private-message or danmaku send endpoint was found. |
| Send files / download | **Off** | No supported emo message capability or approved attachment path. |
| Public webhook ingress | **Blocked** | Main Open Platform callbacks require a public HTTPS URL; owner has paused public ingress and all cloud relays. |
| Local-only receive | **Unavailable** | No official local callback or bounded polling path for user messages was found. |

The model in `crates/emo-channel-bilibili` captures this baseline as all-false
capabilities, `InboundPath::None`, and four explicit blockers: no verified
official messaging API, paused public ingress, an unapproved separate Live Open
Platform integration, and no implemented adapter. It is readiness metadata only:
no configuration, OAuth scope, app credential, or owner flag can make it report
a connected messaging channel. It is not included in the implemented-channel
onboarding registry.

## Official surfaces reviewed

### Main Open Platform

The public Open Platform exposes OAuth authorization-code and refresh-token
flows, account/user information, creator submission management, and data APIs.
The documented scopes found include `USER_INFO`, `ATC_DATA`, and `ATC_BASE`;
these are not message scopes. Its official signed API requests use HMAC-SHA256
and headers including `x-bili-accesskeyid`, `x-bili-timestamp`,
`x-bili-signature-nonce`, `x-bili-signature-version`, `x-bili-content-md5`, and
`Authorization`. A video-list API documents `ps` from 1 through 50 and `pn`
starting at 1, but this is creator-content pagination, not message polling.

The official API catalog reviewed lists user/account, video submission, and
data-statistics endpoints. It contains no documented private-message, chat,
comment-send, or danmaku-send endpoint. No general numerical QPS limit was
verified; errors include invalid token, missing app/user permission, and
frequency limiting. Do not infer message access from generic OAuth grants or
creator-management scopes.

### Main Open Platform webhooks

The public HTTPS callback is configured at an owner-provided URL. The
`verify_webhooks` challenge is not a message. The documented event set includes
`authorize`, `deauthorize`, `video_open`, and `video_fail`; no user-message or
live-danmaku event was found. The callback documentation includes a 5-second
timeout, up to three retries, and a signature header, but the exact signature
formula was not implemented because this production ingress path is blocked and
this event set does not supply messages in any case.

### Separate Live Open Platform

The official Live Open Platform documents an outbound WSS long connection and
live-room danmaku receive events. It is a distinct program with separate
approval, app/project identifiers, Access Key ID/Secret, and anchor identity
code; it is not the main Open Platform OAuth application. Its app lifecycle
(start/heartbeat/end), WSS authentication, packet framing, heartbeat, and
compressed packet handling require a dedicated protocol implementation and
owner-provided approval. It is therefore a candidate for a separate future
receive-only slice, not an enabled capability in this crate. It does not provide
a documented private-message receive path or danmaku-send endpoint. The
commonly cited cookie/CSRF web-im send route is not an approved substitute and
must not be used.

## Credential and privacy policy

No Bilibili credential is read by this crate. If a later approved adapter is
built, app identifiers and secrets, Access Key ID/Secret, OAuth access/refresh
tokens, and account/anchor identifiers must remain outside the repository and
be supplied via environment-variable names only. Values must be zeroized where
practical and never included in diagnostics, logs, fixtures, or artifacts.

No message body is persisted or logged. This slice creates no message events,
requests no scopes, makes no live API calls, and adds no telemetry. Attachments,
auto-replies, forwarding, bulk send, personal-account automation, scraping, and
unofficial protocols are out of scope.

## Minimum owner approval before implementation

1. For Live Open Platform receive: owner confirms the separate live-program
   application and intended anchor/account are approved for emo use; provides
   documented credential-variable names and approved event scope; and accepts a
   bounded, outbound-only WSS receiver. No credential values belong in a PR.
2. Agree whether danmaku should be treated as a message channel and define
   filtering, target identity, retention-in-memory, and operator consent rules.
3. Keep public HTTPS webhooks blocked unless the owner separately changes the
   no-public-ingress/no-cloud-relay decision.
4. Do not implement sending without an official supported endpoint, verified
   scope, legal recipient relationship, platform limits, and explicit send
   authorization. No undocumented or cookie-authenticated endpoints.
5. Implement the protocol only with hermetic fixtures, bounded frames/queues,
   cancellation and reconnect behavior, redacted diagnostics, and no message
   content in persistent storage or test artifacts.

## Sources and evidence labels

**官方文档已确认** means an official Bilibili page or official-hosted Open Platform
catalog page exposed the stated contract during this review. **需登录控制台核验**
means app approval, scopes, account eligibility, limits, or current entitlements
remain owner-side. **未验证** means the accessible official material did not
establish the fact; it is not an implementation assumption.

- [Bilibili Open Platform documentation](https://open.bilibili.com/doc/) — OAuth, scopes, signed creator APIs, and webhook documentation.
- [Official-hosted API catalog: video submission list](https://bilibili.apifox.cn/api-23727647) — `ps`/`pn` pagination contract; not a chat API.
- [Official-hosted API catalog](https://bilibili.apifox.cn/doc-895925) — catalog categories and listed user, submission, and statistics endpoints.
- [Bilibili Live Open Platform documentation](https://open-live.bilibili.com/document/849b924b-b421-8586-3e5e-765a72ec3840) — separate live long-connection protocol; exact account entitlement and event approval **需登录控制台核验**.
- [Live Open Platform authentication/lifecycle guide](https://open-live.bilibili.com/document/657d8e34-f926-a133-16c0-300c1afc6e6b) — separate app lifecycle and auth facts.

No live Bilibili account, credential, or network request was used. This page
records an implementation blocker, not completion of item 37.
