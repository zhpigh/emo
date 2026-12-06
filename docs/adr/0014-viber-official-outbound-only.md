# ADR 0014: Viber uses an official outbound-only slice

- Status: Proposed
- Date: 2026-12-06

## Context

Viber provides an official Bot API for account readiness and message sends. Normal Viber inbound delivery requires a public HTTPS webhook, but emo's public-ingress and cloud-relay work is paused. Adding a listener, tunnel, proxy, relay, or simulated receive would violate the current architecture and misrepresent readiness. The integration must preserve the resident-daemon model, outbound-only channel traffic, environment-only credentials, exact send authorization, references-only persistence, and memory-only message bodies.

## Decision

Implement Viber as an independent `emo-channel-viber` adapter using only the official `get_account_info` and `send_message` endpoints. Require an environment-supplied bot token, a bounded sender name, and a nonempty exact receiver allowlist. Perform readiness only after the daemon acquires its exclusive home lock, and fail sends closed until readiness succeeds. Support text sends to `user:<viber_user_id>` only; reject replies, files, downloads, broadcasts, and implicit recipients. Keep `next_event()` pending until shutdown so the daemon does not mistake the blocked inbound state for channel termination.

Do not register Viber with `emo-webhook`, call `set_webhook`, bind a public socket, add a tunnel/proxy/relay, parse callbacks, or claim receive capability. Document the owner-approved public HTTPS webhook, trusted CA, active account/bot, subscriber-id capture, mandatory events, and callback-signature prerequisites for a future inbound decision.

## Consequences

- Owners can configure explicitly authorized outbound text sends without waiting for an inbound design, but must obtain a commercial Viber bot and record subscribed user ids through approved platform flows.
- Readiness proves only that `get_account_info` accepted the bot credentials; it does not prove webhook availability, receiver subscription, or delivery.
- Public ingress remains paused and full Viber item completion remains blocked until the owner approves an inbound path.
- Automated tests use injected transports and hermetic loopback fixtures without credentials or external network access. No live Viber authorization or delivery is claimed.

See the [Viber subsystem](../subsystems/emo-channel-viber.md).
