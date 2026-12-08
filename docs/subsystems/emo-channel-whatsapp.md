# emo-channel-whatsapp

Official WhatsApp Business Platform Cloud API adapter (`whatsapp`, display name `WhatsApp Cloud`) for explicitly authorized outbound text and owner-gateway inbound events. The daemon owns the channel and the private ingress; `emo-cli` and `emo-mcp` remain stateless clients over the local Unix socket. The public HTTPS callback is always user-owned and outside emo. See [ADR 0013](../adr/0013-whatsapp-cloud-outbound-only.md) and the [channel capability matrix](../channel-capability-matrix.md).

## Implemented slice

- `from_env` reads only daemon environment variables and validates local configuration. It performs no network request and does not prove that credentials are authorized.
- After the daemon acquires its exclusive home lock, `connect` marks the adapter ready without making a live account request.
- Text sends use the official Cloud API endpoint `POST https://graph.facebook.com/{graph_version}/{phone_number_id}/messages` with bearer-token authentication.
- The production Graph API host is pinned to `https://graph.facebook.com`; there is no endpoint override. Redirects are disabled, requests and response reads are bounded, and transport diagnostics are redacted.
- Before transport, every send must match the adapter-owned exact recipient allowlist and pass the adapter's explicit send-authorization gate. The generic daemon policy remains an additional independent boundary.
- Adapter-owned JSON values, serialized request-body bytes, and accumulated response bytes use zeroizing in-memory storage. `reqwest`/`hyper`/TLS and OS-owned transient buffers may still contain plaintext and are not globally zeroized. Live message bodies are never logged, persisted, placed in task facts, or written to test artifacts; tests use synthetic bodies only.
- Inbound text is normalized by `WhatsAppWebhookAdapter` behind the shared private Unix webhook socket. `emo` never opens a public listener, tunnel, relay, VPS, or cloud endpoint.
- The adapter accepts bounded official batches across `entry[]`, `changes[]`, and `messages[]`. It verifies `X-Hub-Signature-256` over the untouched body, rejects malformed and oversized payloads, and emits opaque references plus in-memory bodies for text messages only.
- Only a `messages` change must match the exact configured `platform_identity` phone-number id. Changes for other subscribed fields are not bound because emo does not process those inbound slices at all, not because they lack a phone-number identity: their official payload shapes differ, and some of them, such as `history`, do carry `messaging_product` and `metadata.phone_number_id`. Such a change is checked for structure and count only, then ignored; supporting one of these fields later requires binding that field's own identity then.
- After the signature and phone-number binding pass, items outside this slice are ignored per item and only counted: delivery-status callbacks (`statuses[]`, including those for emo's own sends), platform `errors[]`, non-text messages (media, reactions, interactive, and other types), changes for other subscribed fields such as `message_template_status_update` and `account_update`, messages outside the replay window, and repeated message ids within one batch. None of them is forwarded, logged, serialized, or persisted. Valid text in the same batch is still queued, and the batch is acknowledged with `2xx` once every forwarded text event is accepted; a batch containing only ignored items is acknowledged without enqueueing anything. Per-item isolation matters because Meta retries a non-`2xx` POST for days: rejecting a whole batch over one unusable item would make every retry fail and discard the valid messages in it.
- Signature failure, a `messages` change whose `phone_number_id` does not match the configured identity, malformed structure, and batch limits still reject the whole request, because those indicate a wrong or forged request rather than one unusable item.
- The webhook foundation provides bounded memory-only queueing and event-id deduplication; duplicate deliveries are acknowledged without republishing. Bodies are never serialized, persisted, logged, put in argv, or written to fixtures.
- File sends, reply references, and attachment downloads return explicit unsupported errors. There is no auto-reply, forwarding, polling, scraping, desktop automation, personal-account protocol, or live-account test path.

A local sent result requires the official send-response shape: `messaging_product: "whatsapp"`, exactly one `messages[]` object with a valid message id, and matching recipient metadata when supplied. Meta's ordinary successful send response includes the message id without requiring `message_status`; absence of that optional field is accepted. If present, only `message_status: "accepted"` is accepted; explicit `"failed"` is reported as not accepted, while held, paused, null, non-string, and unknown status values mean acceptance is unconfirmed. These outcomes never produce `SentRef`; an explicit provider rejection may record a `Failed` fact, but a successful POST whose response is empty, invalid JSON, structurally malformed, or has mismatched recipient metadata is post-submission ambiguous. Network, oversized-success-response, empty-success-response, malformed-success-response, recipient-mismatch, and unconfirmed outcomes remain `DeliveryOutcomeUnknown`, are never automatically retried, and write no `Failed` fact. The top-level `message_status` field is unexpected and rejected, so it cannot grant success or mask a contradictory nested status. The webhook status schema is separate: `statuses[].status` reports sent, delivered, read, or failed updates and is not the send-response acceptance field. Even an accepted request is not proof of delivery, recipient reading, template approval, or account authorization.

## Configuration

Set these only in the environment that starts `emo-daemon`; never put credentials in the repository:

- `EMO_WHATSAPP_ACCESS_TOKEN`: required secret bearer token for the configured Cloud API phone number.
- `EMO_WHATSAPP_PHONE_NUMBER_ID`: required decimal phone-number id. It is metadata rather than a credential, but it is validated so it cannot alter the request path.
- `EMO_WHATSAPP_ALLOWED_RECIPIENTS`: required comma-separated allowlist of 1–128 unique exact canonical targets, at most 8192 bytes. Empty entries, duplicates, whitespace changes, and wildcards are rejected.
- `EMO_WHATSAPP_SEND_AUTHORIZED`: required explicit boolean authorization; it must parse as `1`, `true`, or `TRUE`.
- `EMO_WHATSAPP_GRAPH_VERSION`: optional canonical `v{major}.{minor}` Graph API version, default `v27.0`.
- `EMO_WHATSAPP_VERIFY_TOKEN`: owner-chosen Meta GET challenge token; it is compared in memory and never logged.
- `EMO_WEBHOOK_GATEWAY_TOKEN`: random owner-chosen token shared only between the user-owned gateway and the private Unix-socket forwarder.
- `EMO_WEBHOOK_CONNECTIONS_JSON`: metadata-only connection profile enabling the existing `whatsapp` channel id, for example:

```json
[{"connection_id":"wa-main","channel":"whatsapp","enabled":true,"subject_type":"business_account","application_type":"cloud_api","ingress":{"configured":true},"capabilities":{"verified":true,"challenge":true,"inbound_event":true},"signing_secret_env":"EMO_WHATSAPP_APP_SECRET","platform_identity":"106540352242922"}]
```

`EMO_WHATSAPP_APP_SECRET` is the Meta app secret used for raw-body HMAC verification. Supplying only some WhatsApp variables is invalid. The adapter refuses to construct a send-capable channel without both the bounded recipient allowlist and explicit authorization, so the two-credential setup is not sufficient to enable unrestricted sends. Offline doctor validates non-secret metadata without reading the access-token value and always reports platform authorization as `not_checked`.

Destinations must use canonical `phone:<8-15 decimal digits>` form and exactly match one `EMO_WHATSAPP_ALLOWED_RECIPIENTS` entry. The plus sign and other punctuation are rejected so policy matching and the API request cannot silently target different numbers. For example, use `phone:8613812345678`. This adapter-owned check runs before transport and cannot be bypassed by an empty generic daemon conversation allowlist.

All sends also pass through the daemon's existing explicit authorization boundary: `EMO_ALLOW_SEND`, `EMO_ALLOWED_CHANNELS`, `EMO_ALLOWED_CONVERSATIONS`, size limits, and the rate budget. `emo send --file` and MCP attachment sends are rejected by the clients before file access or IPC; the adapter also rejects file sends.

## Owner-supplied outbound requirements

1. Create a Meta Business portfolio/Business Account and a WhatsApp Business Account (WABA). In Business Manager, open **Business settings → Accounts → WhatsApp Business Accounts** and record the WABA id.
2. Add the business phone number to that WABA and complete the official Cloud API phone-number registration flow, including the two-step verification PIN.
3. Add the WhatsApp product to a Meta app and configure Cloud API access. Use an access token authorized for the exact phone-number id, with the official messaging permission (`whatsapp_business_messaging`) and any management permissions required by the chosen setup flow.
4. Set `EMO_WHATSAPP_ACCESS_TOKEN`, `EMO_WHATSAPP_PHONE_NUMBER_ID`, `EMO_WHATSAPP_ALLOWED_RECIPIENTS`, and `EMO_WHATSAPP_SEND_AUTHORIZED=true` in the daemon environment. Put only the exact intended canonical recipients in the allowlist. Set `EMO_WHATSAPP_GRAPH_VERSION` only when deliberately selecting another canonical supported version.
5. Obtain recipient opt-in. Free-form service messages are permitted only inside the official 24-hour customer-service window. Outside that window, Meta requires an approved message template; templates are **not implemented** in this slice.
6. Restart the daemon and use the existing explicit send command only after confirming the intended destination and content. Keep the recipient allowlist as narrow as practical and remove recipients when authorization should end.

Live token validity, business verification, phone-number status, template approval, and delivery have **not** been verified by this implementation.

## Exact inbound contract and user-owned gateway

Meta sends Cloud API webhooks to a callback URL, so the owner must operate the public edge. `emo` does **not** host that edge or provide a relay, tunnel, VPS, or cloud intermediary. The supported path is:

```text
Meta HTTPS callback -> user's HTTPS gateway (GET challenge + raw-body HMAC + ACK)
  -> user's local forwarder over private 0600 Unix socket
  -> emo-webhook bounded queue/dedup -> daemon memory ring/subscribers
```

The user-owned gateway must:

- expose a publicly reachable **HTTPS** callback with a valid CA-issued TLS certificate;
- answer Meta's GET challenge only when `hub.mode=subscribe` and `hub.verify_token` equals the owner secret, returning the exact challenge;
- verify `X-Hub-Signature-256` as SHA-256 HMAC over the untouched raw body using the Meta app secret, with constant-time comparison;
- forward the untouched body, original method/path, and signature header to the private socket with `X-Emo-Gateway-Token`; do not log or spool body bytes;
- ACK Meta only after the private forwarder receives `2xx` acceptance. Retry/backpressure (`429`/`503`) must remain retryable; unauthorized, malformed, unknown, stale, duplicate, and oversized events must not be acknowledged as newly accepted;
- configure the WABA webhook subscription for the `messages` field. The emo adapter forwards bounded batches of text message events and ignores, per item and without forwarding, status callbacks, error notices, non-text messages, changes for other subscribed fields, messages outside the five-minute replay window, and repeated message ids. A `messages` change must match the configured phone-number id. Malformed structure, signature failure, phone-number mismatch, and batch limits still reject the whole request.

The private socket path is printed by the daemon and lives under its `0700` run directory with `0600` permissions. The adapter verifies the Meta signature again as defense in depth. Its event id is an HMAC-derived opaque reference, so raw WhatsApp ids and phone numbers never enter the envelope or logs; the body exists only in bounded memory. `emo-webhook` commits deduplication only after daemon acceptance, so a failed acceptance can be retried while a committed duplicate is acknowledged without republishing.

A minimal user-owned gateway can be implemented with the platform's official HTTPS server and a local Unix-socket client; this repository intentionally does not ship a public server. Configure the gateway's route to `/v1/webhooks/whatsapp/wa-main`, use the private socket path printed by `emo-daemon`, and pass the exact token in `EMO_WEBHOOK_GATEWAY_TOKEN`. No Meta credentials are requested or stored by the repository. Live Meta callback and account verification remain outside offline evidence.

## Rate limits and ambiguous outcomes

Graph API throttling is not limited to HTTP `429`. The adapter parses only the bounded JSON numeric `/error/code` field and treats the documented code `80008` as rate limiting even when the HTTP status is different. HTTP `429` remains rate limiting even when its body is malformed. Provider error messages and response bodies are never exposed in diagnostics; undocumented numeric codes remain ordinary sanitized API errors.

Retry timing comes from a bounded numeric `Retry-After` header or the minimum `estimated_time_to_regain_access` value in an `X-Business-Use-Case-Usage` header. The BUC header is capped at 16 KiB, parsed as bounded JSON, and its parsed copy is zeroized after use; an absent or malformed value falls back to a one-second diagnostic delay on rate-limit errors. emo does not automatically retry sends. A caller must not automatically retry an ambiguous network, timeout, malformed-success-response, recipient-mismatch, or unconfirmed-status outcome because the provider may already have accepted the message; investigate and obtain explicit authorization before any manual retry. Malformed input before submission remains a local validation error, not an ambiguous delivery result.

## Privacy and operational limits

Message text exists only in daemon memory and the authorized send request. Transport diagnostics contain only bounded categories, HTTP status, a safe numeric Graph API error code, and retry timing, never the token, destination phone digits, response body, provider error text, or message body. The authorized send response contains the canonical target and provider message id. The generic daemon success log redacts WhatsApp destination phone numbers just as it redacts Messenger PSIDs. Meta and WhatsApp retain data independently under their own terms and retention policies; emo makes no claim about platform-side storage.

The adapter has no attachment support and no inbound history import. Free-form sends can be rejected by Meta when the recipient has not opted in or the customer-service window has closed; callers must not treat that rejection as delivery.

## Tests

Hermetic tests use a loopback-only mock HTTP server and synthetic fixtures. In addition to the outbound contract, inbound tests verify the official text fixture, raw-body signature acceptance, forged-signature rejection, exact GET challenge token handling, stale timestamp handling, metadata-only ignoring of status callbacks, non-text messages, non-messages fields, stale timestamps, and duplicate ids in mixed and status-only batches, malformed-structure and cross-number rejection, oversized text rejection, opaque-reference and Debug redaction, stable event ids for bounded deduplication, and no body persistence. No test uses real credentials, a public callback, or external network access.

## Official references

- WhatsApp Cloud API Messages API reference and response schema (`message_status` is optional): <https://developers.facebook.com/documentation/business-messaging/whatsapp/reference/whatsapp-business-phone-number/message-api>
- Meta's official WhatsApp Business Platform Postman collection, including the send-text request/response example: <https://www.postman.com/meta/whatsapp-business-platform/request/8gvd47s/send-text-message>
- WhatsApp webhook status payload schema (`statuses[].status`): <https://developers.facebook.com/documentation/business-messaging/whatsapp/reference/webhooks/whatsapp-incoming-webhook-payload>
- WhatsApp Business Platform overview: <https://developers.facebook.com/documentation/business-messaging/whatsapp/overview>
- WhatsApp Business Account reference: <https://developers.facebook.com/docs/graph-api/reference/whats-app-business-account/>
- WABA phone numbers: <https://developers.facebook.com/docs/graph-api/reference/whats-app-business-account/phone_numbers/>
- Cloud API phone-number registration: <https://developers.facebook.com/docs/graph-api/reference/whats-app-business-account-to-number-current-status/register/>
- Meta webhooks getting started, HTTPS verification, signatures, and delivery behavior: <https://developers.facebook.com/docs/graph-api/webhooks/getting-started>
