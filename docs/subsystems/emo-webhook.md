# emo-webhook

`crates/emo-webhook` is the shared foundation for private-ingress Webhook channels
such as Douyin, Kuaishou, Xiaohongshu, and Instagram. The foundation itself does
not implement a platform adapter, sending, media handling, or a hosted relay. The
separate `emo-channel-xiaohongshu` crate adds only the officially documented GET
challenge verifier; `emo-channel-instagram` adds default-off official Meta webhook
verification and event normalization.

Product channel ids accepted by this foundation are `douyin`, `kuaishou`,
`xiaohongshu`, and `instagram`. Subject type, application type, scopes, ingress,
permissions, and connection state belong to an internal `ConnectionProfile`; they
never create new user-visible channels. Existing outbound and desktop channels,
including WeChat, WeCom, Messenger, and Viber, cannot be turned into Webhook
profiles. Messenger's normal Meta webhook requires a public HTTPS callback and is
deliberately not registered here while public ingress and relays are paused; its
Page Send API slice remains outbound-only. Viber likewise remains outbound-only
until an owner-approved public HTTPS webhook path exists; no Viber callback or
`set_webhook` operation is registered here. Instagram's private-ingress exception
is separately opt-in and does not enable any public listener inside emo.

## Security boundary

- The owner-approved Webhook exception is local-only. Direct channel traffic
  remains outbound-only; only a user-owned gateway may forward platform requests
  to emo's private ingress.
- The only listener is a Unix-domain socket at `run/webhook.sock` with mode
  `0600`, inside the `0700` run directory. There is no TCP host or port option,
  no `0.0.0.0` path, no public listener, no public relay, and no cloud relay.
- The daemon starts the listener only after it owns the exclusive `EMO_HOME`
  lock and all configured channel connectors have connected.
- The socket path is stable for the current home, but its filesystem entry is
  removed before binding while the exclusive lock proves any prior daemon is
  gone. Socket permissions prevent other OS users from connecting. A crash
  cannot leave a reusable TCP port that captures gateway credentials or bodies.
- A user-owned gateway restricts the source and injects `X-Emo-Gateway-Token`.
  Platform forwarding headers are never authentication.
- The gateway token is compared in constant time and remains in `SecretBytes`.
- Raw request bytes and signature headers remain in memory for platform
  verification. Bodies, decrypted payloads, media, tokens, cookies, full query
  strings, and raw platform ids are not logged or persisted.
- There is no disk spool. A full or unavailable queue fails closed.

emo does not operate a cloud relay, public callback service, or hosted ingress.
The user owns any gateway and its public endpoint.

## Connection profiles

`EMO_WEBHOOK_CONNECTIONS_JSON` contains a JSON array of connection metadata. It
is read at daemon startup without network I/O. Secret values are never placed in
this JSON; `signing_secret_env` is an environment-variable name only.

Example shape (the capability flags below are illustrative and remain off unless
an adapter has verified them):

```json
[
  {
    "connection_id": "douyin-main",
    "channel": "douyin",
    "enabled": true,
    "subject_type": "enterprise",
    "application_type": "official_app",
    "ingress": { "configured": true },
    "permissions": {
      "required_scopes": ["event.read"],
      "granted_scopes": ["event.read"]
    },
    "capabilities": {
      "verified": false,
      "challenge": true,
      "inbound_event": true,
      "send_in_session": false,
      "recall": false,
      "lead_notification": false,
      "attachment_receive": false,
      "attachment_send": false
    },
    "signing_secret_env": "DOUYIN_WEBHOOK_SECRET"
  }
]
```

