# emo-channel-whatsapp

Official WhatsApp Business Platform Cloud API adapter (`whatsapp`, display name `WhatsApp Cloud`) for explicitly authorized outbound text messages. The daemon owns the connection; `emo-cli` and `emo-mcp` remain stateless clients over the local Unix socket. See [ADR 0013](../adr/0013-whatsapp-cloud-outbound-only.md) and the [channel capability matrix](../channel-capability-matrix.md).

## Implemented slice

- `from_env` reads only daemon environment variables and validates local configuration. It performs no network request and does not prove that credentials are authorized.
- After the daemon acquires its exclusive home lock, `connect` marks the adapter ready without making a live account request.
- Text sends use the official Cloud API endpoint `POST https://graph.facebook.com/{graph_version}/{phone_number_id}/messages` with bearer-token authentication.
- The production Graph API host is pinned to `https://graph.facebook.com`; there is no endpoint override. Redirects are disabled, requests and response reads are bounded, and transport diagnostics are redacted.
- Before transport, every send must match the adapter-owned exact recipient allowlist and pass the adapter's explicit send-authorization gate. The generic daemon policy remains an additional independent boundary.
- Adapter-owned JSON values, serialized request-body bytes, and accumulated response bytes use zeroizing in-memory storage. `reqwest`/`hyper`/TLS and OS-owned transient buffers may still contain plaintext and are not globally zeroized. Live message bodies are never logged, persisted, placed in task facts, or written to test artifacts; tests use synthetic bodies only.
- `next_event` stays pending and never fabricates inbound events. Receive is therefore **not implemented** and remains fail-closed.
- File sends, reply references, and attachment downloads return explicit unsupported errors. There is no auto-reply, forwarding, polling, scraping, desktop automation, personal-account protocol, or live-account test path.

A local sent result requires the official send-response shape: `messaging_product: "whatsapp"`, exactly one `messages[]` object with a valid message id, and matching recipient metadata when supplied. Meta's ordinary successful send response includes the message id without requiring `message_status`; absence of that optional field is accepted. If present, only `message_status: "accepted"` is accepted; explicit `"failed"` is reported as not accepted, while held, paused, null, non-string, and unknown status values mean acceptance is unconfirmed. These outcomes never produce `SentRef`, and the daemon records failures as `Failed` rather than `Sent`. The top-level `message_status` field is unexpected and rejected, so it cannot grant success or mask a contradictory nested status. The webhook status schema is separate: `statuses[].status` reports sent, delivered, read, or failed updates and is not the send-response acceptance field. Even an accepted request is not proof of delivery, recipient reading, template approval, or account authorization.

## Configuration

Set these only in the environment that starts `emo-daemon`; never put credentials in the repository:

- `EMO_WHATSAPP_ACCESS_TOKEN`: required secret bearer token for the configured Cloud API phone number.
- `EMO_WHATSAPP_PHONE_NUMBER_ID`: required decimal phone-number id. It is metadata rather than a credential, but it is validated so it cannot alter the request path.
- `EMO_WHATSAPP_ALLOWED_RECIPIENTS`: required comma-separated allowlist of 1–128 unique exact canonical targets, at most 8192 bytes. Empty entries, duplicates, whitespace changes, and wildcards are rejected.
- `EMO_WHATSAPP_SEND_AUTHORIZED`: required explicit boolean authorization; it must parse as `1`, `true`, or `TRUE`.
- `EMO_WHATSAPP_GRAPH_VERSION`: optional canonical `v{major}.{minor}` Graph API version, default `v27.0`.

Supplying only some WhatsApp variables is invalid. The adapter refuses to construct a send-capable channel without both the bounded recipient allowlist and explicit authorization, so the two-credential setup is not sufficient to enable unrestricted sends. Offline doctor validates non-secret metadata without reading the access-token value and always reports platform authorization as `not_checked`.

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

## Exact inbound prerequisites and current blocker

WhatsApp Cloud inbound normally requires Meta to deliver webhooks to a callback URL. The current implementation intentionally does not open that path because the owner has paused public ingress and all cloud relays.

A future owner-approved inbound design must provide all of the following before receive can be enabled:

