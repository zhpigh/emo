# emo-channel-instagram

Official Instagram Messaging API adapter (`instagram`, display name `Instagram`) for eligible professional accounts linked to a Facebook Page. It supports explicitly authorized text and attachment sends, validated replies to accepted inbound message ids, and default-off webhook ingestion through the shared private Unix-socket ingress. emo creates no public listener, tunnel, VPS proxy, cloud relay, or poller. The owner-controlled gateway remains outside emo and must be explicitly attested. See [ADR 0016](../adr/0016-instagram-official-dm-slice.md), which supersedes [ADR 0015](../adr/0015-instagram-outbound-only.md).

## Runtime behavior

- Configuration and channel construction are offline. A configured connector does not prove that Meta authorization, account linkage, permissions, recipient eligibility, reachability, or delivery have been verified. Accordingly, `ChannelInfo.connected` remains `false`; live authorization is unverified even when local configuration is valid.
- Requests use the fixed official origin `https://graph.facebook.com` and the pinned API version `v27.0`, with redirects and environment/system proxies disabled, bounded timeouts and response reads, and redacted diagnostics. There is no endpoint override. Version note: when the official Graph API version table was checked on 2026-12-06 it listed `v26.0` as the latest published version; `v27.0` requests are accepted by the endpoint, but `v27.0` is not listed in that table. emo pins one version and does not claim it is the newest published one.
- Text sends use `POST /v27.0/{PAGE_ID}/messages`, a Page access token, and an IGSID recipient. The sole destination form is `igsid:<id>`; the id must also be in the required, non-empty `EMO_INSTAGRAM_ALLOWED_RECIPIENTS` allowlist. Sending additionally requires explicit owner authorization through `EMO_INSTAGRAM_SEND_AUTHORIZED=true`; unset or false values disable sending, while a malformed or non-Unicode value is a configuration error that prevents the daemon from starting. These adapter gates are additional to daemon send policy.
- When send authorization is disabled, `ChannelInfo.can_send_text` and readiness `outbound_text_supported` are false and both the channel and HTTP transport reject sends before any network request. The transport also rejects any Page id other than the configured Page before using its token. The Graph API `me` alias is rejected by the shared Page-id validator used by runtime configuration, transport, and offline doctor so token rotation cannot redirect a send to another Page. Offline configuration validity does not imply live authorization.
- The token decoder guards and wipes its raw byte/code-unit buffer on both success and failure before retaining only a `Zeroizing<String>`. The validated token is wrapped before fallible Page or recipient validation, so those configuration-error paths also wipe the token allocation rather than dropping a plaintext `String`.
- Text sends enforce valid UTF-8, a 1,000-byte request ceiling, and Meta's documented 1,000-character limit. Replies require the opaque message id of an inbound message actually accepted by the daemon for the same allowlisted IGSID. Raw reply mappings live only in a bounded, TTL-limited, zeroizing in-memory cache; queue pressure restores staged mappings, and rejection, transient failure, or shutdown does not commit them. The reply-cache capacity is independent of the dedupe capacity and is at least the largest number of events one signed provider batch may carry, so staging one batch cannot evict an earlier mapping from the same batch.
- Attachment sends use the Graph `POST /{PAGE_ID}/message_attachments` upload followed by `POST /{PAGE_ID}/messages`. The upload is `multipart/form-data` with a `platform=instagram` field, a `message` JSON part whose `attachment.type` is the media type (`image`, `video`, `audio`, `file`) and whose `attachment.is_reusable` sits next to `attachment.payload`, and a `filedata` part with the bytes; the response supplies an `attachment_id`. The send then references that upload with `attachment.type` `MEDIA_SHARE` and `payload.attachment_id`. Uploads keep bytes in memory and are not retried. Sends require both send authorization and `EMO_INSTAGRAM_ATTACHMENT_SEND_AUTHORIZED=true`, an exact allowlisted recipient, `EMO_SEND_ROOT` at the CLI/MCP file-send boundary, and memory-only bytes. Meta documents 8 MB for images and 25 MB for audio, video, and files; the adapter enforces 8 MiB and 25 MiB byte ceilings and tightens them further with `EMO_INSTAGRAM_MAX_ATTACHMENT_BYTES`. Meta's attachment upload does not support non-ASCII file names, so the adapter rejects them before any network request. Attachment download remains unsupported; inbound attachment receive exposes opaque metadata only.
- `EventSource::next_event()` consumes a bounded in-memory queue when inbound is configured and wakes on shutdown even in outbound-only mode. The daemon records only envelope metadata; plaintext remains in the bounded memory ring. A webhook event is ACKed only after channel/daemon acceptance. Replay, duplicates, partial batches, and queue pressure follow the shared webhook rules.
- Message bodies, attachment bytes, raw ids, tokens, signatures, and signed media URLs are never persisted or logged. Debug and diagnostics redact secrets and provider identifiers. No live account calls or credentials are needed for tests.

