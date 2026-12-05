# emo-channel-xiaohongshu

Fail-closed Xiaohongshu mini-program customer-service crate. This crate uses
only the public official mini-program documentation. The registered adapter
implements the documented GET callback challenge. A separate local module adds
memory-only callback plaintext and send-plan contracts, not transport: encrypted
POST callbacks, actual sending, attachments, and production public ingress remain
disabled or blocked.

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

## Customer-service contracts (not transport)

`customer_service` adds crate-local typed contracts only; the daemon still registers
only the existing challenge adapter. The plaintext callback parser accepts the
documented text-message fields only after a caller has independently authenticated
and decrypted them; unknown fields are rejected. It does **not** implement that
authentication/decryption, does not create webhook events, and is not wired to
production ingress. The official page defines `CreateTime` only as seconds, not
its epoch or timezone, so the parser validates but does not reinterpret it. The
caller supplies a trusted local receipt timestamp for the in-memory envelope.
Identifier, JSON-input, and content-size bounds are local defensive limits, not
documented platform quotas. Callback and production-ingress capability therefore
remain blocked/unverified.

The send-plan builder emits only the documented business JSON for the official
send URL. It performs no HTTP request and deliberately omits common `app_id` and
`access_token` parameters because the public send page does not define their
placement. A local authorization value carries an owner/policy approval decision
and binds it to one recipient and one initiating-message timestamp; the builder
rejects another recipient and enforces the documented 48-hour reply window. The
caller must derive that decision from trusted local state, never message content.
The builder also applies emo's local defensive text-size limit; it is not a
documented platform quota. This is a contract check, not a platform permission or
production send authorization. Text and the serialized request body use zeroizing
memory wrappers and redacted `Debug`; tests use synthetic values only.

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
| Callback fields include `MsgId`, `FromOpenId`, `ToAppId`, `MsgType`, `CreateTime`, and type-specific fields; `CreateTime` is documented only as seconds | [接收消息与发送消息](https://miniapp.xiaohongshu.com/doc/DC897608) |
| Customer-service send endpoint is `POST https://miniapp.xiaohongshu.com/api/rmp/message/custom` | [发送客服消息](https://miniapp.xiaohongshu.com/doc/DC234367) |
| Send common parameters are `app_id` and `access_token`; business fields are `openid`, `msg_type`, and conditional `content`/`pic_url`/`out_product_id`/`out_order_id`; response has `success`, `msg`, `code` | Same send page |
| General application-token endpoint is `POST https://miniapp.xiaohongshu.com/api/rmp/token`; JSON has `appid`/`secret`, response has `data.access_token`/`expire_in`; token lifetime is two hours | [获取应用调用凭证](https://miniapp.xiaohongshu.com/doc/DC010382) |
| Reply-window error `410401`, downstream count-limit error `410402`, send-exception `410403`, and request-frequency error `400004` | [发送客服消息](https://miniapp.xiaohongshu.com/doc/DC234367) and [错误码](https://miniapp.xiaohongshu.com/doc/DC270945) |

Not specified by the accessible official pages, and therefore not implemented:

- POST callback signature fields/formula and app-id validation.
- Callback cipher algorithm/mode/padding, key derivation, IV, ciphertext
  envelope schema, and validation rules for event types beyond documented text
  messages.
- The epoch and timezone of callback `CreateTime`; the local parser therefore
  uses a caller-supplied receipt timestamp instead of guessing.
- Official scope names, qualification/authorization prerequisites, numerical
  quotas/backoff, size limits, and detailed error semantics beyond the four
  documented codes.
- Whether send `app_id`/`access_token` belong in query, headers, or body, and
  required send headers.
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
regular file is left in the isolated test home. Contract tests use synthetic
plaintext to cover metadata normalization, opaque references, redacted debug
output, malformed/unknown-field/wrong-app/non-text rejection, single-recipient
approval, invalid text and identifiers, and both sides of the 48-hour boundary.
Static guards keep the registered adapter challenge-only and the contract module
free of transport, persistence, logging, and credential access. No test uses real
credentials or network access.
