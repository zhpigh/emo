# emo-channel-xiaohongshu

Fail-closed Xiaohongshu mini-program customer-service adapter. This crate uses
only the public official mini-program documentation. It implements the
documented GET callback challenge and nothing else: encrypted POST callbacks,
message sending, attachments, and production public ingress remain disabled.

The adapter is registered by `emo-daemon` for profiles whose channel is
`xiaohongshu`. It uses the existing private Unix-socket
[Webhook foundation](emo-webhook.md); it adds no listener, relay, network
client, disk spool, or credential store.

## Implemented contract

The official message-push configuration sends a GET request with `signature`,
`timestamp`, `nonce`, and `echostr`. The configured Token, timestamp, and nonce
are sorted lexicographically, concatenated without a separator, and hashed with
SHA-1. Only a matching signature produces HTTP 200 with the decoded `echostr`
value as the body.

```text
expected = SHA1(concat(sort_lexicographically(token, timestamp, nonce)))
```

`EMO_WEBHOOK_CONNECTIONS_JSON` supplies only metadata. For this adapter,
`signing_secret_env` names the environment variable containing the official
customer-service `Token`; it does not contain the Token itself.

```json
[
  {
    "connection_id": "xiaohongshu-main",
    "channel": "xiaohongshu",
    "enabled": true,
    "subject_type": "enterprise",
    "application_type": "mini_app",
    "ingress": { "configured": true },
    "permissions": {
      "required_scopes": [],
      "granted_scopes": []
    },
    "capabilities": {
      "verified": true,
      "challenge": true,
      "inbound_event": false,
      "send_in_session": false,
      "recall": false,
      "lead_notification": false,
      "attachment_receive": false,
      "attachment_send": false
    },
    "signing_secret_env": "XIAOHONGSHU_WEBHOOK_TOKEN"
  }
]
```

The owner starts the daemon with `XIAOHONGSHU_WEBHOOK_TOKEN` and
`EMO_WEBHOOK_GATEWAY_TOKEN` in its environment. The latter authenticates the
user-owned gateway to emo's private socket; it is not the Xiaohongshu Token.
`capabilities.verified` must remain `false` until the owner has confirmed the
official configuration. A ready challenge profile means only that the local
challenge verifier is configured and available, not that Xiaohongshu production
messaging is connected.

A user-owned gateway may forward the original request to:

```text
GET /v1/webhooks/xiaohongshu/xiaohongshu-main?<original-query>
X-Emo-Gateway-Token: <EMO_WEBHOOK_GATEWAY_TOKEN>
```

The adapter accepts exactly one of each documented query parameter. Missing,
duplicate, unknown, malformed, or locally oversized parameters fail closed.
Values are percent-decoded once. Local parser bounds are 8 KiB for the target,
32 bytes for timestamp, 256 bytes for nonce, and 1 KiB for `echostr`; these are
emo defensive limits, not documented platform limits. Control characters are
rejected.

The accessible official pages call `timestamp` a timestamp but do not document
its unit, freshness window, clock tolerance, or expiry rule. emo therefore does
not invent a five-minute expiry check. `nonce` uniqueness and replay rules are
also undocumented; the shared Webhook dedupe applies to accepted events, not to
stateless GET challenges.

## Fail-closed boundaries

- `implemented_capabilities()` returns only `WebhookCapability::Challenge`.
- Requested inbound, send, recall, lead, or attachment capabilities cannot
  become effective unless this adapter implements them; it currently does not.
- Every non-GET method is rejected with `400` before body parsing, decryption,
  event creation, or ACK. In particular, encrypted POST callbacks never receive
  a false `success` response.
- There is no access-token acquisition, token refresh, HTTP sender, media
  download, attachment upload, auto-reply, or public ingress implementation.
- The Token is read from the daemon environment only while verifying a request
  and kept in a zeroizing `String`. Sorted Token/timestamp/nonce components are
  fed directly into SHA-1, avoiding an additional concatenated heap copy of the
  Token; the digest comparison is constant-time. The Token is never logged or
  serialized.
- Raw queries, Tokens, signatures, ciphertext, and challenge values are not
  logged or persisted. The only response body is the verified `echostr`.

## Official facts and missing facts

Confirmed by the accessible official pages:

| Fact | Official source |
| --- | --- |
| Mini-program customer-service entry uses `button open-type="contact"`; base library 3.18.3+ | [客服消息概述](https://miniapp.xiaohongshu.com/doc/DC186586) |
| GET challenge parameters and SHA-1 sort/concatenate formula; return `echostr` unchanged | [消息推送配置](https://miniapp.xiaohongshu.com/doc/DC577113) and [消息推送](https://miniapp.xiaohongshu.com/doc/DC469488) |
| POST body is ciphertext JSON; five-second response deadline; three retries; recommended body `success` | Same message-push pages |
| Customer-service send endpoint is `POST https://miniapp.xiaohongshu.com/api/rmp/message/custom` | [发送客服消息](https://miniapp.xiaohongshu.com/doc/DC234367) |
| Send common parameters are `app_id` and `access_token`; business fields are `openid`, `msg_type`, and conditional `content`/`pic_url`/`out_product_id`/`out_order_id`; response has `success`, `msg`, `code` | Same send page |
| Access tokens last two hours; obtaining a new token invalidates the old one, with a five-minute transition | [获取应用调用凭证](https://miniapp.xiaohongshu.com/doc/DC216918) |

Not specified by the accessible official pages, and therefore not implemented:

- POST callback signature fields/formula and app-id validation.
- Callback cipher algorithm/mode/padding, key derivation, IV, envelope schema,
  and plaintext event validation.
- Access-token acquisition endpoint, method, credentials, response schema, and
  scope names.
- Whether send `app_id`/`access_token` belong in query, headers, or body, and
  required send headers.
- Official scope names, qualification steps, quotas, size limits, and detailed
  error semantics.
- A production ingress exception. `DOMESTIC_PRODUCTION_INGRESS` remains
  `Paused`; only same-machine synthetic fixtures are allowed in this slice.

The general open-data AES documentation is not a callback-message encryption
specification and is not used to guess POST decryption.

## Tests

Crate tests use a fixed synthetic SHA-1 vector and cover wrong tokens,
missing/duplicate/unknown/malformed/oversized parameters, percent decoding, and
the absence of an invented timestamp expiry. A Unix-socket integration test
proves a valid challenge is echoed, an invalid signature receives `401`, a POST
ciphertext receives `400` rather than `success`, requested unsupported
capabilities do not become effective, diagnostics redact the Token, and no
regular file is left in the isolated test home. No test uses real credentials
or network access.