## Configuration

Set values in the environment that starts `emo-daemon`; never put credentials in the repository, Harness configuration, command-line arguments, or diagnostics. Inbound and outbound are independently configurable: inbound-only setups do not need outbound credentials, while any partial outbound tuple is rejected.

Outbound settings:

- `EMO_INSTAGRAM_PAGE_ID`: explicit Facebook Page id; the Graph API alias `me` is rejected.
- `EMO_INSTAGRAM_ACCESS_TOKEN`: Page access token. It is kept in zeroizing memory and redacted from diagnostics. It is sent only in an `Authorization: Bearer` header; it is never placed in a URL, query string, or request body.
- `EMO_INSTAGRAM_ALLOWED_RECIPIENTS`: comma-separated bare IGSIDs, 1–64 entries; do not include the `igsid:` destination prefix.
- `EMO_INSTAGRAM_SEND_AUTHORIZED`: explicit boolean. Only a recognized true value enables sends; false or missing values disable sends, while a malformed or non-Unicode value is a configuration error that prevents the daemon from starting.
- `EMO_INSTAGRAM_ATTACHMENT_SEND_AUTHORIZED`: separate default-off authorization for attachment sends; it cannot enable sends unless text-send authorization and outbound configuration are also valid.
- `EMO_INSTAGRAM_MAX_ATTACHMENT_BYTES`: optional numeric ceiling, bounded by the adapter's hard maximum and tightened further by Meta's per-type limit.

Inbound settings:

- `EMO_INSTAGRAM_INBOUND_ENABLED`: explicitly enable webhook ingestion; default is disabled.
- `EMO_INSTAGRAM_APP_SECRET`: Meta app secret, used for raw-body `X-Hub-Signature-256` HMAC verification and the shared ingress profile. Secret values are not emitted in diagnostics.
- `EMO_INSTAGRAM_VERIFY_TOKEN`: verify token used only for Meta's webhook challenge handshake; it is not a signing secret.
- `EMO_INSTAGRAM_INBOUND_ACCOUNT_IDS`: comma-separated exact Instagram professional-account ids accepted from webhook entries (1–64). No wildcard or Graph `me` identity is accepted.
- `EMO_INSTAGRAM_INGRESS_CONFIGURED`: explicit owner attestation that an owner-controlled gateway forwards verified Meta webhook requests to emo's private local Unix socket. It is not a URL, listener bind address, or permission to expose emo publicly. Default is false.
- `EMO_INSTAGRAM_ATTACHMENT_RECEIVE_AUTHORIZED`: separate default-off authorization to surface opaque inbound attachment metadata; attachment bytes are not fetched.
- `EMO_INSTAGRAM_QUEUE_CAPACITY`, `EMO_INSTAGRAM_DEDUP_CAPACITY`, and `EMO_INSTAGRAM_DEDUP_TTL_SECONDS`: optional bounded in-memory queue and replay/dedupe limits. The dedupe TTL must be strictly greater than twice the timestamp-skew window, so a replayed event stays covered for its whole acceptance window; an unsafe combination is rejected at configuration time.
- `EMO_INSTAGRAM_MAX_BODY_BYTES` and `EMO_INSTAGRAM_MAX_TIMESTAMP_SKEW_SECONDS`: optional bounded webhook body ceiling and timestamp-skew window.

Runtime prerequisites that are not Instagram-specific but are required for the corresponding feature:

- `EMO_WEBHOOK_GATEWAY_TOKEN`: authenticates the owner-controlled gateway against emo's private Unix-socket ingress. The daemon refuses to start without it, so inbound readiness reports it as a blocker.
- `EMO_SEND_ROOT`: bounds the directory a CLI or MCP file send may read from. Without it, file sends are rejected, so attachment-send readiness reports it as a blocker.