`CapabilityManifest` defaults every flag to `false`, including
`attachment_receive` and `attachment_send`. Effective capabilities are empty
until both `verified` is true and all required scopes are granted, and are then
intersected with operations the registered adapter actually implements.
Attachment receive requires `inbound_event`, and attachment send requires
`send_in_session`; neither flag enables downloading, decoding, persistence, or
sending by itself. A verification-only adapter therefore cannot advertise
sending, attachments, recall, or notifications as effective. Requested
capabilities remain configuration metadata. The foundation intentionally has no
generic broadcast or bulk-send capability.
Ingress requests are rejected unless their effective capability set contains
`challenge` or `inbound_event` as appropriate; an event envelope cannot claim a
capability outside that effective set.

Connection states are explicit:

| State | Meaning |
| --- | --- |
| `disabled` | The profile is not enabled. |
| `needs_ingress` | An inbound capability is requested but no user gateway is configured. |
| `needs_permission` | At least one required scope is missing. |
| `degraded` | Capabilities are unverified, absent, the signing-secret environment variable is missing/empty, or the runtime adapter/listener is unavailable. |
| `ready` | Configuration, permissions, verification, signing secret, runtime listener, and adapter are present. |

A profile can be configured as ready only when its named signing-secret
environment variable is present and non-empty. The value is never serialized or
included in diagnostics. A runtime adapter must also be registered, and daemon
diagnostics require the listener to be accepting. The foundation registers no
adapter by itself; the daemon registers the challenge-only Xiaohongshu adapter
and the Instagram adapter when inbound Instagram configuration is enabled.
Instagram uses adapter-specific body limits and dedupe bounds, raw-body signature
verification, account/timestamp checks, and bounded event-batch acceptance.
Unverified or unimplemented platform behavior is never presented as working.

## Domestic readiness model

`DomesticChannelState` is an internal, fail-closed readiness model for `douyin`,
`kuaishou`, and `xiaohongshu`. It is not a platform adapter, is not registered by
the daemon, performs no network or file I/O, and cannot establish production
connectivity. Every baseline starts with provider verification, scope, legal relationship,
adapter availability, inbound, send, and both attachment flags set to `false`.

Production inbound for all three channels is hard-disabled while
`DOMESTIC_PRODUCTION_INGRESS` is `Paused`; local metadata cannot override it.
The model exposes no effective capabilities and therefore never reports a
production `ready` state. Its send gate additionally requires a verified provider,
granted scope, verified legal recipient relationship, a concrete adapter, an
enabled send capability, and either explicit owner confirmation or a narrow
pre-authorized policy. Attachments remain separately opt-in. The separate
Xiaohongshu challenge adapter adds no production message connectivity, and
production public ingress remains paused under the no-cloud-relay decision.

## Instagram adapter profile

Instagram registers its own connection profile from validated environment configuration;
it does not require or use `EMO_WEBHOOK_CONNECTIONS_JSON` for that profile. The
adapter uses the Meta app secret as the named signing secret and the exact
configured Instagram account ids. The adapter-specific request-body ceiling is
applied before reading the body, tightened against the global listener ceiling;
per-connection replay/dedupe capacity and TTL are also bounded. The adapter's
dedupe TTL must exceed twice the configured timestamp-skew window so a replayed
event stays covered for its whole acceptance window; an unsafe combination is
rejected at configuration time. A verified batch
is fully validated before any queue/dedupe side effects, then delivered event by
event under an absolute acceptance deadline. The shared event queue reports
partial acceptance rather than claiming an entire partially accepted batch was
atomic.

