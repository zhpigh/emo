# emo-channel-whatsapp

Official WhatsApp Business Platform Cloud API adapter (`whatsapp`, display name `WhatsApp Cloud`) for per-contact inbound events and explicitly authorized per-send outbound text. The daemon owns the channel and the private ingress; `emo-cli` and `emo-mcp` remain stateless clients over the local Unix socket. The public HTTPS callback is always user-owned and outside emo: `emo whatsapp gateway` is a **separate process** that binds loopback only and forwards untouched requests to the daemon's private socket. See [ADR 0016](../adr/0016-whatsapp-per-contact-opaque-reference.md), [ADR 0022](../adr/0022-whatsapp-cloud-outbound-only.md), and the [channel capability matrix](../channel-capability-matrix.md).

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
- Inbound messages are addressed **per contact**, not per channel. Each verified text message derives one scoped opaque contact reference from the Meta `from` field, scoped by the webhook connection id AND the connected phone-number id. Two different people produce two different references; the same person produces the SAME reference; the same person on a different connected business number produces a different reference, so one account can never route a send to a contact learned on another account.
- The reference derivation is `HMAC-SHA256(app_secret, "emo-whatsapp-contact-ref-v1" ‖ 0x00 ‖ connection_id ‖ 0x00 ‖ phone_number_id ‖ 0x00 ‖ from)`. It depends only on stable inputs, so it survives a gateway restart and a daemon reconnect. It does not survive a change of the Meta app secret or of the connected phone-number id, because those are derivation inputs.
- The reverse mapping from a reference back to the canonical `phone:<digits>` target lives in a **memory-only** `ContactRegistry` keyed by `(connection_id, phone_number_id, opaque_contact_ref)`. There is no persistence path at all: no serialization, no file, no store column, no cache. A daemon restart loses the mapping; the reference is still computable, but the daemon does not know the destination behind it until that contact writes again. The phone number is held in a `zeroize::Zeroizing<String>`.
- The customer-service window is computed from the **real inbound timestamp the adapter already holds** (Meta's message timestamp), never from a clock started at send time. Outside the window a send fails closed with a message naming the approved message template that this slice does not implement. An unknown reference is never sendable.
- Every WhatsApp send is an explicit single-use approval bound to the **canonical destination and the body hash**, expiring in five minutes and consumed before any network I/O. The adapter's own `send_text` always refuses with `SendConfirmationRequired`, so even a caller that bypassed the daemon's approval check cannot reach the provider.
- The opaque reference is the send destination. `emo send --channel whatsapp --to <opaque-contact-ref>` works, and the daemon resolves the reference in memory and applies the generic conversation policy to the RESOLVED target, so the owner allowlist stays the outer gate. The AI never sees or handles a phone number.
- **Every** outbound leg resolves the reference first and judges the resolved target: the preparation leg, the confirmed-send leg, and the direct-send leg. The direct leg resolves too, so a channel that requires an explicit confirmation still refuses a direct send *after* the reference was resolved — a reference that is unknown, or a contact whose customer-service window has closed, fails closed with the same clear message on every leg rather than slipping through as an "unlisted conversation". The reference itself is never matched against the allowlist: `EMO_ALLOWED_CONVERSATIONS` names canonical targets, so an allowlist configured for any other channel would otherwise refuse every WhatsApp send.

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

## Owner checklist: what the owner does in the Meta developer console

This is the exact list to hand the owner for the real run. Steps 1–8 are the
owner's Meta-side work; steps 9–12 are the owner's local work; steps 13–15
are what the second account does.

**Meta developer console**

1. **Create the business assets.** In Business Manager, create a Business
   portfolio and a Business Account. Under **Business settings → Accounts →
   WhatsApp Business Accounts**, create a WhatsApp Business Account (WABA)
   and record its WABA id.
2. **Register the business phone number.** Under the WABA's **Phone numbers**,
   add the business number and complete the official Cloud API registration
   flow, including the two-step verification PIN. Record the **phone-number
   id** — this is the value `EMO_WHATSAPP_PHONE_NUMBER_ID` expects, and it is
   also the `platform_identity` the connection profile must bind.
3. **Create the app.** In the App Dashboard, create a Business app and add the
   **WhatsApp** product. Record the **App Secret** — this is
   `EMO_WHATSAPP_APP_SECRET`, the key the raw-body HMAC uses.
4. **Authorize the token.** Generate a token with the official
   `whatsapp_business_messaging` permission scoped to the exact phone-number
   id from step 2 (plus any management permissions the chosen setup flow
   requires). This is `EMO_WHATSAPP_ACCESS_TOKEN`.
5. **Create the verify token.** Choose a random local string that is NOT a
   credential. This is `EMO_WHATSAPP_VERIFY_TOKEN`; Meta echoes it back in
   the GET challenge, and emo compares it in memory.
6. **Point the callback at the owner's public edge.** Under **WhatsApp →
   Configuration → Webhooks**, set the **Callback URL** to the owner's own
   public HTTPS URL that forwards to `https://127.0.0.1:8443/whatsapp` (for
   example `https://<owner-edge>/whatsapp`). Subscribe to the **`messages`**
   field. Do not subscribe to `history` unless the owner also wants those
   events, which this slice ignores.
7. **Complete the challenge.** Click **Verify and Save**. Meta issues a GET
   challenge; the owner's edge forwards it and emo answers with the exact
   challenge value. A wrong `hub.verify_token` is refused with `401`.
8. **Pick the sending identity.** Meta's test number is fine for a first run;
   a production number must be registered per step 2.

**Owner's local work**

9. **Set the daemon environment** (never in the repository):
   `EMO_WHATSAPP_ACCESS_TOKEN`, `EMO_WHATSAPP_PHONE_NUMBER_ID`,
   `EMO_WHATSAPP_ALLOWED_RECIPIENTS` (comma-separated canonical
   `phone:<digits>` targets), `EMO_WHATSAPP_SEND_AUTHORIZED=true`,
   `EMO_WHATSAPP_APP_SECRET`, `EMO_WHATSAPP_VERIFY_TOKEN`,
   `EMO_WEBHOOK_GATEWAY_TOKEN` (a random local forwarder token), and
   `EMO_WEBHOOK_CONNECTIONS_JSON` with the `whatsapp` profile whose
   `platform_identity` equals the phone-number id from step 2 and whose
   `signing_secret_env` is `EMO_WHATSAPP_APP_SECRET`.
10. **Run the owner-operated edge.** Start the reverse proxy or tunnel the
    owner operates, then `emo whatsapp gateway --certificate ... --private-key
    ... --connection-id ...`. The connection id is required and has no
    default; it must equal the `connection_id` of the profile in
    `EMO_WEBHOOK_CONNECTIONS_JSON` (`wa-main` in the example above). The
    daemon itself stays on its private Unix socket and opens no TCP
    port.
11. **Verify the configuration.** `emo whatsapp doctor --callback-url
    https://<owner-edge>/whatsapp` checks presence and shape, then sends one
    synthetic challenge and confirms the callback echoes it exactly.
12. **Confirm the round trip.** A second WhatsApp account writes to the
    business number; the daemon's inbound ring shows one message from that
    person, addressed by an opaque contact reference.

**What the second account does**

13. The second account messages the **business number** (not the test
    number). It is the *customer* in the Cloud API model.
14. It sends a plain text message. Media, reactions, and interactive types
    are counted as ignored metadata by design.
15. Within 24 hours of that message, the owner can approve a free-form reply
    to that contact. After 24 hours the send fails closed, because Meta
    requires an approved message template and templates are not implemented.

Live token validity, business verification, phone-number status, template
approval, subscription delivery, and delivery itself have **not** been
verified by this implementation.

## Exact inbound contract and user-owned gateway

Meta sends Cloud API webhooks to a callback URL, so the owner must operate the public edge. `emo` does **not** host that edge or provide a relay, tunnel, VPS, or cloud intermediary. The supported path is:

```text
Meta HTTPS callback -> owner's HTTPS edge (reverse proxy or tunnel they run)
  -> emo whatsapp gateway (separate process; loopback TLS; raw-body HMAC)
  -> emo-webhook private 0600 Unix socket (bounded queue/dedup)
  -> daemon memory ring/subscribers
```

The gateway process is supplied by the repository, but the public edge above it
is not. See [the gateway subsystem](emo-whatsapp-gateway.md).

The owner-operated edge and gateway must:

- expose a publicly reachable **HTTPS** callback with a valid CA-issued TLS certificate;
- answer Meta's GET challenge only when `hub.mode=subscribe` and `hub.verify_token` equals the owner secret, returning the exact challenge;
- verify `X-Hub-Signature-256` as SHA-256 HMAC over the untouched raw body using the Meta app secret, with constant-time comparison;
- forward the untouched body, original method/path, and signature header to the private socket with `X-Emo-Gateway-Token`; do not log or spool body bytes;
- ACK Meta only after the private forwarder receives `2xx` acceptance. Retry/backpressure (`429`/`503`) must remain retryable; unauthorized, malformed, unknown, stale, duplicate, and oversized events must not be acknowledged as newly accepted;
- configure the WABA webhook subscription for the `messages` field. The emo adapter forwards bounded batches of text message events and ignores, per item and without forwarding, status callbacks, error notices, non-text messages, changes for other subscribed fields, messages outside the five-minute replay window, and repeated message ids. A `messages` change must match the configured phone-number id. Malformed structure, signature failure, phone-number mismatch, and batch limits still reject the whole request.

The private socket path is printed by the daemon and lives under its `0700` run directory with `0600` permissions. The adapter verifies the Meta signature again as defense in depth. Its event id is an HMAC-derived opaque reference, so raw WhatsApp ids and phone numbers never enter the envelope or logs; the body exists only in bounded memory. `emo-webhook` commits deduplication only after daemon acceptance, so a failed acceptance can be retried while a committed duplicate is acknowledged without republishing.

No Meta credentials are requested or stored by the repository. Live Meta callback and account verification remain outside offline evidence.

## The owner-operated gateway (`emo whatsapp gateway`)

The public edge is a **separate process**, not the daemon. `emo whatsapp gateway` starts it in the foreground and returns only when the owner stops it. It never becomes a resident service, never forks into the background, and never registers itself anywhere.

- It binds a **loopback** TLS listener only. A non-loopback bind is refused by the configuration, so emo never becomes the operator of a public listener. The owner reaches it through their own edge: a reverse proxy they operate, a tunnel they start, or a host-level port forward.
- It verifies Meta's `X-Hub-Signature-256` over the untouched raw body before forwarding, so a forged callback never reaches the daemon.
- It forwards the original method, the complete query string, the untouched body bytes, and the signature header to the daemon's private `0600` Unix socket, injecting `X-Emo-Gateway-Token` as an additional header. The body is byte-for-byte identical, so Meta's raw-body signature still verifies at the daemon.
- It writes no body, phone number, token, cookie, or query value anywhere. Its diagnostics are metadata only: method, status, byte count.
- It never launches a tunnel, never registers a webhook with Meta, never manages DNS or certificates, and never owns public infrastructure. A `cloudflared` recipe is **documentation only** and is never started automatically.

```sh
# The daemon must be running; it prints the private socket path.
export EMO_WEBHOOK_GATEWAY_TOKEN='the-same-token-the-daemon-uses'
export EMO_WHATSAPP_APP_SECRET='the-meta-app-secret'

emo whatsapp gateway \
  --certificate /path/to/fullchain.pem \
  --private-key /path/to/privkey.pem \
  --public-path /whatsapp \
  --port 8443 \
  --connection-id wa-main
```

The owner then points the Meta webhook callback at their own public edge, which forwards to `https://127.0.0.1:8443/whatsapp`. The daemon-side route is `/v1/webhooks/whatsapp/<connection-id>`.

A `cloudflared` recipe for owners who prefer a tunnel:

```sh
# The owner starts this themselves. emo never runs it.
cloudflared tunnel --url https://127.0.0.1:8443
```

This is documentation only: `emo` neither invokes `cloudflared` nor offers a `--tunnel` flag, and the tunnel's public hostname is the owner's to manage and to trust.

## The configuration doctor (`emo whatsapp doctor`)

`emo whatsapp doctor` verifies the owner's configuration end to end and prints **metadata only**: no secret value, no phone number, no message body. It checks that the app token is present, the phone-number id is bound, the signature secret is present, the verify token is present, the local forwarder token is present, the outbound authorization is explicitly true, and the recipient allowlist is non-empty.

With `--callback-url https://<owner-edge>/whatsapp` it additionally sends one **synthetic** GET challenge and checks that the callback echoes the exact challenge value. The synthetic request carries no message body.

```sh
emo whatsapp doctor
emo whatsapp doctor --callback-url https://<owner-edge>/whatsapp
```

The doctor verifies local configuration and the owner's own callback path. It does not check Meta's account state, business verification, phone-number status, subscription delivery, template approval, or delivery itself; those remain **unverified**.

## Per-contact addressing in practice

```sh
# 1. A person writes to the business number. emo records the contact in memory.
# 2. The AI sees the opaque reference in the inbound envelope and never the
#    phone number. It asks the owner to approve a reply.
# 3. The owner approves this exact contact, destination, and body:
emo send --channel whatsapp --to <opaque-contact-ref> --text-stdin
#    -> approval_pending: review the preview, then repeat the command with
#       its approval_id and confirmation_code
emo send --channel whatsapp --to <opaque-contact-ref> --text-stdin \
  --approval-id <approval-id> --confirmation-code <code>
```

The AI can never mint that confirmation. Over MCP, a WhatsApp send fails closed to this CLI flow, and the MCP WhatsApp surface is `whatsapp_gateway_start` / `whatsapp_gateway_status` only — no token, no body, no confirmation code.

## Rate limits and ambiguous outcomes

Graph API throttling is not limited to HTTP `429`. The adapter parses only the bounded JSON numeric `/error/code` field and treats the documented code `80008` as rate limiting even when the HTTP status is different. HTTP `429` remains rate limiting even when its body is malformed. Provider error messages and response bodies are never exposed in diagnostics; undocumented numeric codes remain ordinary sanitized API errors.

Retry timing comes from a bounded numeric `Retry-After` header or the minimum `estimated_time_to_regain_access` value in an `X-Business-Use-Case-Usage` header. The BUC header is capped at 16 KiB, parsed as bounded JSON, and its parsed copy is zeroized after use; an absent or malformed value falls back to a one-second diagnostic delay on rate-limit errors. emo does not automatically retry sends. A caller must not automatically retry an ambiguous network, timeout, malformed-success-response, recipient-mismatch, or unconfirmed-status outcome because the provider may already have accepted the message; investigate and obtain explicit authorization before any manual retry. Malformed input before submission remains a local validation error, not an ambiguous delivery result.

## Privacy and operational limits

Message text exists only in daemon memory and the authorized send request. Transport diagnostics contain only bounded categories, HTTP status, a safe numeric Graph API error code, and retry timing, never the token, destination phone digits, response body, provider error text, or message body. The authorized send response names the contact by its scoped opaque reference and reports the provider message id; it never carries the canonical target. The generic daemon success log redacts WhatsApp destination phone numbers just as it redacts Messenger PSIDs. Meta and WhatsApp retain data independently under their own terms and retention policies; emo makes no claim about platform-side storage.

The adapter has no attachment support and no inbound history import. Free-form sends can be rejected by Meta when the recipient has not opted in or the customer-service window has closed; callers must not treat that rejection as delivery.

The contact registry is the one place in this slice where a phone number is held in a form that is not derivable from the opaque reference alone. That mapping is memory-only, is never serialized, never written to a file, never placed in a task fact, never logged, and never crosses IPC: the daemon resolves it internally and only the canonical target it resolved is passed to the adapter's approval check. It is therefore outside the "message bodies are never persisted" boundary in the narrow sense that it holds a destination rather than a body — but it holds no message content, and it is wiped when the daemon exits or the entry's customer-service window closes. The registry's `Debug` render shows only a contact count.

### Where the registry lives, and how it is cleared

The registry is one `Arc<ContactRegistry>` owned by the daemon process and
shared with the two components that need it: the webhook adapter, which
writes into it after a message passes signature verification, and the send
path, which reads from it. There is no second copy and no on-disk form. The
daemon's `main.rs` constructs it once and passes the same `Arc` to the
adapter and to the channel.

It is cleared in three ways:

- **Daemon exit.** The `Arc` is dropped with the process. Nothing survives.
- **Window expiry.** An entry whose customer-service window has closed no
  longer resolves. The next inbound evicts every expired entry, so the
  registry does not accumulate contacts that can no longer be replied to.
- **Explicit.** `ContactRegistry::clear()` drops every mapping. It is used
  when a connection is disabled or the daemon shuts down.

The registry is bounded at 4096 entries. A full registry is not a reason to
drop a valid inbound message: the message is still delivered, only the reply
target cannot be resolved until the registry has room.

### Privacy self-proof

**Message bodies never reach disk.** A body exists only in daemon memory and
in the authorized send request. It is held in `SecretBytes` and in
`zeroize::Zeroizing` buffers, is never serialized, never logged, never
placed in a task fact, and never written to a test artifact. The store holds
task *facts* — references, sizes, statuses, timestamps — and no body column
exists; this slice adds no column and changes no schema. The gateway holds
the body only for the duration of one forward, in a zeroizing buffer, and
writes no file.

**What, if anything, is written.** The opaque contact reference, the channel
id, the message id, the size, and the status — all references and metadata.
The reference is a keyed digest: it is derived from the Meta app secret, so
it is not reversible into the phone number by anyone without that secret,
and it is not correlatable across accounts.

**Is a contact id inside the "bodies are not persisted" boundary?** The
canonical phone number is not persisted anywhere, so it is not a persistence
exception at all — it exists only in daemon memory and in the one transport
request Meta requires. The opaque reference *is* persisted, in the task fact,
but a reference is not a body: it identifies a conversation without carrying
its content. The registry's reverse mapping is never persisted, which is
strictly stronger than encrypting it at rest; the trade-off is that a daemon
restart loses the mapping, so a contact must write again before a reply can
be addressed to them.

**Does it need extra protection?** The mapping is the one secret-like value
this slice holds that is not derivable from what the owner already has, so it
gets the protection that is available without persistence: memory-only
storage, a zeroizing owner so it does not linger in ordinary heap memory, a
bounded size, a bounded lifetime, and no logging. It is never written to the
repository, to a cache, to a task fact, to a log, or over IPC.

The canonical target stays inside the adapter. Neither the send preview, nor the sent reference, nor the outbound task fact, nor any daemon log line carries it: all of them name the contact by its scoped opaque reference. The phone number reaches exactly two places — the transport request body, which Meta requires, and the in-memory registry.

## Class sweep: contact identity exposure

Every place a WhatsApp contact could have leaked its identity, and what this
slice does about it. "Contact id" below means the Meta `from` field, the
canonical `phone:<digits>` target, and anything derived from either.

| Surface | Contact id? | Disposition |
| --- | --- | --- |
| `crates/emo-channel-whatsapp/src/inbound.rs` — inbound envelope | No | `sender_ref` and `conversation_ref` are both the scoped opaque reference. The raw `from` never enters the envelope, the ring, or a task fact. |
| `crates/emo-channel-whatsapp/src/contacts.rs` — the registry | Yes, in memory only | The one place the canonical target exists outside the adapter. Memory-only, zeroizing, never serialized. |
| `crates/emo-channel-whatsapp/src/channel.rs` — send preview | No | `conversation_id` and `target_display` both carry the opaque reference. |
| `crates/emo-channel-whatsapp/src/channel.rs` — sent reference | No | `SentRef.conversation_id` carries the opaque reference, so the outbound task fact and the CLI's sent output never hold the phone number. |
| `crates/emo-daemon/src/server.rs` — outbound log lines | No | Every outbound log goes through `log_conversation_id`, which redacts WhatsApp to `<redacted>`. |
| `crates/emo-daemon/src/server.rs` — error text | No | Errors name the reference, the window, and the missing template; no error string contains a destination. |
| `crates/emo-cli/src/main.rs` — CLI output | No | The preview and the sent result carry the reference. |
| `crates/emo-cli/src/whatsapp.rs` — the doctor | No | Presence and count only: no token, no secret, no phone number, no body. |
| `crates/emo-mcp/src/lib.rs` — tool descriptions and results | No | Start/status only. `platform_identity` is reported as the boolean `phone_number_bound`, never as its value. |
| `crates/emo-onboarding/src/lib.rs` — the offline doctor | No | Field names and validity only; the allowlist value is never echoed. |
| `crates/emo-store` — the task fact | No | The outbound fact stores the opaque reference. No schema change, no new column, no body column. |
| Logs | No | Bodies, tokens, secrets, and destinations are never logged. |

**Outbound paths and the per-send body hash.** There is exactly one WhatsApp
outbound path. `ChannelSender::send_text` always refuses with
`SendConfirmationRequired`, so no code path reaches the transport without an
approval. The only path to the provider is
`SendApprovalChannel::send_text_confirmed_with_admission`, which checks the
approval id, the confirmation code, the canonical destination, and the body
hash, and consumes the approval before any network I/O. A send whose body
differs from the prepared body is refused. No WhatsApp path — file send,
reply, attachment — exists.

**Contact ids on disk.** No contact id is written to disk or to the store. The
registry has no persistence path at all. The opaque reference is written to the
task fact, which is a reference and not a body, and is derived from the app
secret rather than being reversible without it.

## Tests

Hermetic tests use a loopback-only mock HTTP server and synthetic fixtures. In addition to the outbound contract, inbound tests verify the official text fixture, raw-body signature acceptance, forged-signature rejection, exact GET challenge token handling, stale timestamp handling, metadata-only ignoring of status callbacks, non-text messages, non-messages fields, stale timestamps, and duplicate ids in mixed and status-only batches, malformed-structure and cross-number rejection, oversized text rejection, opaque-reference and Debug redaction, stable event ids for bounded deduplication, and no body persistence. No test uses real credentials, a public callback, or external network access.

The per-contact slice adds:

- **Identity stability** (`tests/contacts.rs`): two different people produce two different references; the same person produces the SAME reference; a reference is scoped by connection id and phone-number id; a changed app secret changes the reference; a reference never contains the phone number and is a fixed prefix plus a 64-character hex digest; the registry resolves a reference back to the person who wrote and never resolves across accounts; the registry's `Debug` render carries a count and never a contact.
- **The reverse mapping is memory-only** (`tests/boundary.rs`): the registry source contains no serialization, no file access, and no store surface, and it holds the destination in a zeroizing owner.
- **Every send is approval-bound** (`tests/boundary.rs`): the adapter refuses a direct send, the approval binds the canonical destination and the body hash, the approval is consumed before network I/O, and the daemon refuses a direct send for a channel that requires approval.
- **The gateway boundary** (`emo-whatsapp-gateway`): the daemon opens no TCP listener in production code and does not link the gateway crate; the gateway binds loopback only and contains no tunnel, relay, or process launch; the gateway forwards the untouched body, method, and query and injects only its local token; a forged signature never reaches the daemon; a missing daemon socket is a retryable non-2xx, never a success; the gateway's diagnostics carry no body, query value, or token; the gateway writes nothing to disk.

These are fixture-level and synthetic. They are **not** evidence that a real Meta account receives or sends.

## Official references

- WhatsApp Cloud API Messages API reference and response schema (`message_status` is optional): <https://developers.facebook.com/documentation/business-messaging/whatsapp/reference/whatsapp-business-phone-number/message-api>
- Meta's official WhatsApp Business Platform Postman collection, including the send-text request/response example: <https://www.postman.com/meta/whatsapp-business-platform/request/8gvd47s/send-text-message>
- WhatsApp webhook status payload schema (`statuses[].status`): <https://developers.facebook.com/documentation/business-messaging/whatsapp/reference/webhooks/whatsapp-incoming-webhook-payload>
- WhatsApp Business Platform overview: <https://developers.facebook.com/documentation/business-messaging/whatsapp/overview>
- WhatsApp Business Account reference: <https://developers.facebook.com/docs/graph-api/reference/whats-app-business-account/>
- WABA phone numbers: <https://developers.facebook.com/docs/graph-api/reference/whats-app-business-account/phone_numbers/>
- Cloud API phone-number registration: <https://developers.facebook.com/docs/graph-api/reference/whats-app-business-account-to-number-current-status/register/>
- Meta webhooks getting started, HTTPS verification, signatures, and delivery behavior: <https://developers.facebook.com/docs/graph-api/webhooks/getting-started>
