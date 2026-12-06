# ADR 0015: Instagram Messaging is outbound-only until an inbound path is approved

- Status: Superseded by [ADR 0016](0016-instagram-official-dm-slice.md)
- Date: 2026-12-06

> This ADR records the original outbound-only decision. The complete official DM slice, including private-ingress inbound, replies, and attachment sends, is decided by ADR 0016.

## Context

The Instagram Messaging API provides an official route for eligible professional accounts, but this repository's direct-channel model is outbound-connected and has no approved inbound path for Instagram. A webhook callback would need an explicitly approved and operated ingress path; adding a public listener, tunnel, VPS proxy, cloud relay, or pretending that a pending event source provides receive would violate current product constraints. Sending also requires account/Page linkage, app permissions, eligible recipient interaction, and explicit send authorization.

## Decision

Implement only the narrow official outbound slice using Facebook Login for Business for an Instagram professional account linked to a Facebook Page. Use the fixed official `graph.facebook.com` origin, an explicit Page id and Page access token from environment variables, a mandatory non-empty IGSID recipient allowlist, and explicit owner send authorization through `EMO_INSTAGRAM_SEND_AUTHORIZED=true`. Missing, false, or malformed authorization disables sending at both channel and transport layers and is reflected in capabilities/readiness. A shared validator rejects the Graph API `me` Page alias in runtime configuration, transport, and offline doctor, and the transport rejects a Page id different from the configured Page before network I/O. Raw token decode buffers are wiped on success and failure, and validated tokens are zeroized before fallible Page or recipient validation. Support text sends only to `igsid:<id>`. Reject replies, attachments, downloads, and any unsupported destination. Disable redirects and environment/system proxies, bound responses, redact diagnostics, do not automatically retry ambiguous sends, and keep message bodies memory-only and out of logs and persistence.

Because initialization is offline and performs no Meta authorization or reachability check, the generic `ChannelInfo.connected` flag remains `false`; local configuration is not a live readiness claim.

Receive remains unavailable: `EventSource::next_event()` is pending and onboarding reports `receive: false`. The documentation may record Meta's app, webhook, permission, and App Review prerequisites, but no inbound mechanism is implemented or claimed. The overall Instagram item remains blocked until an owner-approved inbound path exists.

## Consequences

- Owners must supply and protect app/account configuration, verify current permission naming and access in Meta's app console, establish Page linkage, and curate the explicit IGSID allowlist.
- The allowlist is an adapter-level safety gate, not proof of per-send operator confirmation or platform authorization. The global daemon policy remains in force; automatic reply, forwarding, telemetry, and attachments remain off.
- The adapter enforces the current official send-page text bound (1,000 UTF-8 bytes), but owners must re-check Meta documentation for version and policy changes. No live account calls or credential-dependent tests are part of this implementation.
- Full channel completion requires a separate owner decision and review of an approved inbound design; no public ingress or relay may be inferred from this decision.

See the [Instagram subsystem](../subsystems/emo-channel-instagram.md).