The adapter implements challenge, inbound events, and attachment metadata only
when separately authorized. It supports documented messages/media metadata,
quick replies, story replies, referrals, postbacks, handoff/admin context,
read/seen, reactions, deletions, and echo suppression. It does not download media,
claim delivery receipts, or fetch signed media URLs. Unknown update fields and
well-formed unsupported events may be ignored; malformed known structures reject.
See the [Instagram event matrix](emo-channel-instagram.md#inbound-event-and-feature-matrix)
and [configuration](emo-channel-instagram.md#configuration).

## Listener configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `EMO_WEBHOOK_GATEWAY_TOKEN` | required when ingress is configured | Token injected by the user-owned gateway |
| `EMO_WEBHOOK_QUEUE_CAPACITY` | `1024` | Bounded in-memory event queue capacity |
| `EMO_WEBHOOK_MAX_BODY_BYTES` | `1048576` | Maximum raw request body size |
| `EMO_WEBHOOK_DEDUP_CAPACITY` | `4096` | Bounded HMAC-keyed dedup entries |
| `EMO_WEBHOOK_DEDUP_TTL_SECONDS` | `600` | Dedup retention window |
| `EMO_WEBHOOK_VERIFY_TIMEOUT_SECONDS` | `5` | Adapter verification deadline, `1..=60` |
| `EMO_WEBHOOK_ACCEPT_TIMEOUT_SECONDS` | `5` | Daemon-acceptance deadline, `1..=60` |

The listener has no configurable TCP address or port. The daemon uses
`<emo-run-dir>/webhook.sock`; the run directory is `$EMO_HOME/run` when
`EMO_HOME` is set, otherwise the platform-local data directory's `emo/run`.
The socket is replaced on every daemon start after the exclusive lock is
acquired. Cleanup verifies the bound socket identity; dropping a listener never
unlinks a path that may already belong to its replacement. The daemon's runtime
file guard is tied to the exclusive home lock. There is no `webhook-port` file.
The gateway must connect to the current socket and fail closed if it is absent or
the connection is refused.

Requests use HTTP/1.1 over the Unix socket:

```text
POST /v1/webhooks/{channel}/{connection_id}?<original-query>
X-Emo-Gateway-Token: <user-gateway-token>
```

Query strings are preserved byte-for-byte in `RawWebhookRequest.target` for
adapter signature verification and stripped only for route matching. They are
never logged. Duplicate headers and `Transfer-Encoding` are rejected. The
HTTP/1.1 body is bounded and read once; platform adapters verify those untouched
bytes. `Expect: 100-continue` receives an interim response after header
validation and before the body wait; unsupported expectations are rejected.

## Gateway contract

A compliant user-owned gateway must:

1. Restrict ingress to the expected platform source and reject unrelated traffic.
2. Connect only to the current daemon's private `run/webhook.sock`; never use a
   TCP port, fixed address, guessed path, or stale daemon instance.
3. Preserve the original body bytes, complete request target including query,
   and all platform signature/challenge headers.
4. Inject `X-Emo-Gateway-Token` over the local hop.
5. Never log the body, token, cookie, signature secret, or full query string.
6. Return platform success only after emo returns a 2xx response.
7. Treat `403`, `429`, and `503` as failures, retry only `429`/`503` with bounded
   backoff, and preserve the platform event id so emo can deduplicate retries.
8. Never translate a missing socket, connection refusal, timeout, policy or
   capability rejection, full queue, or daemon outage into false platform
   success.

The gateway may terminate public TLS if the owner requires it, but emo itself
provides no public listener, TCP endpoint, certificate management, relay, or
cloud service.

## Verification and responses

Platform adapters implement `WebhookAdapter::verify` over `RawWebhookRequest`.
They either answer a challenge, acknowledge a verified event with no deliverable
payload, or return one normalized `WebhookEvent` or a batch plus ACK. Ignored
responses still require effective `inbound_event` capability. HMAC-SHA256 raw-body
and timestamp helpers are provided, but each official platform's exact signed
fields, encoding, replay window, and challenge protocol still require an adapter.
Challenge handling is signature-first: no challenge response is emitted until the
adapter has authenticated the request and the effective capability set contains
`challenge`.

| Condition | Response | Retry semantics |
| --- | --- | --- |
| Unknown connection, channel mismatch, disabled profile, missing/wrong token, signature failure | `401` | Do not report success; fix authentication/configuration |
| Malformed path, headers, body, or normalized event | `400` | Do not report success; reject bad input |
| Effective `challenge` or `inbound_event` capability missing | `403 capability_forbidden` | Do not report success; fix permissions/capabilities |
| Daemon validation or size policy rejects an accepted candidate | `403 policy_rejected` | Do not report success; fix the event or policy |
| Queue full | `429` + `Retry-After: 1` | Retry with backoff and the same event id |
| Daemon unavailable, listener not accepting, profile not ready, adapter unavailable, verifier/acceptance timeout or downstream failure | `503` + `Retry-After: 1` | Retry with backoff; never fake success |
| Verified challenge | Adapter-controlled 2xx | Return only the verified challenge response |
| Verified event accepted by the daemon | Adapter-controlled 2xx | Platform success is now allowed |

A 2xx event ACK is sent only after daemon validation, policy checks, task-fact
storage, memory-ring retention, and subscriber publication succeed. A payload
that cannot fit the ring is rejected before its task fact is recorded. Dedup is
committed only for that accepted result, with the TTL measured from commit time;
in-flight entries are pinned and capacity exhaustion returns retryable `429`
backpressure. Rejected, failed, or unqueueable events roll back their reservation
so a retry is not falsely reported as a duplicate. A duplicate arriving while the
original is still in flight waits for the original acceptance outcome rather than
receiving a premature 2xx. HTTP uses one absolute acceptance deadline; work that
has not started can be cancelled and rolled back, but already-started work
remains reserved until the pump reports its final outcome. If a completed
`Accepted` notification arrives after that deadline, the original request and any
in-flight duplicate still ACK and keep dedupe committed: the daemon has already
retained the event, so inviting a retry would create a duplicate. An event still
pending at the deadline returns retryable `503` and rolls back only if the pump
has not claimed it. If the daemon stops waiting before the channel reports an
outcome, for example during shutdown, the outcome is unknown: the reservation is
retained for the replay window instead of being rolled back, so a gateway retry
of the same event is not accepted a second time. The retained entry expires with
the same TTL as a committed one, so it is not pinned forever. Unrelated event ids
remain concurrent and observable through the bounded queue's `429` behavior.

## Normalized event and privacy

`WebhookEnvelope` contains only:

- channel and connection id,
- HMAC-opaque event, sender, conversation, and message references,
- event type and timestamps,
- `content_scope: memory_only`,
- effective capability metadata.

`WebhookEvent` holds the body separately in `SecretBytes`. It is not
serializable, and its `Debug` output redacts the body. The daemon converts the
metadata into the existing `Envelope`, records a task fact without content, and
pushes the plaintext only into the bounded memory ring. Shutdown drops the queue
and ring; there is no replay from disk.

## Diagnostics

CLI:

```sh
emo connections
emo connections --connection douyin-main
```

MCP:

- `list_connections`
- `connection_status({ "connection_id": "douyin-main" })`

Both return the same daemon-owned diagnostics, including `status`, `reason`,
`adapter_available`, `effective_capabilities`, and `transport: unix_webhook`.
Listener failure clears runtime availability, stops the Webhook pump, removes
the socket, and degrades diagnostics. Frontend wiring can consume this surface
later; it must render `needs_ingress`, `needs_permission`, `disabled`, and
`degraded` rather than collapsing them into “connected”.

## Tests

Synthetic Unix-socket tests cover private socket permissions, unknown
connections, gateway token and signature failures, signature-first challenges,
complete query preservation, effective capability enforcement, ACK after daemon
acceptance, rejection/failure retry and dedup behavior, queue full, verifier and
acceptance deadlines, `Expect: 100-continue`, unavailable listeners/adapters, and
stale socket replacement after a simulated crash. The daemon canary test sends a
unique body through HTTP over the Unix socket, verifies it reaches the memory
ring, restarts the daemon, and scans the isolated home and captured logs to
prove the body was not persisted. No test uses real platform credentials or
external network access.
