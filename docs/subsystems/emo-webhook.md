# emo-webhook

`crates/emo-webhook` is the shared foundation for Webhook-based channels such as
Douyin, Kuaishou, Xiaohongshu, and future official platform integrations. It does
not implement a platform adapter, sending, media handling, or a hosted relay.

Product channel ids remain `douyin`, `kuaishou`, and `xiaohongshu`; these are the
only channel ids accepted by this foundation today. Subject type, application
type, scopes, ingress, permissions, and connection state belong to an internal
`ConnectionProfile`; they never create new user-visible channels. Existing
outbound and desktop channels, including WeChat and WeCom, cannot be turned into
Webhook profiles.

## Security boundary

- The only listener uses an OS-selected ephemeral port on `127.0.0.1`. There is
  no host or port option and no `0.0.0.0` or well-known-port path.
- The daemon starts the listener only after it owns the exclusive `EMO_HOME`
  lock and all configured channel connectors have connected.
- The selected port is published as decimal text in `run/webhook-port` with
  mode `0600` inside the `0700` run directory. This prevents another local OS
  user from pre-binding a predictable port and capturing gateway payloads.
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
      "lead_notification": false
    },
    "signing_secret_env": "DOUYIN_WEBHOOK_SECRET"
  }
]
```

`CapabilityManifest` defaults every flag to `false`. Effective capabilities are
empty until both `verified` is true and all required scopes are granted. The
foundation intentionally has no generic broadcast or bulk-send capability.

Connection states are explicit:

| State | Meaning |
| --- | --- |
| `disabled` | The profile is not enabled. |
| `needs_ingress` | An inbound capability is requested but no user gateway is configured. |
| `needs_permission` | At least one required scope is missing. |
| `degraded` | Capabilities are unverified, absent, or the runtime adapter is unavailable. |
| `ready` | Configuration, permissions, verification, and runtime adapter are present. |

A profile can be configured as ready only when a runtime adapter is registered.
The foundation registers no real platform adapter, so unverified platform
behavior is never presented as working.

## Listener configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `EMO_WEBHOOK_GATEWAY_TOKEN` | required when ingress is configured | Token injected by the user-owned gateway |
| `EMO_WEBHOOK_QUEUE_CAPACITY` | `1024` | Bounded in-memory event queue capacity |
| `EMO_WEBHOOK_MAX_BODY_BYTES` | `1048576` | Maximum raw request body size |
| `EMO_WEBHOOK_DEDUP_CAPACITY` | `4096` | Bounded HMAC-keyed dedup entries |
| `EMO_WEBHOOK_DEDUP_TTL_SECONDS` | `600` | Dedup retention window |

The listener port is deliberately not configurable. The daemon publishes the
current port to `<emo-run-dir>/webhook-port`; the run directory is `$EMO_HOME/run`
when `EMO_HOME` is set, otherwise the platform-local data directory's `emo/run`.
The file contains only the decimal port, is replaced on every daemon start, and
is removed on clean shutdown. The gateway must read it for the current daemon
instance, must not cache it across a restart, and must fail closed if it is
missing or the connection is refused rather than falling back to an old or
fixed port.

Requests use:

```text
POST /v1/webhooks/{channel}/{connection_id}
X-Emo-Gateway-Token: <user-gateway-token>
```

Query strings are ignored for routing and never logged. Duplicate headers and
`Transfer-Encoding` are rejected. The HTTP/1.1 body is bounded and read once;
platform adapters verify those untouched bytes.

## Gateway contract

A compliant user-owned gateway must:

1. Restrict ingress to the expected platform source and reject unrelated traffic.
2. Read the current daemon's private `run/webhook-port` file and connect only to
   that `127.0.0.1` port; never use a fixed, guessed, or stale port.
3. Preserve the original body bytes and all platform signature/challenge headers.
4. Inject `X-Emo-Gateway-Token` over the loopback hop.
5. Never log the body, token, cookie, signature secret, or full query string.
6. Return platform success only after emo returns a 2xx response.
7. Treat `429` and `503` as retryable, use bounded backoff, and preserve the
   platform event id so emo can deduplicate retries.
8. Never translate a missing port file, loopback refusal, timeout, full queue, or
   daemon outage into a false platform success.

The gateway may terminate public TLS if the owner requires it, but emo itself
provides no public listener, certificate management, relay, or cloud service.

## Verification and responses

Platform adapters implement `WebhookAdapter::verify` over `RawWebhookRequest`.
They either answer a challenge or return a normalized `WebhookEvent` and ACK.
HMAC-SHA256 raw-body and timestamp helpers are provided, but each official
platform's exact signed fields, encoding, replay window, and challenge protocol
still require an adapter.

| Condition | Response | Retry semantics |
| --- | --- | --- |
| Unknown connection, channel mismatch, disabled profile, missing/wrong token, signature failure | `401` | Do not report success; fix authentication/configuration |
| Malformed path, headers, body, or normalized event | `400` | Do not report success; reject bad input |
| Queue full | `429` + `Retry-After: 1` | Retry with backoff and the same event id |
| Daemon unavailable, listener not accepting, profile not ready, adapter unavailable | `503` + `Retry-After: 1` | Retry with backoff; never fake success |
| Verified challenge | Adapter-controlled 2xx | Return only the verified challenge response |
| Verified event successfully enqueued | Adapter-controlled 2xx | Platform success is now allowed |

Dedup reservations are rolled back when enqueue fails, so a retry after `429` or
`503` is not falsely acknowledged as a duplicate.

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
`adapter_available`, and `effective_capabilities`. Frontend wiring can consume
this surface later; it must render `needs_ingress`, `needs_permission`, `disabled`,
and `degraded` rather than collapsing them into “connected”.

## Tests

Synthetic loopback tests cover binding, unknown connections, gateway token and
signature failures, challenges, ACK-after-enqueue, deduplication, queue full,
unavailable listeners/adapters, default-closed capabilities, and raw-body
preservation. The daemon canary test sends a unique body through HTTP, verifies
it reaches the memory ring, restarts the daemon, and scans the isolated home and
captured logs to prove the body was not persisted. No test uses real platform
credentials or external network access.
