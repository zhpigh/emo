# ADR 0022: WhatsApp Cloud uses a user-owned inbound gateway

- Status: Accepted for the first-stage offline contract; the inbound half is
  superseded by [ADR 0016](0016-whatsapp-per-contact-opaque-reference.md)
- Date: 2026-12-08

> **Superseded in part.** ADR 0016 replaces the outbound-only inbound seam with
> per-contact addressing: an inbound message now yields a scoped opaque contact
> reference, the daemon resolves it in memory, and every send is bound to one
> explicit single-use approval. It also supplies the owner-operated gateway as
> a separate loopback-only process. Everything else here — the send-response
> contract, the rate-limit classification, the fail-closed outcomes, and the
> ban on public listeners, tunnels, proxies, and cloud relays — still stands.

## Context

WhatsApp Business Platform Cloud API supports official outbound messages through the Graph API, while inbound delivery requires Meta to send webhooks to a public HTTPS callback. `emo` must not own that public edge, tunnel, VPS proxy, relay, or cloud endpoint. The owner-operated callback may verify Meta's challenge/signature and forward over the existing private Unix ingress. emo also forbids message-body persistence, requires explicit send authorization, and keeps credentials in daemon environment variables only.

## Decision

Implement an independent `emo-channel-whatsapp` adapter with channel id `whatsapp` and display name `WhatsApp Cloud`. Support only explicitly authorized free-form text sends through the official pinned `https://graph.facebook.com` Graph API endpoint. Validate a daemon-provided access token, phone-number id, canonical Graph API version, bounded non-empty exact recipient allowlist, and explicit send authorization without making a live readiness request. Require canonical `phone:<8-15 decimal digits>` destinations that exactly match `EMO_WHATSAPP_ALLOWED_RECIPIENTS`, enforce `EMO_WHATSAPP_SEND_AUTHORIZED=true` before transport, and reuse the daemon's existing send policy as an additional boundary. Credentials alone must never enable unrestricted sends.

A local sent result requires the official send response shape: `messaging_product: "whatsapp"`, exactly one `messages[]` object containing a valid id, and matching recipient metadata when supplied. The ordinary successful send schema makes `message_status` optional, so absence is accepted; if present, only `"accepted"` is accepted. Explicit `"failed"` is reported as not accepted; held, paused, null, non-string, and unknown values leave acceptance unconfirmed and never produce `SentRef`. An unexpected top-level `message_status` is rejected and can never override or mask the message object status. Webhook delivery statuses are a separate schema (`statuses[].status`: sent, delivered, read, failed), not the send response. Parse only bounded numeric Graph API error codes, classify the documented `80008` code and HTTP `429` as rate limiting, leave undocumented numeric codes unclassified, disable environment-configured proxies, and never automatically retry an ambiguous send.

Expose outbound text through the same exact allowlist and explicit authorization. Inbound capability is exposed only through a ready `whatsapp` webhook connection profile; the direct channel `next_event` remains pending because inbound arrives through the shared private ingress. Reject reply references, attachments, and downloads. Disable auto-reply, forwarding, polling, public listeners, tunnels, proxies, cloud relays, personal-account access, and live-account tests.

The first-stage inbound seam is implemented behind `emo-webhook`: a registered `whatsapp` connection enables GET challenge handling and POST raw-body HMAC verification, strict single-text parsing, five-minute timestamp validation, opaque references, bounded memory-only forwarding, and message-id deduplication. The public HTTPS callback, TLS certificate, WABA subscription, gateway implementation, and live account verification remain owner-operated and are not claimed by offline tests.

## Consequences

- Owners can use the official Cloud API for authorized outbound text messages once they supply valid Meta-side configuration, an exact recipient allowlist, and explicit local send authorization.
- Configuration readiness is explicitly local and does not claim live authorization or delivery.
- Ambiguous provider outcomes fail closed rather than risking duplicate sends through automatic retries.
- Meta may reject free-form messages outside its customer-service rules; templates are not implemented.
- Hosted CI provides the heavy validation path while local work remains limited to lightweight static checks.
- Automated tests use synthetic fixtures and a loopback-only mock server without credentials or external network access.

See the [WhatsApp Cloud subsystem](../subsystems/emo-channel-whatsapp.md) and [channel capability matrix](../channel-capability-matrix.md).
