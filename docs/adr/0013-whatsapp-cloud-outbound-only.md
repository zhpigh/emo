# ADR 0013: WhatsApp Cloud is outbound-only until inbound ingress is approved

- Status: Proposed
- Date: 2026-12-06

## Context

WhatsApp Business Platform Cloud API supports official outbound messages through the Graph API, but normal inbound delivery requires Meta to send webhooks to a public HTTPS callback. The owner has paused public ingress and all cloud relays. Adding a public listener, tunnel, VPS proxy, relay, or simulated receive path would violate the current product boundary. emo also forbids message-body persistence, requires explicit send authorization, and keeps credentials in daemon environment variables only.

## Decision

Implement an independent `emo-channel-whatsapp` adapter with channel id `whatsapp` and display name `WhatsApp Cloud`. Support only explicitly authorized free-form text sends through the official pinned `https://graph.facebook.com` Graph API endpoint. Validate a daemon-provided access token, phone-number id, and canonical Graph API version without making a live readiness request. Require canonical `phone:<8-15 decimal digits>` destinations and reuse the daemon's existing send policy.

Expose `receive: false`, `send_text: true`, `send_file: false`, and `download: false`. Keep `next_event` pending instead of terminating the daemon event pump or fabricating events. Reject reply references while inbound is disabled. Disable attachments, auto-reply, forwarding, polling, public listeners, tunnels, proxies, cloud relays, personal-account access, and live-account tests.

Document the complete WABA, business phone-number, app/token, recipient opt-in, public HTTPS callback, verification challenge, signature, subscription, retry, and deduplication prerequisites for a future inbound decision. Full item completion remains blocked until the owner approves an inbound architecture.

## Consequences

- Owners can use the official Cloud API for authorized outbound text messages once they supply valid Meta-side configuration.
- Configuration readiness is explicitly local and does not claim live authorization or delivery.
- Meta may reject free-form messages outside its customer-service rules; templates are not implemented.
- Hosted CI provides the heavy validation path while local work remains limited to lightweight static checks.
- Automated tests use synthetic fixtures and a loopback-only mock server without credentials or external network access.

See the [WhatsApp Cloud subsystem](../subsystems/emo-channel-whatsapp.md) and [channel capability matrix](../channel-capability-matrix.md).
