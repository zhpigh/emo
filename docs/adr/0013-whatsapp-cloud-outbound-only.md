# ADR 0013: WhatsApp Cloud is outbound-only until inbound ingress is approved

- Status: Proposed
- Date: 2026-12-06

## Context

WhatsApp Business Platform Cloud API supports official outbound messages through the Graph API, but normal inbound delivery requires Meta to send webhooks to a public HTTPS callback. The owner has paused public ingress and all cloud relays. Adding a public listener, tunnel, VPS proxy, relay, or simulated receive path would violate the current product boundary. emo also forbids message-body persistence, requires explicit send authorization, and keeps credentials in daemon environment variables only.

## Decision

Implement an independent `emo-channel-whatsapp` adapter with channel id `whatsapp` and display name `WhatsApp Cloud`. Support only explicitly authorized free-form text sends through the official pinned `https://graph.facebook.com` Graph API endpoint. Validate a daemon-provided access token, phone-number id, canonical Graph API version, bounded non-empty exact recipient allowlist, and explicit send authorization without making a live readiness request. Require canonical `phone:<8-15 decimal digits>` destinations that exactly match `EMO_WHATSAPP_ALLOWED_RECIPIENTS`, enforce `EMO_WHATSAPP_SEND_AUTHORIZED=true` before transport, and reuse the daemon's existing send policy as an additional boundary. Credentials alone must never enable unrestricted sends.

A local sent result requires the official send response shape: `messaging_product: "whatsapp"`, exactly one `messages[]` object containing a valid id, and matching recipient metadata when supplied. The ordinary successful send schema makes `message_status` optional, so absence is accepted; if present, only `"accepted"` is accepted. Explicit `"failed"` is reported as not accepted; held, paused, null, non-string, and unknown values leave acceptance unconfirmed and never produce `SentRef`. An unexpected top-level `message_status` is rejected and can never override or mask the message object status. Webhook delivery statuses are a separate schema (`statuses[].status`: sent, delivered, read, failed), not the send response. Parse only bounded numeric Graph API error codes, classify the documented `80008` code and HTTP `429` as rate limiting, leave undocumented numeric codes unclassified, disable environment-configured proxies, and never automatically retry an ambiguous send.

Expose `receive: false`, `send_text: true`, `send_file: false`, and `download: false`. Keep `next_event` pending instead of terminating the daemon event pump or fabricating events. Reject reply references while inbound is disabled. Disable attachments, auto-reply, forwarding, polling, public listeners, tunnels, proxies, cloud relays, personal-account access, and live-account tests.

Document the complete WABA, business phone-number, app/token, recipient opt-in, public HTTPS callback, verification challenge, signature, subscription, retry, and deduplication prerequisites for a future inbound decision. Full item completion remains blocked until the owner approves an inbound architecture.

## Consequences

- Owners can use the official Cloud API for authorized outbound text messages once they supply valid Meta-side configuration, an exact recipient allowlist, and explicit local send authorization.
- Configuration readiness is explicitly local and does not claim live authorization or delivery.
- Ambiguous provider outcomes fail closed rather than risking duplicate sends through automatic retries.
- Meta may reject free-form messages outside its customer-service rules; templates are not implemented.
- Hosted CI provides the heavy validation path while local work remains limited to lightweight static checks.
- Automated tests use synthetic fixtures and a loopback-only mock server without credentials or external network access.

See the [WhatsApp Cloud subsystem](../subsystems/emo-channel-whatsapp.md) and [channel capability matrix](../channel-capability-matrix.md).
