# ADR 0016: WhatsApp Cloud addresses each contact by a scoped opaque reference

- Status: Accepted
- Date: 2026-12-09
- Supersedes the inbound half of [ADR 0013](0013-whatsapp-cloud-outbound-only.md)

## Context

ADR 0013 gave WhatsApp Cloud an outbound-only contract: an exact allowlist of
canonical `phone:<digits>` targets and an owner-operated inbound seam that
emitted opaque references. Two gaps followed from that shape.

First, the inbound seam produced one opaque reference but the outbound path
needed a canonical phone number. The reference was one-way, so the AI could
see that *someone* wrote but could not address *that person*. A single global
seam would also have meant one fixed target, not per-contact receive.

Second, the owner still had to write and operate a public HTTPS forwarder to
put Meta's callback on the internet. The documented contract asked the owner
to write one themselves.

Meta's official position constrains what is possible: WhatsApp Cloud inbound
delivery is a webhook push from Meta to a URL the business owns. There is no
polling API and no desktop-client path, so the public edge cannot be removed
from the design — only who operates it.

## Decision

### Per-contact identity

A verified inbound Meta message yields one **scoped opaque contact
reference**:

```
opaque_ref = "opaque_" + hex(HMAC-SHA256(app_secret,
                    "emo-whatsapp-contact-ref-v1" ‖ 0x00 ‖
                    connection_id ‖ 0x00 ‖ phone_number_id ‖ 0x00 ‖ from))
```

The reference is derived from the Meta `from` field and scoped by **both** the
webhook connection id and the connected phone-number id. Two people messaging
the same business number therefore get two different references, the same
person messaging again gets the same reference, and the same person messaging
a *different* connected business number gets a different reference — so one
account can never route a send to a contact learned on another account.

Stability: the reference depends only on stable inputs, so it survives a
gateway restart and a daemon reconnect. It does not survive a change of the
Meta app secret or of the connected phone-number id, because those are
derivation inputs.

### The reverse mapping is memory-only

The reference is one-way, so a reverse mapping from reference to canonical
destination is required for a reply. That mapping lives in
`emo-channel-whatsapp`'s `ContactRegistry`, keyed by
`(connection_id, phone_number_id, opaque_contact_ref)`.

The registry is **memory-only**. There is no persistence path at all: no
serialization, no file, no store column, no cache. The mapping is therefore
one-way-at-rest in the strongest sense — there is nothing at rest. A daemon
restart loses it; the reference remains computable, but the daemon does not
know the destination behind it until that contact writes again. The phone
number is held in a `zeroize::Zeroizing<String>` so it does not linger in
ordinary heap memory after the mapping is dropped.

The mapping is wiped in three ways: the daemon clears the registry on
shutdown, an entry whose customer-service window has closed no longer
resolves and is evicted on the next inbound, and `clear()` drops every
mapping at once.

### The customer-service window

Meta permits free-form business messages to a user for 24 hours after that
user last wrote. The window is computed from the **real inbound timestamp the
adapter already holds** (`occurred_at` from Meta's message), never from a
clock started at send time. Outside the window Meta requires an approved
message template; templates are **not implemented** in this slice, so the send
fails closed with a message that names the missing template. An unknown
reference is never sendable at all.

### One explicit approval per send

Every WhatsApp send goes through the existing `SendApprovalChannel` seam. The
approval binds the **canonical destination** and the **body hash**, is
single-use, and expires in five minutes. It is consumed before any network
I/O. The adapter's own `send_text` always refuses with
`SendConfirmationRequired`, so even a caller that bypassed the daemon's
approval check could not reach the provider.

The opaque reference is the **send destination**: the owner runs
`emo send --channel whatsapp --to <opaque-contact-ref>`. The AI never sees or
handles a phone number. The daemon resolves the reference in memory and
applies the generic conversation policy to the *resolved* target, so the
owner allowlist stays the outer gate.

The canonical target stays inside the adapter. The send preview, the sent
reference, the outbound task fact, and every daemon log line name the contact
by its opaque reference; none of them carries the phone number. The number
reaches exactly two places: the transport request body that Meta requires, and
the memory-only registry.

### The owner-operated gateway is a separate process

`emo whatsapp gateway` starts a **separate** process. It is not the daemon
and it never becomes one.

- It binds a **loopback** TLS listener only. A public bind would make emo the
  operator of a public listener, which the product boundary forbids. The
  configuration refuses a non-loopback address.
- It verifies Meta's `X-Hub-Signature-256` over the untouched raw body before
  forwarding, so a forged callback never reaches the daemon.
- It forwards the original method, the complete query string, the untouched
  body bytes, and the signature header to the daemon's private `0600` Unix
  socket, injecting the local forwarder token as an additional header.
- It writes no body, phone number, token, cookie, or query value anywhere.
  Its diagnostics are metadata only.
- It never launches a tunnel, never registers a webhook with Meta, never
  manages DNS or certificates, and never owns public infrastructure. A
  `cloudflared` recipe is documentation only.

The daemon keeps its private Unix socket and opens **no** TCP listener at
all. The two processes are separate: the gateway crate links no channel
adapter, no store, and no daemon internals.

### The doctor reports metadata only

`emo whatsapp doctor` verifies the owner's configuration end to end: the app
token is present, the phone-number id is bound, the signature secret is
present, the verify token is present, the local forwarder token is present,
the outbound authorization is explicit, and the recipient allowlist is
non-empty. With `--callback-url` it also sends one **synthetic** GET
challenge and checks that the callback echoes it exactly. It prints no secret
value, no phone number, and no message body.

## Consequences

- The AI can receive from many different people and address any of them by
  reference, without ever handling a phone number.
- The reference is stable across restarts and reconnects, but the *mapping*
  is not: after a daemon restart the contact must write again before a reply
  can be addressed to them. This is the cost of never persisting the
  mapping.
- A send outside the 24-hour window fails closed rather than attempting a
  free-form send Meta would reject, and templates remain unimplemented.
- The owner still operates the public edge. The repository now supplies the
  gateway process so the owner does not have to write one, but emo still does
  not own a public listener, a tunnel, a VPS, or a relay.
- The MCP surface for WhatsApp is start/status only, and a WhatsApp send over
  MCP fails closed to the human-confirmed CLI flow, so a one-time
  confirmation code never reaches a harness.
- Live Meta behavior — token validity, business verification, phone-number
  status, subscription delivery, template approval, and delivery itself —
  remains unverified by this implementation.

See the [WhatsApp Cloud subsystem](../subsystems/emo-channel-whatsapp.md), the
[local webhook gateway boundary](../channels/local-webhook-gateway.md), and the
[channel capability matrix](../channel-capability-matrix.md).
