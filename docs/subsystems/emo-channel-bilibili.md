# emo-channel-bilibili

Fail-closed review of official Bilibili surfaces. This crate is deliberately not
registered with `emo-daemon` and does not implement a live `Channel`, network
transport, callback listener, or credential parser. Official documentation
describes messaging-adjacent capabilities, but every capability remains false
until the relevant permission, business eligibility, delivery contract, and
owner approval are verified and implemented.

## Current capability state

| Capability | State | Why |
| --- | --- | --- |
| Receive shop customer-service messages | **Blocked** | The `SHOP_BA_CHAT` surface includes a `SEND_MSG` receive event, but its official event contract, subscription/delivery path, scope, account authorization, and emo integration are not complete. |
| Send shop customer-service messages | **Blocked** | `SHOP_BA_CHAT` documents a permission-gated customer-service send surface; app review, scope approval, business/user authorization, recipient policy, limits, and explicit send approval are outstanding. |
| Receive live-room danmaku (`OPEN_LIVEROOM_DM`) | **Blocked** | Official-hosted CMD documentation confirms the event; its developer program, app entitlement, target-room scope, connection contract, and owner approval remain unverified. |
| Send live danmaku | **Blocked** | A restricted `发送弹幕` surface exists; public eligibility, exact API contract, scope, limits, and owner-approved send policy are not established for emo. |
| Send files / download | **Off** | No emo attachment capability is implemented or approved. Customer-service message types do not by themselves authorize attachments. |
| Public webhook ingress | **Blocked** | Main-platform authorization/video webhooks require public HTTPS ingress, which is paused; the reviewed event list is not a chat feed. |
| Separate Live Open Platform WSS | **Blocked** | An official outbound receive path exists under a separate app/program, approval, credentials, and protocol; it is not enabled or interchangeable with main-platform surfaces. |
| Local-only receive | **Unavailable** | No emo integration has established an approved local-only callback or bounded polling path for these events. |

The model in `crates/emo-channel-bilibili` captures this baseline as all-false
capabilities, `InboundPath::None`, and explicit blockers. It records six distinct
surfaces: `ShopBaChatSend`, `ShopBaChatSendMsgReceive`,
`OfficialHostLiveroomDmReceive`, `RestrictedDanmakuSend`,
`MainPlatformNonMessageWebhook`, and `SeparateLivePlatformWssReceive`.
`OfficialSurface::enabled_for_emo()` is false for every surface.

This is readiness metadata only: documentation of a scope/event is not proof of
app approval, account entitlement, delivery, or an implemented adapter. No
configuration, OAuth scope, credential, or owner flag alone can make it report a
connected messaging channel. It is not included in the implemented-channel
onboarding registry.

## Official surfaces reviewed

### Shop customer service (`SHOP_BA_CHAT`)

The official Open Platform includes a business-account customer-service category.
The review identifies `SHOP_BA_CHAT` as the permission gate and `SEND_MSG` as a
customer-service inbound event label based on the task's reviewed reference. The
accessible official catalog did not independently confirm that event identifier
or its delivery contract. Secondary documentation separately lists a send endpoint
whose path ends in `/send_msg`; that path fragment does not establish that the
send API identifier is `SEND_MSG` or that its contract matches the inbound event.

The accessible official catalog used here did not expose the full customer-service
request/event body. Secondary documentation records a send endpoint of
`POST /arcopen/fn/market/customer/conversation/send_msg`, with `user_open_id`,
`conversation_id`, `msg_type`, and response `msg_key`. Those details are recorded
as a contract lead, not as a verified official request schema. Before implementation,
the official console/docs must establish the exact send and receive contracts,
scope, eligible business account, user authorization, recipient relationship,
active-message restrictions, subscription/delivery path, and rate limits.

This is not a general personal-account DM capability. Generic OAuth scopes and
creator/account APIs do not grant it.

### Official-hosted live-room danmaku (`OPEN_LIVEROOM_DM`)