- a publicly reachable **HTTPS** callback with a valid TLS certificate; Meta does not support a self-signed certificate for this callback;
- a GET verification endpoint that validates `hub.mode`, compares `hub.verify_token`, and returns the exact `hub.challenge`;
- a POST endpoint that verifies `X-Hub-Signature-256` as SHA-256 HMAC over the raw body using the Meta app secret, using a constant-time comparison;
- a WABA webhook subscription for the required message fields, with the callback configured in the Meta app dashboard;
- strict body and attachment bounds, memory-only processing, no body logging or disk spool, and no platform success acknowledgement before signature verification and daemon acceptance;
- replay protection and deduplication using message ids because Meta can retry failed webhook deliveries;
- an explicit owner decision approving the public ingress architecture. A user-owned gateway may forward verified requests to the existing private `0600` Unix socket, but the gateway/TLS/public endpoint itself is outside this slice and is not implemented by emo.

Until those conditions and the owner-approved ingress path exist, `receive` remains false in `ChannelInfo`, onboarding capabilities, and the capability matrix. The private Webhook foundation does not by itself satisfy Meta's public HTTPS callback requirement.

## Rate limits and ambiguous outcomes

Graph API throttling is not limited to HTTP `429`. The adapter parses only the bounded JSON numeric `/error/code` field and treats the documented code `80008` as rate limiting even when the HTTP status is different. HTTP `429` remains rate limiting even when its body is malformed. Provider error messages and response bodies are never exposed in diagnostics; undocumented numeric codes remain ordinary sanitized API errors.

Retry timing comes from a bounded numeric `Retry-After` header or the minimum `estimated_time_to_regain_access` value in an `X-Business-Use-Case-Usage` header. The BUC header is capped at 16 KiB, parsed as bounded JSON, and its parsed copy is zeroized after use; an absent or malformed value falls back to a one-second diagnostic delay on rate-limit errors. emo does not automatically retry sends. A caller must not automatically retry an ambiguous network, timeout, malformed-response, recipient-mismatch, or unconfirmed-status outcome because the provider may already have accepted the message; investigate and obtain explicit authorization before any manual retry.

## Privacy and operational limits

Message text exists only in daemon memory and the authorized send request. Transport diagnostics contain only bounded categories, HTTP status, a safe numeric Graph API error code, and retry timing, never the token, destination phone digits, response body, provider error text, or message body. The authorized send response contains the canonical target and provider message id. The generic daemon success log redacts WhatsApp destination phone numbers just as it redacts Messenger PSIDs. Meta and WhatsApp retain data independently under their own terms and retention policies; emo makes no claim about platform-side storage.

The adapter has no attachment support and no inbound history import. Free-form sends can be rejected by Meta when the recipient has not opted in or the customer-service window has closed; callers must not treat that rejection as delivery.

## Tests

Hermetic tests use a loopback-only mock HTTP server and synthetic fixtures. They verify the documented method, path, bearer authentication, JSON request shape, exact recipient authorization before transport, the official `messages[].id` success response without `message_status`, optional explicit `accepted`, explicit failed/held/paused and unknown status rejection, missing/invalid ids, exactly-one-message handling, top-level status contradictions, recipient metadata matching, malformed/oversized response rejection, confirmed code `80008` and HTTP `429` throttling, bounded BUC retry parsing, redacted diagnostics, canonical destinations, unsupported operations, client-side file rejection before file/IPC access, unconfirmed daemon outcomes recorded as `Failed`, destination log redaction, pending receive behavior, proxy isolation against synthetic environment settings, and no automatic retry after an unknown network outcome. No test uses real credentials or external network access.

## Official references

- WhatsApp Cloud API Messages API reference and response schema (`message_status` is optional): <https://developers.facebook.com/documentation/business-messaging/whatsapp/reference/whatsapp-business-phone-number/message-api>
- Meta's official WhatsApp Business Platform Postman collection, including the send-text request/response example: <https://www.postman.com/meta/whatsapp-business-platform/request/8gvd47s/send-text-message>
- WhatsApp webhook status payload schema (`statuses[].status`): <https://developers.facebook.com/documentation/business-messaging/whatsapp/reference/webhooks/whatsapp-incoming-webhook-payload>
- WhatsApp Business Platform overview: <https://developers.facebook.com/documentation/business-messaging/whatsapp/overview>
- WhatsApp Business Account reference: <https://developers.facebook.com/docs/graph-api/reference/whats-app-business-account/>
- WABA phone numbers: <https://developers.facebook.com/docs/graph-api/reference/whats-app-business-account/phone_numbers/>
- Cloud API phone-number registration: <https://developers.facebook.com/docs/graph-api/reference/whats-app-business-account-to-number-current-status/register/>
- Meta webhooks getting started, HTTPS verification, signatures, and delivery behavior: <https://developers.facebook.com/docs/graph-api/webhooks/getting-started>