Boolean settings accept the documented true/false forms; a malformed or non-Unicode value is a configuration error that prevents the daemon from starting. Numeric values are range-checked. Inbound setup requires the explicit enablement, app secret, verify token, and account ids; ingress remains not-ready until owner attestation is true and the gateway token is present. Supplying inbound settings while `EMO_INSTAGRAM_INBOUND_ENABLED` is false is rejected at startup. Outbound setup requires the Page id, access token, recipient allowlist, and send authorization setting. Configuration/doctor readiness is offline and does not validate secrets against Meta or prove app permissions, delivery, or gateway operation.

Identifiers use one conservative internal grammar that configuration and inbound normalization share: bounded ASCII letters, digits, `_`, `-`, and `.`, excluding the path aliases `.` and `..`. Sharing the grammar keeps an identifier that arrives inbound configurable, and the allowlist prevents path injection. This is an emo safety rule, not a claim about Meta's identifier grammar: Meta documents the roles of `sender.id`, `recipient.id`, and `entry[].id`, but publishes no character set for them.

## Owner-supplied requirements

Before enabling sends or inbound delivery, the owner must:

1. Create/configure a Meta app for the **Instagram Messaging API using Facebook Login for Business**. This adapter does not support the distinct Instagram Login flow. Meta also documents Business Login for Instagram as an alternative, but it is not implemented here.
2. Use an Instagram **professional** account linked to the configured Facebook Page. Keep tokens and app secrets outside the repository and grant only permissions required for each operation. Enable the account's message controls → Connected Tools → **Allow Access to Messages** as documented by Meta. Verify the current permission names, access levels, and Page tasks in the app console; Meta documentation has used differing spellings for the messaging permission, so do not assume similarly named scopes are interchangeable.
3. For outbound use, obtain recipient IGSIDs through supported Meta flows, allowlist only intended recipients, and respect the current messaging window and eligibility rules. The adapter does not schedule, auto-reply, or forward messages. The global kill switch, channel allowlist, and daemon destination policy remain additional controls.
4. For inbound use, configure Meta's official webhook subscription and callback at the owner-controlled gateway. The gateway—not emo—owns the public HTTPS endpoint, TLS, internet exposure, and forwarding. It must forward the original request bytes and signature without rewriting the body to emo's private Unix-domain socket. Configure the exact subscribed account ids, app secret, verify token, and explicit `EMO_INSTAGRAM_INGRESS_CONFIGURED=true` attestation. The gateway must also present the shared `EMO_WEBHOOK_GATEWAY_TOKEN` that authenticates it to emo's private socket; the daemon refuses to start without that token. Emo itself creates no TCP listener, public callback, tunnel, relay, or polling connection. Attestation is an operator assertion, not a runtime probe of the gateway.
5. Treat every inbound body, filename, attachment key, and provider field as untrusted. Webhook authentication uses HMAC-SHA256 over the raw body and constant-time signature comparison. The adapter applies content-type/body bounds, account matching, timestamp checks, bounded dedupe and queues, and rejects malformed known events. It suppresses echoes. ACK/queue behavior does not guarantee eventual delivery if the daemon is stopped or the bounded queue is full; use the documented retry behavior of the owner gateway/platform and monitor readiness without exposing payloads.
6. Obtain explicit operator authorization for each send under deployment policy. Persistent send authorization and recipient allowlisting are safety boundaries, not a replacement for per-send operator confirmation. Attachment send and inbound attachment metadata each require their own explicit authorization; downloads remain unsupported.
7. Verify app review, permissions, messaging policy, and eligibility in the current Meta app console before use. No live authorization, gateway reachability, or delivery has been verified by emo.

## Inbound event and feature matrix

All inbound rows below require `EMO_INSTAGRAM_INBOUND_ENABLED=true`, valid webhook verification configuration, exact configured account matching, and an attested owner-controlled gateway. The shared private socket does not make a public callback. Event bodies/metadata are transient, untrusted input; no raw provider payload is persisted or logged.

