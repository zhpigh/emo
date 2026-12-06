# emo-channel-instagram

Official outbound-only Instagram Messaging API adapter (`instagram`, display name `Instagram`). This slice supports text sends only for an Instagram professional account linked to a Facebook Page through Facebook Login for Business. Receive remains blocked; this adapter creates no callback, webhook listener, tunnel, VPS proxy, cloud relay, poller, or synthetic inbound event. See [ADR 0015](../adr/0015-instagram-outbound-only.md).

## Runtime behavior

- Configuration and channel construction are offline. A configured connector does not prove that Meta authorization, account linkage, permissions, recipient eligibility, reachability, or delivery have been verified. Accordingly, `ChannelInfo.connected` remains `false`; live authorization is unverified even when local configuration is valid.
- Requests use the fixed official origin `https://graph.facebook.com`, currently version `v27.0`, with redirects and environment/system proxies disabled, bounded timeouts and response reads, and redacted diagnostics. There is no endpoint override.
- Text sends use `POST /v27.0/{PAGE_ID}/messages`, a Page access token, and an IGSID recipient. The sole destination form is `igsid:<id>`; the id must also be in the required, non-empty `EMO_INSTAGRAM_ALLOWED_RECIPIENTS` allowlist. Sending additionally requires explicit owner authorization through `EMO_INSTAGRAM_SEND_AUTHORIZED=true`; unset, false, or malformed values disable sending. These adapter gates are additional to daemon send policy.
- When send authorization is disabled, `ChannelInfo.can_send_text` and readiness `outbound_text_supported` are false and both the channel and HTTP transport reject sends before any network request. The transport also rejects any Page id other than the configured Page before using its token. The Graph API `me` alias is rejected by the shared Page-id validator used by runtime configuration, transport, and offline doctor so token rotation cannot redirect a send to another Page. Offline configuration validity does not imply live authorization.
- The token decoder guards and wipes its raw byte/code-unit buffer on both success and failure before retaining only a `Zeroizing<String>`. The validated token is wrapped before fallible Page or recipient validation, so those configuration-error paths also wipe the token allocation rather than dropping a plaintext `String`.
- Only text is supported. Empty text, invalid UTF-8, replies, file sends, and attachment downloads fail closed. The current official send page documents a 1,000-byte UTF-8 text limit; the adapter enforces that bound. Ambiguous sends are not retried automatically.
- `EventSource::next_event()` remains pending and the registry advertises `receive: false`. Full item completion remains blocked until an owner-approved inbound path exists; documenting Meta's webhook prerequisites does not implement receive.
- Message bodies exist only transiently in memory and are not persisted or logged. No live account calls or credentials are needed for tests.

## Configuration

Set these names in the environment that starts `emo-daemon`; never put credential values in the repository or Harness configuration:

- `EMO_INSTAGRAM_PAGE_ID`: required explicit Facebook Page id; the Graph API alias `me` is rejected.
- `EMO_INSTAGRAM_ACCESS_TOKEN`: required Page access token. Diagnostics and Debug output redact its value, and malformed UTF-8 fails closed after the raw decode buffer is wiped.
- `EMO_INSTAGRAM_ALLOWED_RECIPIENTS`: required comma-separated list of bare IGSIDs; at least one and at most 64 are accepted. Do not prefix entries with `igsid:`.
- `EMO_INSTAGRAM_SEND_AUTHORIZED`: required boolean (`1`/`true`/`TRUE` to enable, `0`/`false`/`FALSE` to disable). Missing or malformed values fail closed; explicit `false` leaves the connector configured but unable to send.

Any partial configuration is an error. Identifiers are conservatively restricted to bounded ASCII letters, digits, `_`, and `-` to prevent path injection; this is an emo safety rule, not a claim about Meta's complete identifier grammar.

## Owner-supplied requirements

Before enabling a send, the owner must:

1. Create/configure a Meta app for the **Instagram Messaging API using Facebook Login for Business**. This slice does not support the distinct Instagram Login flow. The getting-started guide also describes Business Login for Instagram as a Meta-supported alternative, but this adapter intentionally supports only the Facebook Login for Business path.
2. Use an Instagram **professional** account linked to the Facebook Page whose `PAGE_ID` and Page access token are configured. Keep the token outside the repository and grant only the required Page tasks/permissions. Enable the account's message controls → Connected Tools → **Allow Access to Messages** as documented by Meta. The send API requires a Page token belonging to someone authorized for the Page's `MESSAGE` task; getting the Page token may require a suitable Meta app developer/admin `MODERATE` task and Facebook Login user-token exchange.
3. Confirm the current permission names and access levels in Meta's app dashboard. Official Meta documentation currently differs in terminology: the Instagram Messaging getting-started material names `instagram_manage_messages`, while the Graph API message reference and other current materials may name `instagram_manage_messaging`; related permissions include `instagram_basic`, `pages_manage_metadata`, and `pages_messaging` depending on the documented operation/flow. Do not silently assume that similarly named permissions are interchangeable. Verify the exact permissions required for the chosen login flow and message operation in the current app console before use.
4. Obtain the recipient's IGSID through the supported Meta flow and ensure the person has initiated/otherwise established an eligible conversation. Add only intended recipients to `EMO_INSTAGRAM_ALLOWED_RECIPIENTS`; the daemon's global kill switch, channel allowlist, and destination policy remain additional controls.
5. Respect Meta's messaging window and policy. The Messenger Platform send documentation describes a standard 24-hour window after qualifying user interaction and limited exceptions (including a documented Click-to-Direct extension); verify current eligibility and exceptions for Instagram in Meta's documentation and app console. The current send page states that Standard Access apps may message only people with an app role; usage involving other people requires the appropriate reviewed access. Emo does not schedule, auto-reply, or forward messages.
6. If receive is later considered, obtain a separate owner decision and design review first. Meta documents app publication, Advanced Access/App Review for people without app roles, HTTPS callback verification, `messages` subscriptions, and webhook payload-signature validation. None of that inbound path is implemented here, and this slice must not be presented as webhook-ready.
7. Obtain explicit operator authorization for each send under the deployment's policy. Set `EMO_INSTAGRAM_SEND_AUTHORIZED=true` only after that owner decision; the adapter rejects all sends while it is unset or false. This persistent grant and the IGSID allowlist are safety boundaries, not a replacement for per-send operator confirmation. Attachments remain default-off and unsupported; no auto-reply or forwarding is provided.

## Official references

- [Instagram Messaging API overview](https://developers.facebook.com/docs/messenger-platform/instagram)
- [Instagram Messaging API getting started](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/get-started/)
- [Instagram Messaging API send messages](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/features/send-message)
- [Instagram Messaging API webhooks](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/webhooks/)
- [Instagram Messaging API App Review](https://developers.facebook.com/documentation/business-messaging/instagram-messaging/app-review/)
- [Messenger Platform send messages](https://developers.facebook.com/docs/messenger-platform/send-messages)
- [Graph API v27.0 message reference](https://developers.facebook.com/docs/graph-api/reference/v27.0/message/)

Meta changes products, versions, scopes, eligibility, and review rules. Re-check the linked official documentation and the app console before owner-side setup. No live authorization or delivery has been verified by emo.