The official-hosted [CMD documentation](https://bilibili.apifox.cn/doc-7499813)
states that `OPEN_LIVEROOM_DM` triggers when someone sends danmaku in the live
room. The event carries sender, message, room, timestamp, and related metadata.
This is an official receive event, not a send API.

The accessible event page does not identify the applicable developer program.
App approval, event permission, target-room scope, authentication/connection
method, and quota require verification and owner approval. Do not infer that this
event belongs to either the main-platform program or the separate Live Open
Platform, or assume it shares the latter's credentials/protocol.

The restricted `发送弹幕` surface is a separate send capability. No public,
verified send contract and entitlement has been established here. The
cookie/CSRF web-im route is not an approved substitute and must not be used.

### Main-platform non-message webhooks

The official-hosted event list documents `verify_webhooks`, `authorize`,
`deauthorize`, `video_open`, and `video_fail`. These are not user messages. The
public HTTPS callback has a 5-second timeout, up to three retries, and a signature
header. No signature parser or listener is implemented because production public
ingress is paused and the reviewed events do not provide the messaging surfaces
above.

### Separate Live Open Platform WSS

The [Live Open Platform](https://open-live.bilibili.com/document/849b924b-b421-8586-3e5e-765a72ec3840)
documents an outbound WSS long connection and live-room danmaku receive events.
It is a distinct program with separate approval, app/project identifiers, Access
Key ID/Secret, and anchor identity code. App start/heartbeat/end, authentication,
packet framing, heartbeat, and compressed packet handling require a dedicated
protocol implementation and owner-provided approval. It is a candidate for a
separate future receive-only slice, not an enabled capability in this crate and
not a substitute for main-platform customer-service messaging.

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

1. For shop customer service, verify the official `SHOP_BA_CHAT` send and
   `SEND_MSG` receive contracts; obtain app/scope approval and business/user
   authorization; define recipient relationships, active-message rules, limits,
   and the approved event delivery path. No credential values belong in a PR.
2. For `OPEN_LIVEROOM_DM`, verify the applicable app/program, event entitlement,
   target-room scope, authentication/connection contract, and quota; obtain owner
   approval for filtering, target identity, memory-only retention, and consent.
3. For restricted danmaku send, establish official eligibility, the exact send
   contract, scope, target-room relationship, frequency/content controls, and
   explicit send authorization. Do not use cookie-authenticated endpoints.
4. For separate Live Open Platform receive, confirm the distinct live-program
   application and intended anchor/account are approved for emo use; provide
   documented credential-variable names and approved event scope; and accept a
   bounded, outbound-only WSS receiver.
5. Keep public HTTPS webhooks blocked unless the owner separately changes the
   no-public-ingress/no-cloud-relay decision. Do not repurpose non-message events.
6. Implement any approved protocol only with hermetic fixtures, bounded
   frames/queues, cancellation and reconnect behavior, redacted diagnostics, and
   no message content in persistent storage or test artifacts.

## Sources and evidence labels

**Official-confirmed** means a Bilibili page or official-hosted Open Platform
catalog exposed the stated contract. **Official entry; console verification
required** means the official platform exposes the business category but the
accessible material did not establish the complete contract or entitlement.
**Secondary lead** means a non-official reference names a contract detail that
must be rechecked against official material; it is not implementation evidence.

- [Bilibili Open Platform documentation](https://open.bilibili.com/doc/) — official entry point for creator APIs, business customer service, webhooks, and app/scope administration.
- [Official-hosted API catalog](https://bilibili.apifox.cn/doc-895925) — catalog categories and listed user, submission, and statistics endpoints.
- [Official-hosted live CMD documentation](https://bilibili.apifox.cn/doc-7499813) — `OPEN_LIVEROOM_DM` receive event and payload metadata.
- [Official-hosted webhook event list](https://bilibili.apifox.cn/doc-895917) — authorization/video events, not chat events.
- [Bilibili Live Open Platform documentation](https://open-live.bilibili.com/document/849b924b-b421-8586-3e5e-765a72ec3840) — separate live long-connection protocol; exact account entitlement and event approval **console verification required**.
- [Secondary customer-service send reference](https://3810220770.github.io/bili-open-mcp-bilibili-mcp-server/api/059.html) — **secondary lead only** for endpoint, `SHOP_BA_CHAT`, identity fields, and message types; not an official source.

No live Bilibili account, credential, or account API request was used. This page
records corrected capability boundaries and implementation blockers, not
completion of item 37.