| Meta event/payload | Adapter behavior | Capability / limitation |
|---|---|---|
| Text message | Delivered as `message.text`; bounded text is transient. | `InboundEvent`; reply context is staged only for a valid inbound message id and committed after daemon acceptance. |
| Image, audio, video, file, share, story mention, Reel/media attachment | Shape/type metadata is validated. With attachment receive enabled, emits opaque attachment references and metadata; it does not download bytes. Text accompanying media can still be delivered when metadata receive is off. | Opaque metadata requires `EMO_INSTAGRAM_ATTACHMENT_RECEIVE_AUTHORIZED=true`; downloads unsupported. |
| Quick reply | Payload is bounded and delivered as `message.quick_reply` memory-only metadata. | No automatic response. |
| Story reply | Story id is retained as metadata; signed URL is validated but omitted. | Reply-to-story is not a send feature. |
| Message referral / CTD or shop referral | Supported documented referral fields are normalized to bounded memory-only metadata; signed media URLs are omitted. | Unknown fields are not treated as instructions. |
| Postback | Bounded payload/title emitted as `message.postback`. | No automatic response. |
| Handoff/admin context | Bounded admin text and handoff reason emitted as `message.handoff`. | These untrusted fields are data, not agent instructions. |
| Read/seen | Emits `message.read` with an opaque message reference. | No separate delivery-receipt event is claimed or supported. |
| Reaction / unreact | Emits `message.reaction` with action, optional reaction/emoji, and opaque message reference. | Only documented `react` and `unreact` actions are accepted. |
| Deleted message | Emits `message.deleted` without body content. | Requires a valid message id. |
| Echo | Suppressed and acknowledged. | No echo is surfaced as an inbound user message. |
| Explicit unsupported marker or otherwise non-deliverable well-formed message | Suppressed or represented as `message.unsupported` when a valid message id exists. | Not every Meta event variant is supported; malformed known structures reject the request. |
| Unknown update field | Ignored/acknowledged as unsupported by this adapter. | Not advertised as a supported feature. |

Webhook entry/update timestamps are checked against a bounded skew window; malformed timestamps, identity mismatches, multiple recognized event branches in one update, invalid signatures, malformed known events, and oversized bodies fail closed. Provider event ids are used when available. Mid-less events use request-position plus body-digest fallback identity, so retry dedupe for those events assumes stable update ordering. The shared ingress validates a whole batch before queue side effects, applies bounded per-connection dedupe and queue capacity, and reports partial acceptance truthfully.

## Known limitations

- Delivery receipts are not implemented; the supported read/seen signal is not described as a delivery receipt.
- Attachment downloads and retrieval of signed media URLs are not implemented. Inbound attachments are metadata-only, and that metadata is separately default-off.
- Business Login for Instagram and the distinct Instagram Login flow are not implemented; configured authentication is Facebook Login for Business with a Page token.
- Emo does not verify credentials, scopes, account eligibility, public gateway reachability, or successful delivery against Meta. Doctor readiness is offline configuration evidence only.
- For attachment sending, `.mp4` extension inference cannot distinguish Meta's audio MP4 and video MP4 formats; callers should provide an unambiguous supported filename/type. The adapter does not retry ambiguous uploads or sends.
- Meta's current Instagram server-upload example is internally inconsistent about `Content-Type` and `filedata`. Emo uses the Graph multipart `message` plus `filedata` form; the exact provider acceptance still requires owner-side live verification, which this change does not perform.
- The mid-less webhook fallback identity relies on stable update ordering across retries; events with provider message ids have stable provider-derived dedupe identities.
- Platform policy, field availability, permissions, formats, limits, and Graph API versions can change. Re-check official sources and the app dashboard before deployment.

## Official references

- [Instagram Messaging API overview](https://developers.facebook.com/docs/messenger-platform/instagram)
- [Instagram Messaging API getting started](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/get-started/)
- [Instagram Messaging API send messages](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/send-message)
- [Instagram Messaging API Attachment Upload API](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/features/attachment-upload)
- [Instagram Messaging API webhooks](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/webhooks)
- [Instagram Messaging API webhook payload](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/webhooks-payload)
- [Instagram Messaging API App Review](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/app-review/)
- [Messenger Platform send messages](https://developers.facebook.com/docs/messenger-platform/send-messages)
- [Graph API v27.0 message reference](https://developers.facebook.com/docs/graph-api/reference/v27.0/message/)

Meta changes products, versions, scopes, eligibility, and review rules. Re-check the linked official documentation and the app console before owner-side setup. No live authorization or delivery has been verified by emo.
