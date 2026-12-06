# ADR 0016: Complete the official Instagram DM slice over private ingress

- Status: Proposed
- Date: 2026-12-06
- Supersedes: [ADR 0015](0015-instagram-outbound-only.md)

## Context

[ADR 0015](0015-instagram-outbound-only.md) intentionally stopped at official outbound text because no Instagram inbound path had been approved. Closing the overall item there would omit documented official DM functionality, including inbound messages, replies, and attachments. The product constraints still forbid emo from creating a public listener, tunnel, VPS proxy, cloud relay, or poller, and still forbid persisting message bodies or secrets.

The existing shared webhook facility already provides a token-authenticated Unix-domain socket, bounded queues and dedupe, and per-connection acceptance handoff. Meta's official Instagram webhook API can therefore be used through an owner-controlled gateway that forwards original request bytes to that private ingress. This does not itself approve or provision a public gateway.

## Decision

Implement the official Instagram DM adapter slice for eligible professional accounts using Facebook Login for Business:

1. Preserve every outbound guarantee from ADR 0015: explicit Page id with no `me` alias, exact non-empty IGSID allowlist, explicit send authorization, environment-only credentials, zeroizing token storage, no proxy, no redirects, bounded HTTP, memory-only bodies, redacted diagnostics, and no automatic retry of ambiguous sends.
2. Make inbound default-disabled and fail-closed. Require an app secret, verify token, exact account ids, and explicit owner attestation that an owner-controlled gateway forwards to emo's private Unix socket. Do not add any configurable public bind. The gateway owns public HTTPS ingress and must preserve raw bytes and signatures.
3. Verify Meta's GET challenge and validate `X-Hub-Signature-256` HMAC-SHA256 over raw request bodies with constant-time comparison. Enforce strict content type, body size, account matching, timestamp, replay, dedupe, batch, and queue bounds. Reject malformed known events before advancing dedupe or queue state.
4. Normalize documented text/media messages, reply-to context, quick replies, story replies, postbacks, referrals, reactions, seen/read events, deletions, unsupported-message markers, and documented handoff/admin context into the core envelope and memory-only event model. Suppress and ACK echoes. ACK well-formed unsupported events only when truthfully representable or ignored; do not claim unsupported delivery receipts.
5. Extend outbound sends with reply-to only for an inbound message id actually accepted by the daemon for the same allowlisted IGSID. Keep reply mappings in bounded, TTL-limited, zeroizing memory and commit them only after acceptance. Queue pressure, rejection, or failure must not commit them.
6. Add official attachment upload/send only under separate explicit send authorization, exact recipient policy, `EMO_SEND_ROOT`, and memory-only bytes. Apply the stricter of configured and Meta per-type size limits. Do not download attachments; authorized inbound attachment receive exposes opaque metadata only. Attachment-only events with receive authorization off are ignored and ACKed; malformed attachment shapes still reject.
7. Add offline doctor feature readiness and truthful onboarding capabilities. Configuration validity and presence of secrets are not live authorization, gateway verification, or delivery guarantees.

## Consequences

- Inbound-only configuration is supported without unused outbound fields; outbound-only operation keeps receive disabled and remains responsive to shutdown.
- Owners must configure and operate Meta callbacks and their gateway separately. `EMO_INSTAGRAM_INGRESS_CONFIGURED=true` records an owner assertion, not an endpoint URL or runtime gateway probe.
- Public ingress is outside emo. If no owner-controlled gateway exists, inbound remains not-ready even though the private handler is implemented.
- Event ACKs occur after daemon/channel acceptance. A bounded queue can reject under pressure, and transient failures return a retryable failure. Replay/dedupe state must not advance for rejected or undeliverable events.
- Mid-less documented updates use a bounded fallback discriminator derived from request position and raw body digest. Provider-identified event ids remain stable across retries. Safe dedupe for mid-less retries depends on the gateway and Meta preserving request ordering; this residual limitation is documented rather than hidden.
- Text remains bounded to Meta's documented 1,000 characters and the adapter's 1,000-byte send ceiling. MP4 filename-only type inference cannot distinguish Meta's audio and video formats; delivery receipts, Business Login for Instagram, live authorization, and attachment downloads remain explicitly unsupported.
- Meta's current Instagram server-upload example is internally inconsistent about content type and `filedata`. The adapter uses the Graph multipart `message` plus `filedata` form and records provider acceptance as unverified until owner-side live validation.
- Tests use synthetic fixtures only and require neither real credentials nor network access. Hosted CI is the validation gate for this dispatched change; local configuration checks do not prove provider behavior.

See the [Instagram subsystem](../subsystems/emo-channel-instagram.md) for the event/feature matrix and official references.
