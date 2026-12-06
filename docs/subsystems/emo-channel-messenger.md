# emo-channel-messenger

Official Meta Messenger Platform text-send slice (`messenger`, display name
`Messenger`). It uses the Page Messages Send API only. Receive remains
unavailable and permanently fail-closed in emo: the normal Messenger webhook
requires public HTTPS ingress, which is paused along with tunnels, VPS proxies,
and cloud relays. The local `emo-webhook` Unix socket is not registered as a
Messenger adapter and does not itself provide the public callback Meta requires.

## Implemented capability

- Outbound text replies only, using the fixed Graph API v27.0 Page Messages
  endpoint. The Page access token is sent in the official query parameter;
  redirects are disabled, request/response sizes and timeouts are bounded, and
  diagnostics discard URLs, response text, token, Page ID, and PSIDs.
- Destinations must be `psid:<PSID>` and PSIDs must be in the explicit
  `EMO_MESSENGER_ALLOWED_PSIDS` allowlist. A PSID is Page-scoped; without an
  approved inbound path, the owner must provision the PSID through an authorized
  source and must not infer it from arbitrary identifiers.
- Sends require both `EMO_MESSENGER_SEND_AUTHORIZED=true` and an explicit
  `reply_to` message ID. emo sends only `messaging_type=RESPONSE`, with
  `notification_type=REGULAR`, and does not auto-reply, forward, broadcast, or
  send arbitrary proactive messages. Meta policy and the applicable messaging
  window still govern whether a send is accepted.
- Text only. Attachments, downloads, media, receive, and webhook setup are not
  implemented. Connection initialization is local; it does not establish live
  authorization or delivery.

## Configuration

Set these names in the environment that starts `emo-daemon`; never put values in
the repository or generated Harness configuration:

| Variable | Meaning |
| --- | --- |
| `EMO_MESSENGER_PAGE_ACCESS_TOKEN` | Secret Page access token; not a user token |
| `EMO_MESSENGER_PAGE_ID` | Positive numeric Page identifier |
| `EMO_MESSENGER_ALLOWED_PSIDS` | Comma-separated, non-empty list of positive numeric Page-scoped recipient IDs (at most 128 entries) |
| `EMO_MESSENGER_SEND_AUTHORIZED` | Must be `true`; explicit local owner send gate |

A partial configuration, malformed identifier, empty allowlist, or false send
authorization fails closed. Offline doctor reports only variable presence and
validates non-secret fields; it never reads the Page access token or claims Meta
authorization. Send targets use `psid:<PSID>`. The safe slice requires an
explicit reply message ID; no message content is stored by emo.

## Owner-supplied requirements

Before any live use, the Page/app owner must independently satisfy and verify
Meta's current requirements, including:

1. Create and publish a Meta app with the Messenger product and the required app
   access level: Standard Access only for eligible app-role/test users, or
   Advanced Access after App Review for other users.
2. Install the app on the sending Page, enable the app platform, and use a Page
   access token obtained by a user with `MODERATE` permission on that Page. Keep
   the token in the daemon environment only.
3. Obtain the `pages_messaging` permission for messaging and `pages_manage_metadata`
   for Page webhook subscription/management, as applicable to the chosen setup.
4. Respect Messenger policy and the 24-hour standard messaging window. A reply
   must be to the intended recipient and permitted by the current platform rules;
   the explicit reply reference in this adapter is not a substitute for policy
   eligibility.
5. If implementing inbound separately in the future, provision a public HTTPS
   callback with valid TLS, `hub.mode=subscribe` / `hub.verify_token` /
   `hub.challenge` verification, App Secret validation of
   `X-Hub-Signature-256` (`sha256=<signature>`), and the Page `messages` webhook
   field. Meta's public callback cannot be reached through emo's private Unix
   socket alone. This inbound path is **not implemented or approved** by this
   slice; do not deploy a tunnel, relay, public listener, or VPS proxy on emo's
   behalf.

These prerequisites are not checked automatically. No real app, Page, token,
network call, or live delivery has been used by tests.

## Limits and privacy

Meta documents an app-level rolling 24-hour quota of `200 * Engaged Users`, and
per-Page Send API limits (including 300 calls/second for text/link/reaction/
sticker calls and 10 calls/second for audio/video). BUC usage is reported in
`X-Business-Use-Case-Usage`; errors `80006` and `613` are classified as rate
limits. These published ceilings are not a capacity promise; additional policy,
quality, and account limits may apply. No automatic retry is attempted because a
failed or timed-out send may have ambiguous delivery.

Message text exists only in transient process memory and the outbound request;
emo does not persist or log it. Request bodies and bounded response bytes are
zeroized on drop where owned, and API diagnostics retain only status/error codes.
The token, Page ID, PSIDs, and raw response bodies are not logged. Messenger
conversation IDs are redacted in daemon send logs. This does not control Meta's
retention or any OS crash dump/swap.

## Official references

- [Messenger Platform Send API](https://developers.facebook.com/docs/messenger-platform/send-messages)
- [Graph API Page Messages reference](https://developers.facebook.com/docs/graph-api/reference/page/messages/)
- [Messenger Platform webhooks](https://developers.facebook.com/docs/messenger-platform/webhooks)
- [Messenger Platform permissions](https://developers.facebook.com/docs/messenger-platform/overview/permissions)
- [Messenger Platform rate limits](https://developers.facebook.com/docs/graph-api/overview/rate-limiting)
